//! Giving a person the one role the owner chose, and taking it away again (ADR 0049 §4; DC-9,
//! DC-10): who may be changed, how often, and what stops it.
//!
//! What the agent says is a message it read and a wish, `assigned` or not. The person is that
//! message's author; the role is the one the owner chose for this binding's guild. The permission is
//! the bot's own, judged from Discord as it is now ([`DiscordAdapter::role_write_check`]): the bot
//! holds `MANAGE_ROLES` and ranks above the role and the person, and the person is a human who is not
//! the guild owner and not an administrator by any other role. Who put the role on the person, the
//! permissions the role carries, the channel overwrites and whether other projects use the guild or
//! the same role are not inputs. The attempt is reserved in a ledger of its own before the request
//! leaves, at most one per bot and guild in 60 seconds whatever the direction and the parent, and a
//! result that cannot be confirmed stops the bot's role changes in that guild until the owner lifts
//! it. A role request is never retried and never reversed by itself.
//!
//! From the reservation until the result is known the person is held: what the connections that
//! have a rule for the role would notice of them is not delivered, and their roles are not answered.
//!
//! [`RoleService::set_role`] is reached by the intake's `discord_set_member_role` through the host, and by nothing else.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use config::DiscordId;
use sandbox::approval::ApprovalRegistry;
use storage::StorageHandle;
use storage::discord_role::{
    DiscordRolePause, DiscordRoleReservation, DiscordRoleReserve, DiscordRoleResult,
};
use workbench_protocol::envelope::{Actor, Provenance};

use super::adapter::{DiscordAdapter, RoleCheck, RoleWriteOutcome};
use super::place::{self, Place, Write};
use super::refs::IssuedRefs;
use super::reply::{BindingSource, CallLive, Clock, CurrentBinding, ReplyError};
use super::rest::RestError;

/// What a role call answers: a fixed state, never a response of Discord and never the roles of
/// anyone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleStatus {
    /// Discord changed the role as asked and the member was read again to say so.
    Applied,
    /// The person already was as asked. Nothing was sent and nothing was reserved.
    Unchanged,
    /// Nothing was changed, and the reason is not told: a reference that does not open, a thread that
    /// is not followed, a message that is hidden or gone, a person who may not be changed, a bot that
    /// lacks the permission or rank, no role chosen, a failed or limited request all look alike.
    Unavailable,
    /// Not changed: the budget of the window is spent, or the owner has to look first.
    Paused,
    /// Discord may have changed the role, or the change could not be confirmed. Nothing is sent
    /// again until the owner lifts the stop.
    OutcomeUnknown,
}

impl RoleStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Unchanged => "unchanged",
            Self::Unavailable => "unavailable",
            Self::Paused => "paused",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }
}

/// One role call, as the host received it. `call_id` is stamped by the runtime, never taken from
/// the agent's arguments.
#[derive(Clone)]
pub struct RoleCall {
    pub call_id: String,
    pub message_ref: String,
    /// The wish: `true` gives the chosen role to the message's author, `false` takes it away.
    pub assigned: bool,
    /// Asked again right before the request: whether the run that made the call is still the
    /// current intake run of the connection. `None` is a call that has no run to lose, which only a
    /// test makes.
    pub live: Option<CallLive>,
}

impl std::fmt::Debug for RoleCall {
    // The reference is left out: it belongs in no log line.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RoleCall")
            .field("call_id", &self.call_id)
            .field("assigned", &self.assigned)
            .finish_non_exhaustive()
    }
}

/// What the host tells and is told by role changes: which connections have a rule for a role, and
/// that roles read so far may be out of date.
pub trait RoleLink: Send + Sync {
    /// The parent channels of the live connections of `guild` that a person holding `role` is quiet in: the
    /// owner's `ignore` or `blocked` rule for it, or the one they chose. Whoever asks is among them.
    fn rule_channels(&self, guild: &DiscordId, role: &DiscordId) -> Vec<DiscordId>;

    /// A role change was reserved or its result recorded: roles read before now are stale.
    fn roles_changed(&self);
}

