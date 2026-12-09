//! Deleting one message of Discord (ADR 0049 §4; DC-9, DC-10): who may do it, how often, and
//! what stops it.
//!
//! The permission is the bot's own, not the owner's approval and not anything the author or the
//! agent says: the bot has to hold `MANAGE_MESSAGES` in the channel, overwrites included, and the
//! message has to be a human's message in the registered parent or in a thread the owner follows,
//! one the owner's rules let the agent read. The attempt is reserved in a ledger of its own
//! before the DELETE leaves, at most one per bot and parent channel in 60 seconds (the threads
//! counted with their parent), and an answer that cannot be told stops the bot's deletions in
//! that parent until the owner lifts it. A deletion is never retried.
//!
//! Nothing here is a tool: [`DeleteService::delete`] is called by the host's own code (DC-13).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use config::DiscordId;
use sandbox::approval::ApprovalRegistry;
use storage::StorageHandle;
use storage::discord_delete::{
    DiscordDeletePause, DiscordDeleteReservation, DiscordDeleteReserve, DiscordDeleteResult,
};
use workbench_protocol::envelope::{Actor, Provenance};

use super::adapter::{DeleteOutcome, DiscordAdapter};
use super::place::{self, Place, Write};
use super::refs::IssuedRefs;
use super::reply::{BindingSource, CallLive, Clock, CurrentBinding, ReplyError};
use super::rest::RestError;

/// What a deletion answers: a fixed state, never a response of Discord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteStatus {
    /// Discord removed the message.
    Deleted,
    /// Nothing was deleted, and the reason is not told: a reference that does not open, a thread
    /// that is not followed, a message that is hidden or gone, a bot that lacks the permission, a
    /// failed or limited request all look alike.
    Unavailable,
    /// Not deleted: the budget of the window is spent, or the owner has to look first.
    Paused,
    /// Discord may have removed the message. Nothing is deleted again until the owner lifts the
    /// stop.
    OutcomeUnknown,
}

impl DeleteStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deleted => "deleted",
            Self::Unavailable => "unavailable",
            Self::Paused => "paused",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }
}

/// One deletion call, as the host received it. `call_id` is stamped by the runtime, never taken
/// from the agent's arguments.
#[derive(Clone)]
pub struct DeleteCall {
    pub call_id: String,
    pub message_ref: String,
    /// Asked again right before the DELETE: whether the run that made the call is still the
    /// current intake run of the connection. `None` is a call that has no run to lose, which only
    /// a test makes.
    pub live: Option<CallLive>,
}

impl std::fmt::Debug for DeleteCall {
    // The reference is left out: it belongs in no log line.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeleteCall")
            .field("call_id", &self.call_id)
            .finish_non_exhaustive()
    }
}

struct Inner {
    storage: StorageHandle,
    adapter: Arc<DiscordAdapter>,
    registry: Arc<ApprovalRegistry>,
    binding: Arc<dyn BindingSource>,
    clock: Arc<dyn Clock>,
    refs: Arc<IssuedRefs>,
    core_epoch: String,
    closing: AtomicBool,
    /// The ledger could not record a result: nothing is deleted until the owner lifts the stop.
    faulted: AtomicBool,
}

/// The deletion side of one binding.
pub struct DeleteService {
    inner: Arc<Inner>,
}

impl DeleteService {
    /// Start the service of one binding. Attempts that an earlier core left reserved ended in the
    /// dark: they are settled as unknown, which stops deletions until the owner lifts the stop.
    ///
    /// # Errors
    /// [`ReplyError::Storage`] when the ledger cannot be used.
    pub fn open(
        storage: StorageHandle,
        adapter: Arc<DiscordAdapter>,
        registry: Arc<ApprovalRegistry>,
        binding: Arc<dyn BindingSource>,
        clock: Arc<dyn Clock>,
        refs: Arc<IssuedRefs>,
    ) -> Result<Self, ReplyError> {
        let core_epoch = registry.core_epoch().to_string();
        let settled =
            storage.settle_orphaned_discord_deletes(core_epoch.clone(), clock.now_ms())?;
        if settled > 0 {
            tracing::warn!(
                settled,
                "a Discord deletion was left unsettled by an earlier core; deletions are stopped until the owner lifts the stop"
            );
        }
        Ok(Self {
            inner: Arc::new(Inner {
                storage,
                adapter,
                registry,
                binding,
                clock,
                refs,
                core_epoch,
                closing: AtomicBool::new(false),
                faulted: AtomicBool::new(false),
            }),
        })
    }

    /// Handle one deletion call.
    pub async fn delete(&self, call: DeleteCall) -> DeleteStatus {
        let inner = &self.inner;
        if inner.is_closing() {
            return DeleteStatus::Unavailable;
        }
        if inner.faulted.load(Ordering::Acquire) {
            return DeleteStatus::Paused;
        }
        let Some(current) = inner.binding.current() else {
            return DeleteStatus::Unavailable;
        };
        let binding = &current.binding;
        match inner.storage.discord_delete_pause(
            binding.bot_user_id.to_string(),
            binding.channel_id.to_string(),
        ) {
            Ok(None) => {}
            Ok(Some(_)) => return DeleteStatus::Paused,
            Err(_) => return DeleteStatus::Unavailable,
        }
        let Ok(opened) = place::open(&inner.refs, &call.message_ref, binding, &current.epochs)
        else {
            return DeleteStatus::Unavailable;
        };
        if !inner
            .may_delete(&current, &opened.place, &opened.message)
            .await
        {
            return DeleteStatus::Unavailable;
        }
        inner.delete_recorded(&call, &current, &opened).await
    }

    /// The owner lifts the stop after it. Only a human through an interface can: an agent,
    /// however it got here, cannot. A message whose deletion is of unknown outcome stays taken.
    ///
    /// # Errors
    /// [`ReplyError::NotTheOwner`], [`ReplyError::NoBinding`] or a ledger failure.
    pub fn reenable(&self, provenance: &Provenance) -> Result<bool, ReplyError> {
        if provenance.validate().is_err() || provenance.actor != Actor::Human {
            return Err(ReplyError::NotTheOwner);
        }
        let current = self.inner.binding.current().ok_or(ReplyError::NoBinding)?;
        let (bot, channel) = (
            current.binding.bot_user_id.to_string(),
            current.binding.channel_id.to_string(),
        );
        // What this or any core left reserved is closed as unknown by the ledger in the same
        // transaction that lifts the stop, so a target that may have been deleted stays taken.
        let lifted =
            self.inner
                .storage
                .reenable_discord_deletes(bot, channel, self.inner.clock.now_ms())?;
        self.inner.faulted.store(false, Ordering::Release);
        Ok(lifted)
    }

    /// The ledger could not record a result: nothing is deleted until the owner lifts the stop.
    pub fn is_faulted(&self) -> bool {
        self.inner.faulted.load(Ordering::Acquire)
    }

    /// End the service with the core: nothing new starts. A DELETE that is under way keeps the
    /// core up and is recorded; nothing waits for it here.
    pub fn shutdown(&self) {
        self.inner.closing.store(true, Ordering::Release);
    }
}

impl Inner {
    fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    /// Whether the message may be deleted now: it is a human's message the owner's rules let the
    /// agent read, in a place that may be written to (a thread: still under the subscription of
    /// the reference, and still shown), and the bot holds the permission to delete it. Anything
    /// that cannot be established says no, and nothing is reserved for a no.
    async fn may_delete(
        &self,
        current: &CurrentBinding,
        place: &Place,
        message: &DiscordId,
    ) -> bool {
        let (binding, epochs) = (&current.binding, &current.epochs);
        place::is_writable(
            &self.storage,
            &self.adapter,
            binding,
            epochs,
            place,
            Write::Delete,
        )
        .await
            && place::visible_human_author(&self.adapter, binding, place, message)
                .await
                .is_some()
            && matches!(self.adapter.can_delete_messages().await, Ok(true))
    }