struct Inner {
    storage: StorageHandle,
    adapter: Arc<DiscordAdapter>,
    registry: Arc<ApprovalRegistry>,
    binding: Arc<dyn BindingSource>,
    clock: Arc<dyn Clock>,
    refs: Arc<IssuedRefs>,
    link: Arc<dyn RoleLink>,
    core_epoch: String,
    closing: AtomicBool,
    /// The ledger could not record a result: nothing is changed until the owner lifts the stop.
    faulted: AtomicBool,
}

/// The role side of one binding.
pub struct RoleService {
    inner: Arc<Inner>,
}

/// What a call may do once the owner's rules, Discord and the message agree.
struct Plan {
    member: DiscordId,
    role: DiscordId,
    holds: bool,
}

impl RoleService {
    /// Start the service of one binding. Attempts that an earlier core left reserved ended in the
    /// dark: they are settled as unknown, which stops role changes until the owner lifts the stop.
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
        link: Arc<dyn RoleLink>,
    ) -> Result<Self, ReplyError> {
        let core_epoch = registry.core_epoch().to_string();
        let settled = storage.settle_orphaned_discord_roles(core_epoch.clone(), clock.now_ms())?;
        if settled > 0 {
            tracing::warn!(
                settled,
                "a Discord role change was left unsettled by an earlier core; role changes are stopped until the owner lifts the stop"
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
                link,
                core_epoch,
                closing: AtomicBool::new(false),
                faulted: AtomicBool::new(false),
            }),
        })
    }

    /// Handle one role call.
    pub async fn set_role(&self, call: RoleCall) -> RoleStatus {
        let inner = &self.inner;
        if inner.is_closing() {
            return RoleStatus::Unavailable;
        }
        if inner.faulted.load(Ordering::Acquire) {
            return RoleStatus::Paused;
        }
        let Some(current) = inner.binding.current() else {
            return RoleStatus::Unavailable;
        };
        let binding = &current.binding;
        // No chosen role, no role calls: the agent never names one.
        let Some(role) = binding.quarantine_role_id.clone() else {
            return RoleStatus::Unavailable;
        };
        match inner.storage.discord_role_pause(
            binding.bot_user_id.to_string(),
            binding.guild_id.to_string(),
        ) {
            Ok(None) => {}
            Ok(Some(_)) => return RoleStatus::Paused,
            Err(_) => return RoleStatus::Unavailable,
        }
        let Ok(opened) = place::open(&inner.refs, &call.message_ref, binding, &current.epochs)
        else {
            return RoleStatus::Unavailable;
        };
        let Some(plan) = inner.plan(&current, &opened, role).await else {
            return RoleStatus::Unavailable;
        };
        if plan.holds == call.assigned {
            return RoleStatus::Unchanged;
        }
        inner.change_recorded(&call, &current, &opened, &plan).await
    }

    /// The owner lifts the stop after looking at Discord. Only a human through an interface can: an
    /// agent, however it got here, cannot. An attempt of unknown outcome is closed as looked at and
    /// never repeated or reversed by itself.
    ///
    /// # Errors
    /// [`ReplyError::NotTheOwner`], [`ReplyError::NoBinding`] or a ledger failure.
    pub fn reenable(&self, provenance: &Provenance) -> Result<bool, ReplyError> {
        if provenance.validate().is_err() || provenance.actor != Actor::Human {
            return Err(ReplyError::NotTheOwner);
        }
        let current = self.inner.binding.current().ok_or(ReplyError::NoBinding)?;
        let (bot, guild) = (
            current.binding.bot_user_id.to_string(),
            current.binding.guild_id.to_string(),
        );
        // What this or any core left reserved is closed as unknown by the ledger in the same
        // transaction that lifts the stop, so a change that may have happened stays accounted for.
        let lifted =
            self.inner
                .storage
                .reenable_discord_roles(bot, guild, self.inner.clock.now_ms())?;
        self.inner.faulted.store(false, Ordering::Release);
        self.inner.link.roles_changed();
        Ok(lifted)
    }

    /// The ledger could not record a result: nothing is changed until the owner lifts the stop.
    pub fn is_faulted(&self) -> bool {
        self.inner.faulted.load(Ordering::Acquire)
    }

    /// End the service with the core: nothing new starts. A request that is under way keeps the core
    /// up and is recorded; nothing waits for it here.
    pub fn shutdown(&self) {
        self.inner.closing.store(true, Ordering::Release);
    }
}

impl Inner {
    fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    /// Who would be changed, and whether they hold the role now, when everything agrees: the
    /// message is a human's the owner's rules let the agent read, in a place that may be written to
    /// (a thread: still under the subscription of the reference and still shown), and the bot may
    /// change the role of that person. Anything that cannot be established says no, and nothing is
    /// reserved for a no.
    async fn plan(
        &self,
        current: &CurrentBinding,
        opened: &place::Opened,
        role: DiscordId,
    ) -> Option<Plan> {
        let (binding, epochs) = (&current.binding, &current.epochs);
        if !place::is_writable(
            &self.storage,
            &self.adapter,
            binding,
            epochs,
            &opened.place,
            Write::Role,
        )
        .await
        {
            return None;
        }
        let member =
            place::visible_human_author(&self.adapter, binding, &opened.place, &opened.message)
                .await?;
        match self.adapter.role_write_check(&member, &role).await {
            Ok(RoleCheck::Allowed { holds }) => Some(Plan {
                member,
                role,
                holds,
            }),
            Ok(RoleCheck::Refused) | Err(_) => None,
        }
    }

    /// Reserve, send once, confirm, settle. Nothing is sent before the attempt is in the ledger, and
    /// nothing for a binding that is not current, a stopped bot, a spent budget or a person and role
    /// that already have a request.
    async fn change_recorded(
        &self,
        call: &RoleCall,
        current: &CurrentBinding,
        opened: &place::Opened,
        plan: &Plan,
    ) -> RoleStatus {
        // The core stays up from here to the recorded result.
        let _lease = self.registry.retain();
        if self.is_closing() {
            return RoleStatus::Unavailable;
        }
        // The generation and the policy the reference was opened and judged under are the ones the
        // attempt is reserved and sent under: they are not read again here. A policy saved while
        // Discord was looked at (a block, or another role chosen) makes every look below fail, and
        // nothing is reserved.
        let (binding, epochs) = (&current.binding, &current.epochs);
        let role = plan.role.clone();
        // The owner may have stopped the run, changed the binding, chosen another role or ended the
        // subscription while Discord was looked at: the last look before the attempt is recorded.
        // The same look is taken again once it is, and once more right before the request leaves.
        let authorized = || {
            !self.is_closing()
                && !self.faulted.load(Ordering::Acquire)
                && call.live.as_ref().is_none_or(|live| live())
                && self.binding.current().is_some_and(|now| {
                    now.epochs == *epochs
                        && now.binding.bot_user_id == binding.bot_user_id
                        && now.binding.guild_id == binding.guild_id
                        && now.binding.channel_id == binding.channel_id
                        && now.binding.enabled
                        && now.binding.quarantine_role_id.as_ref() == Some(&role)
                        && still_followed(&self.storage, &now, &opened.place)
                })
        };
        if !authorized() {
            return RoleStatus::Unavailable;
        }
        let reservation = DiscordRoleReservation {
            bot_user_id: binding.bot_user_id.to_string(),
            guild_id: binding.guild_id.to_string(),
            member_id: plan.member.to_string(),
            role_id: role.to_string(),
            assigned: call.assigned,
            channel_id: binding.channel_id.to_string(),
            generation: epochs.generation.get(),
            policy: epochs.policy.get(),
            call_id: call.call_id.clone(),
            core_epoch: self.core_epoch.clone(),
            quiet_channels: self
                .link
                .rule_channels(&binding.guild_id, &role)
                .iter()
                .map(ToString::to_string)
                .collect(),
        };
        let attempt_id = match self
            .storage
            .reserve_discord_role(reservation, self.clock.now_ms())
        {
            Ok(DiscordRoleReserve::Reserved { attempt_id }) => attempt_id,
            Ok(DiscordRoleReserve::Paused(_) | DiscordRoleReserve::BudgetExhausted) => {
                return RoleStatus::Paused;
            }
            Ok(DiscordRoleReserve::Busy) | Err(_) => return RoleStatus::Unavailable,
        };
        self.link.roles_changed();
        // The reservation took time: the owner may have stopped the run or ended the subscription
        // since the last look. Nothing has left yet, so the attempt is closed as not applied (it
        // still counts against the budget, like every attempt).
        // Everything the plan rested on is looked at once more now that the attempt is recorded
        // (the person, their hierarchy, the bot's permission and the role): anything that changed
        // while Discord was being asked, or that cannot be established, sends nothing.
        let (result, status) = if authorized() {
            match self
                .adapter
                .role_write_check(&plan.member, &plan.role)
                .await
            {
                Ok(RoleCheck::Allowed { holds }) if holds == plan.holds => {
                    self.send(call, plan, &authorized).await
                }
                _ => (DiscordRoleResult::NotApplied, RoleStatus::Unavailable),
            }
        } else {
            (DiscordRoleResult::NotApplied, RoleStatus::Unavailable)
        };
        if let DiscordRoleResult::NotAppliedPaused(reason) = result {
            tracing::warn!(reason = reason.as_str(), "Discord role changes stopped");
        } else if result == DiscordRoleResult::Unknown {
            tracing::warn!(
                "a Discord role may have been changed; role changes stopped until the owner lifts the stop"
            );
        }
        let settled = self
            .storage
            .settle_discord_role(attempt_id, result, self.clock.now_ms());
        self.link.roles_changed();
        if settled.is_err() {
            // The attempt stays reserved, which the next core reads as unknown. Until the owner
            // acts, this core changes nothing either, whether or not the stop below can be written.
            self.faulted.store(true, Ordering::Release);
            tracing::error!("a Discord role attempt could not be settled in the ledger");
            let _ = self.storage.pause_discord_roles(
                binding.bot_user_id.to_string(),
                binding.guild_id.to_string(),
                DiscordRolePause::OutcomeUnknown,
                self.clock.now_ms(),
            );
            // A change that is not on record is not reported as done: the ledger will read the
            // attempt as of unknown outcome, and so does the agent.
            if status == RoleStatus::Applied {
                return RoleStatus::OutcomeUnknown;
            }
        }
        status
    }