    /// Reserve, DELETE once, settle. Nothing is deleted before the attempt is in the ledger, and
    /// nothing for a binding that is not current, a stopped bot, a spent budget or a message that
    /// is already taken.
    async fn delete_recorded(
        &self,
        call: &DeleteCall,
        current: &CurrentBinding,
        opened: &place::Opened,
    ) -> DeleteStatus {
        // The core stays up from here to the recorded result.
        let _lease = self.registry.retain();
        if self.is_closing() {
            return DeleteStatus::Unavailable;
        }
        // The generation and the policy the reference was opened and judged under are the ones the
        // attempt is reserved and sent under: they are not read again here. A policy saved while
        // the permission or the author was looked up (a block, for one) makes every look below
        // fail, and nothing is reserved.
        let (binding, epochs) = (&current.binding, &current.epochs);
        let channel = opened.place.channel(binding).clone();
        // The owner may have stopped the run, changed the binding or ended the subscription while
        // what the deletion rested on was looked at again: the last look before the attempt is
        // recorded. The same look is taken again once it is, and once more right before the
        // request leaves.
        let authorized = || {
            !self.is_closing()
                && !self.faulted.load(Ordering::Acquire)
                && call.live.as_ref().is_none_or(|live| live())
                && self.binding.current().is_some_and(|now| {
                    now.epochs == *epochs
                        && now.binding.bot_user_id == binding.bot_user_id
                        && now.binding.channel_id == binding.channel_id
                        && now.binding.enabled
                        && still_followed(&self.storage, &now, &opened.place)
                })
        };
        if !authorized() {
            return DeleteStatus::Unavailable;
        }
        let reservation = DiscordDeleteReservation {
            bot_user_id: binding.bot_user_id.to_string(),
            channel_id: binding.channel_id.to_string(),
            target_channel_id: channel.to_string(),
            generation: epochs.generation.get(),
            policy: epochs.policy.get(),
            target_message_id: opened.message.to_string(),
            call_id: call.call_id.clone(),
            core_epoch: self.core_epoch.clone(),
        };
        let attempt_id = match self
            .storage
            .reserve_discord_delete(reservation, self.clock.now_ms())
        {
            Ok(DiscordDeleteReserve::Reserved { attempt_id }) => attempt_id,
            Ok(DiscordDeleteReserve::Paused(_) | DiscordDeleteReserve::BudgetExhausted) => {
                return DeleteStatus::Paused;
            }
            Ok(DiscordDeleteReserve::TargetTaken) | Err(_) => return DeleteStatus::Unavailable,
        };
        // The reservation took time: the owner may have stopped the run or ended the subscription
        // since the last look. Nothing has left yet, so the attempt is closed as not deleted (it
        // still counts against the budget, like every attempt).
        if !authorized() {
            if self
                .storage
                .settle_discord_delete(
                    attempt_id,
                    DiscordDeleteResult::NotDeleted,
                    self.clock.now_ms(),
                )
                .is_err()
            {
                self.faulted.store(true, Ordering::Release);
            }
            return DeleteStatus::Unavailable;
        }
        let (result, status) = match self
            .adapter
            .delete_message_gated(&channel, &opened.message, &authorized)
            .await
        {
            DeleteOutcome::Deleted => (DiscordDeleteResult::Deleted, DeleteStatus::Deleted),
            DeleteOutcome::NotDeleted(RestError::Unauthorized) => (
                DiscordDeleteResult::NotDeletedPaused(DiscordDeletePause::Unauthorized),
                DeleteStatus::Paused,
            ),
            // A refusal for one thread (it may be locked or have different permissions) does
            // not say that the bot may not delete in the parent or another thread.
            DeleteOutcome::NotDeleted(RestError::Forbidden)
                if matches!(&opened.place, Place::Thread { .. }) =>
            {
                (DiscordDeleteResult::NotDeleted, DeleteStatus::Unavailable)
            }
            DeleteOutcome::NotDeleted(RestError::Forbidden) => (
                DiscordDeleteResult::NotDeletedPaused(DiscordDeletePause::Forbidden),
                DeleteStatus::Paused,
            ),
            DeleteOutcome::NotDeleted(_) => {
                (DiscordDeleteResult::NotDeleted, DeleteStatus::Unavailable)
            }
            DeleteOutcome::OutcomeUnknown(_) => {
                (DiscordDeleteResult::Unknown, DeleteStatus::OutcomeUnknown)
            }
        };
        if let DiscordDeleteResult::NotDeletedPaused(reason) = result {
            tracing::warn!(reason = reason.as_str(), "Discord deletions stopped");
        } else if result == DiscordDeleteResult::Unknown {
            tracing::warn!(
                "a Discord message may have been deleted; deletions stopped until the owner lifts the stop"
            );
        }
        if self
            .storage
            .settle_discord_delete(attempt_id, result, self.clock.now_ms())
            .is_err()
        {
            // The attempt stays reserved, which the next core reads as unknown. Until the owner
            // acts, this core deletes nothing either, whether or not the stop below can be
            // written.
            self.faulted.store(true, Ordering::Release);
            tracing::error!("a Discord deletion attempt could not be settled in the ledger");
            let _ = self.storage.pause_discord_deletes(
                binding.bot_user_id.to_string(),
                binding.channel_id.to_string(),
                DiscordDeletePause::OutcomeUnknown,
                self.clock.now_ms(),
            );
        }
        status
    }
}

/// A message of the parent needs no subscription; a message of a thread needs the one its
/// reference was issued under, still current.
fn still_followed(storage: &StorageHandle, current: &CurrentBinding, place: &Place) -> bool {
    match place {
        Place::Parent => true,
        Place::Thread {
            thread,
            subscription,
        } => place::subscription_is_current(
            storage,
            &current.binding,
            &current.epochs,
            thread,
            *subscription,
        ),
    }
}