    /// The one request, and the look at the member that says whether it did what was asked.
    async fn send(
        &self,
        call: &RoleCall,
        plan: &Plan,
        authorized: &(dyn Fn() -> bool + Send + Sync),
    ) -> (DiscordRoleResult, RoleStatus) {
        match self
            .adapter
            .set_member_role_gated(&plan.member, &plan.role, call.assigned, authorized)
            .await
        {
            RoleWriteOutcome::Done => {
                // An answer that cannot be read, or that says otherwise, leaves the result
                // unconfirmed: the person stays held and role changes stop.
                match self
                    .adapter
                    .member_holds_role(&plan.member, &plan.role)
                    .await
                {
                    Ok(Some(holds)) if holds == call.assigned => {
                        (DiscordRoleResult::Applied, RoleStatus::Applied)
                    }
                    _ => (DiscordRoleResult::Unknown, RoleStatus::OutcomeUnknown),
                }
            }
            RoleWriteOutcome::NotDone(RestError::Unauthorized) => (
                DiscordRoleResult::NotAppliedPaused(DiscordRolePause::Unauthorized),
                RoleStatus::Paused,
            ),
            RoleWriteOutcome::NotDone(RestError::Forbidden) => (
                DiscordRoleResult::NotAppliedPaused(DiscordRolePause::Forbidden),
                RoleStatus::Paused,
            ),
            RoleWriteOutcome::NotDone(_) => {
                (DiscordRoleResult::NotApplied, RoleStatus::Unavailable)
            }
            RoleWriteOutcome::OutcomeUnknown(_) => {
                (DiscordRoleResult::Unknown, RoleStatus::OutcomeUnknown)
            }
        }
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

/// The hold of one connection, read from the ledger afresh at each question: a member whose role
/// change is reserved, or of unknown outcome, under a rule this connection has. A ledger that cannot
/// be read holds everyone, because nothing can be ruled out then.
pub(super) struct StorageHold {
    pub(super) storage: StorageHandle,
    pub(super) channel: String,
}

impl std::fmt::Debug for StorageHold {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StorageHold")
            .finish_non_exhaustive()
    }
}

impl super::adapter::RoleHold for StorageHold {
    fn holds(&self, member: &DiscordId) -> bool {
        self.storage
            .discord_role_quiet_members(self.channel.clone())
            .map_or(true, |held| held.iter().any(|held| held == member.as_str()))
    }
}
