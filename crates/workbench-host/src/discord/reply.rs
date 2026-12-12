//! Replying to Discord (ADR 0047 §3): who may send, how often, and what stops it.
//!
//! The permission to send comes from the owner and from nowhere else: the binding's
//! `auto_reply` setting, or the owner's approval of one reply. Whoever wrote the message,
//! whatever they claim or mention, changes neither. A reply is built once (credentials
//! masked, mentions off), and that one value is what the owner sees, what the digest binds
//! and what is posted.
//!
//! Nothing here registers a tool or starts by itself. PR 5 builds one [`ReplyService`] per
//! binding next to its adapter and calls [`ReplyService::reply`] from the `discord_reply`
//! tool.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use config::{ConfirmedReply, DiscordBinding, DiscordEpochs, DiscordId};
use sandbox::approval::{ApprovalId, ApprovalOutcome, ApprovalRegistry, DiscordReplyConfirmation};
use serde_json::json;
use storage::StorageHandle;
use storage::discord_reply::{
    DiscordReplyAttemptState, DiscordReplyMode, DiscordReplyPause, DiscordReplyReservation,
    DiscordReplyReserve, DiscordReplyResult,
};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use workbench_protocol::envelope::{Actor, Provenance};

use super::adapter::{DiscordAdapter, PostOutcome, SendRefused};
use super::place::{self, Place, Write};
use super::refs::IssuedRefs;
use super::rest::RestError;

/// How long the owner has to decide one reply before it lapses.
pub const CONFIRMATION_TTL: Duration = Duration::from_secs(10 * 60);
/// Replies waiting for the owner at once. More are refused rather than queued, so an agent
/// cannot pile requests onto the owner.
pub const MAX_PENDING_CONFIRMATIONS: usize = 5;

/// What `discord_reply` answers: a fixed state, never a response of Discord.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyStatus {
    /// Discord created the reply.
    Sent,
    /// The channel has no automatic replies. The owner is asked; nothing was sent.
    AwaitingConfirmation,
    /// Not sent, and the reason is not told: a reference that does not open, a message that
    /// is hidden or gone, a message already answered, a failed or limited request all look
    /// alike.
    Unavailable,
    /// The text cannot be sent as it is: empty, too long or with control characters.
    TextRejected,
    /// Not sent: the budget of the window is spent, or the owner has to look first.
    Paused,
    /// Discord may have created the reply. It is never sent again for this message.
    OutcomeUnknown,
}

impl ReplyStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::AwaitingConfirmation => "awaiting_confirmation",
            Self::Unavailable => "unavailable",
            Self::TextRejected => "text_rejected",
            Self::Paused => "paused",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }
}

/// Why an owner-side operation was refused.
#[derive(Debug, thiserror::Error)]
pub enum ReplyError {
    #[error("only the owner can do this")]
    NotTheOwner,
    #[error("there is no current Discord binding")]
    NoBinding,
    #[error("the reply ledger could not be used: {0}")]
    Storage(#[from] storage::StorageError),
}

/// The wall clock, as a number of milliseconds, so a test can move it.
pub trait Clock: Send + Sync + 'static {
    fn now_ms(&self) -> i64;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
            })
    }
}

/// The binding and the epochs it is under right now.
#[derive(Debug, Clone)]
pub struct CurrentBinding {
    pub binding: DiscordBinding,
    pub epochs: DiscordEpochs,
}

/// Where the service asks what the binding is now. It answers from a fresh resolution each
/// time, so a moved, disabled or re-assigned binding stops being current at once.
pub trait BindingSource: Send + Sync + 'static {
    fn current(&self) -> Option<CurrentBinding>;
}

impl<F> BindingSource for F
where
    F: Fn() -> Option<CurrentBinding> + Send + Sync + 'static,
{
    fn current(&self) -> Option<CurrentBinding> {
        self()
    }
}

/// What became of a reply the owner approved, told to whoever listens (the owner-facing
/// surface). It names the message and a fixed state; it carries no text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedReplyOutcome {
    pub target_message_id: DiscordId,
    pub status: ReplyStatus,
}

/// One `discord_reply` call, as the tool received it. `run_id`, `thread_id` and `call_id`
/// are stamped by the runtime, never taken from the agent's arguments.
#[derive(Clone)]
pub struct ReplyCall {
    pub run_id: String,
    pub thread_id: Option<String>,
    pub call_id: String,
    pub message_ref: String,
    pub text: String,
    /// Asked again right before the POST: whether the run that made the call is still the
    /// current intake run of the connection (not stopped, not replaced). `None` is a call that
    /// has no run to lose, which only a test makes.
    pub live: Option<CallLive>,
}

/// Whether the caller of a reply is still allowed to send.
pub type CallLive = Arc<dyn Fn() -> bool + Send + Sync>;

impl std::fmt::Debug for ReplyCall {
    // The reference and the text are left out: neither belongs in a log line.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReplyCall")
            .field("run_id", &self.run_id)
            .field("call_id", &self.call_id)
            .finish_non_exhaustive()
    }
}

/// Whether a reply of this place goes out without asking: the owner decides it place by place,
/// `auto_reply` for the parent and `thread_auto_reply` for a thread the owner follows. Neither
/// implies the other, and neither is a permission to follow a thread or to write to an
/// unfollowed one (the subscription is checked apart, in the same gate).
fn auto_reply_allowed(binding: &DiscordBinding, reply: &ConfirmedReply) -> bool {
    if reply.thread().is_some() {
        binding.thread_auto_reply
    } else {
        binding.auto_reply
    }
}

/// Where a decided reply goes, as the place its target's reference opened to.
fn place_of(reply: &ConfirmedReply) -> Place {
    match reply.thread() {
        None => Place::Parent,
        Some((thread, subscription)) => Place::Thread {
            thread: thread.clone(),
            subscription,
        },
    }
}

/// A reply in the parent needs no subscription; a reply in a thread needs the one its target's
/// reference was issued under, still current: a thread unsubscribed since, or unsubscribed and
/// subscribed again, sends nothing.
fn thread_is_followed(
    storage: &StorageHandle,
    current: &CurrentBinding,
    reply: &ConfirmedReply,
) -> bool {
    reply.thread().is_none_or(|(thread, subscription)| {
        place::subscription_is_current(
            storage,
            &current.binding,
            &current.epochs,
            thread,
            subscription,
        )
    })
}

struct Inner {
    storage: StorageHandle,
    adapter: Arc<DiscordAdapter>,
    registry: Arc<ApprovalRegistry>,
    binding: Arc<dyn BindingSource>,
    clock: Arc<dyn Clock>,
    refs: Arc<IssuedRefs>,
    core_epoch: String,
    waiting: Mutex<BTreeSet<DiscordId>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    closing: AtomicBool,
    /// The ledger could not record a result: nothing is sent until the owner re-enables.
    faulted: AtomicBool,
    stop: watch::Sender<bool>,
    /// Raised after what the replies show may have changed. It only stores a permit: nothing
    /// waits for the poll, its gate or a shutdown behind it.
    status: std::sync::OnceLock<super::status::StatusSignal>,
    /// Names for the card only; see [`super::names`].
    names: std::sync::OnceLock<Arc<super::names::NameBook>>,
    /// What the card says of the post a reply is for; see [`HandOffSource`].
    hand_off: std::sync::OnceLock<Arc<HandOffSource>>,
    outcomes: broadcast::Sender<ApprovedReplyOutcome>,
}

/// What the owner's card is told about the handed-on post a reply is for.
pub struct HandOffAsk<'a> {
    pub call: &'a ReplyCall,
    pub current: &'a CurrentBinding,
    pub reply: &'a ConfirmedReply,
}

/// Where the card finds out which conversation a post was handed to and what it reported: the host
/// answers from the ledger, and only for a reply it can tie to one post of the conversation chosen
/// now. `None` leaves the field out of the card; it never changes what is sent or approved.
pub type HandOffSource = dyn Fn(&HandOffAsk<'_>) -> Option<workbench_protocol::namespaces::settings::DiscordReplyHandOff>
    + Send
    + Sync;

/// The reply side of one binding.
pub struct ReplyService {
    inner: Arc<Inner>,
}

/// Holds a target while an owner's decision on it is outstanding.
struct WaitingSlot {
    inner: Arc<Inner>,
    target: DiscordId,
}

impl Drop for WaitingSlot {
    fn drop(&mut self) {
        self.inner
            .waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.target);
    }
}

impl ReplyService {
    /// Start the service of one binding. Attempts that an earlier core left reserved ended
    /// in the dark: they are settled as unknown, which stops automatic replies until the
    /// owner re-enables them.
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
            storage.settle_orphaned_discord_replies(core_epoch.clone(), clock.now_ms())?;
        if settled > 0 {
            tracing::warn!(
                settled,
                "a Discord reply was left unsettled by an earlier core; replies are stopped until the owner re-enables them"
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
                waiting: Mutex::default(),
                tasks: Mutex::default(),
                closing: AtomicBool::new(false),
                faulted: AtomicBool::new(false),
                stop: watch::channel(false).0,
                outcomes: broadcast::channel(16).0,
                status: std::sync::OnceLock::new(),
                names: std::sync::OnceLock::new(),
                hand_off: std::sync::OnceLock::new(),
            }),
        })
    }

    /// Handle one `discord_reply` call.
    pub async fn reply(&self, call: ReplyCall) -> ReplyStatus {
        let inner = &self.inner;
        if inner.is_closing() {
            return ReplyStatus::Unavailable;
        }
        if inner.faulted.load(Ordering::Acquire) {
            return ReplyStatus::Paused;
        }
        let Some(current) = inner.binding.current() else {
            return ReplyStatus::Unavailable;
        };
        let CurrentBinding { binding, epochs } = &current;
        match inner.storage.discord_reply_pause(
            binding.bot_user_id.to_string(),
            binding.channel_id.to_string(),
        ) {
            Ok(None) => {}
            Ok(Some(_)) => return ReplyStatus::Paused,
            Err(_) => return ReplyStatus::Unavailable,
        }
        let Ok(opened) = place::open_for_reply(&inner.refs, &call.message_ref, binding, epochs)
        else {
            return ReplyStatus::Unavailable;
        };
        let Some(card) = inner
            .replyable_target(&current, &opened.place, &opened.message)
            .await
        else {
            return ReplyStatus::Unavailable;
        };
        // A reference earned by a candidate's terminal outcome is the intake run's own, and holds only while
        // that candidate and its route are current.
        if let Some(warrant) = opened.scoped.warrant()
            && (warrant.intake_run_id != call.run_id || !inner.warrant_holds(warrant))
        {
            return ReplyStatus::Unavailable;
        }
        let masked = inner.adapter.mask_reply_text(&call.text);
        let built = match &opened.place {
            Place::Parent => ConfirmedReply::new(binding, epochs, &opened.scoped, masked),
            Place::Thread { .. } => {
                ConfirmedReply::new_in_thread(binding, epochs, &opened.scoped, masked)
            }
        };
        let Ok(reply) = built else {
            return ReplyStatus::TextRejected;
        };
        if inner.adapter.check_reply(binding, epochs, &reply).is_err() {
            return ReplyStatus::Unavailable;
        }
        if auto_reply_allowed(binding, &reply) {
            inner
                .send(&reply, DiscordReplyMode::Auto, None, call.live.as_ref())
                .await
        } else {
            inner.ask_owner(&call, &current, reply, &card)
        }
    }

    /// The owner re-enables replies after a stop. Only a human through an interface can:
    /// an agent, however it got here, cannot. A message of unknown outcome stays answered.
    ///
    /// # Errors
    /// [`ReplyError::NotTheOwner`], [`ReplyError::NoBinding`] or a ledger failure.
    pub fn reenable_auto_reply(&self, provenance: &Provenance) -> Result<bool, ReplyError> {
        if provenance.validate().is_err() || provenance.actor != Actor::Human {
            return Err(ReplyError::NotTheOwner);
        }
        let current = self.inner.binding.current().ok_or(ReplyError::NoBinding)?;
        // A recording failure left this core's own reservations open, and the sweep that
        // settles reservations only looks at other cores. Whatever may have been posted
        // while the ledger could not be written becomes unknown first, so its targets stay
        // answered and the stop it implies is the one the owner then lifts.
        if self.inner.faulted.load(Ordering::Acquire) {
            self.inner.storage.settle_open_discord_replies(
                current.binding.bot_user_id.to_string(),
                current.binding.channel_id.to_string(),
                self.inner.clock.now_ms(),
            )?;
        }
        let reenabled = self.inner.storage.reenable_discord_replies(
            current.binding.bot_user_id.to_string(),
            current.binding.channel_id.to_string(),
        )?;
        self.inner.faulted.store(false, Ordering::Release);
        self.inner.raise_status();
        Ok(reenabled)
    }

    /// Stop replies because the bot or the destination can no longer be vouched for. The
    /// connection supervisor calls it when verification fails; only the owner lifts it.
    ///
    /// # Errors
    /// [`ReplyError::NoBinding`] or a ledger failure.
    pub fn suspend_auto_reply(&self, reason: DiscordReplyPause) -> Result<(), ReplyError> {
        let current = self.inner.binding.current().ok_or(ReplyError::NoBinding)?;
        self.inner.storage.pause_discord_replies(
            current.binding.bot_user_id.to_string(),
            current.binding.channel_id.to_string(),
            reason,
            self.inner.clock.now_ms(),
        )?;
        self.inner.raise_status();
        Ok(())
    }

    /// Hears what became of each reply the owner approved.
    pub fn approved_outcomes(&self) -> broadcast::Receiver<ApprovedReplyOutcome> {
        self.inner.outcomes.subscribe()
    }

    /// Where the card finds the names of the places it says. Set once; without it every name is
    /// "unknown".
    pub fn set_names(&self, names: Arc<super::names::NameBook>) {
        let _ = self.inner.names.set(names);
    }

    /// Where the card learns which conversation the post it is about was handed to. Set once.
    pub fn set_hand_off(&self, source: Arc<HandOffSource>) {
        let _ = self.inner.hand_off.set(source);
    }

    /// Where the service says that what it shows may have changed. Set once.
    pub fn set_status_signal(&self, signal: super::status::StatusSignal) {
        let _ = self.inner.status.set(signal);
    }

    /// The ledger could not record a result: nothing is sent until the owner re-enables.
    pub fn is_faulted(&self) -> bool {
        self.inner.faulted.load(Ordering::Acquire)
    }

    /// The service is told to stop (and `shutdown` has begun) once this turns true.
    #[cfg(test)]
    pub(super) fn stopping(&self) -> watch::Receiver<bool> {
        self.inner.stop.subscribe()
    }

    /// The messages the owner is asked about now, one confirmation each.
    pub fn awaiting_targets(&self) -> Vec<DiscordId> {
        self.inner
            .waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// Replies waiting for the owner.
    pub fn pending_confirmations(&self) -> usize {
        self.inner
            .waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// End the service with the core: waiting confirmations lapse, nothing new starts, and
    /// a POST that is under way finishes and is recorded before this returns.
    pub async fn shutdown(&self) {
        self.inner.closing.store(true, Ordering::Release);
        self.inner.stop.send_replace(true);
        let tasks = std::mem::take(
            &mut *self
                .inner
                .tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for task in tasks {
            let _ = task.await;
        }
    }
}

/// What the owner's card says of the message a reply answers and of the thread it is in: names,
/// read from Discord just before the card is shown. Never the text of the message: that is for
/// `discord_read` alone. None of it reaches an agent, and none of it binds the approval: the digest
/// does, with the real IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TargetCard {
    thread_title: Option<String>,
    author_name: Option<String>,
}

impl TargetCard {
    /// "to alice". A name that could not be read is said so, never replaced by an ID.
    fn replying_to(&self) -> String {
        format!(
            "to {}",
            self.author_name.as_deref().unwrap_or("Unknown author")
        )
    }
}

impl Inner {
    fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    /// The message as the owner's card says it, when it is, now, a human's message that the
    /// owner's rules let the agent read, in a place that may be written to now (for a thread:
    /// still under the subscription of the reference, and still shown). Anything that cannot be
    /// shown is not: the answer of Discord, the roles of the author and the rules all have to say
    /// yes. The names it holds are those the same answers gave, so a thread renamed since it was
    /// read is shown under its present title.
    async fn replyable_target(
        &self,
        current: &CurrentBinding,
        place: &Place,
        target: &DiscordId,
    ) -> Option<TargetCard> {
        let writable = place::writable(
            &self.storage,
            &self.adapter,
            &current.binding,
            &current.epochs,
            place,
            Write::Reply,
        )
        .await?;
        let post =
            place::visible_human_post(&self.adapter, &current.binding, place, target).await?;
        if let (Place::Thread { thread, .. }, Some(title)) = (place, &writable.thread_title)
            && let Some(names) = self.names.get()
        {
            names.record_thread(thread, title);
        }
        if let Some(names) = self.names.get() {
            let (thread, subscription) = match place {
                Place::Parent => (None, 0),
                Place::Thread {
                    thread,
                    subscription,
                } => (Some(thread.to_string()), *subscription),
            };
            names.confirm_post(
                target,
                super::names::PostFact {
                    guild: current.binding.guild_id.to_string(),
                    channel: current.binding.channel_id.to_string(),
                    thread,
                    subscription,
                    generation: current.epochs.generation.get(),
                    policy: current.epochs.policy.get(),
                    author_name: post.author_name.clone(),
                    confirmed_ms: 0,
                },
                self.clock.now_ms(),
            );
        }
        Some(TargetCard {
            thread_title: writable.thread_title,
            author_name: post.author_name,
        })
    }

    /// Where a reply goes, for the owner's card: names only, never an ID. The card is read by a
    /// person; what the approval is bound to is the digest of the confirmed reply, which holds the
    /// IDs. A name the core has not seen is said so; it is never replaced by an ID.
    fn destination_label(
        &self,
        binding: &DiscordBinding,
        thread: Option<&DiscordId>,
        thread_title: Option<&str>,
    ) -> String {
        let names = self.names.get();
        let unknown =
            |name: Option<String>, fallback: &str| name.unwrap_or_else(|| fallback.to_owned());
        let mut label = format!(
            "{} › {}",
            unknown(
                names.and_then(|names| names.guild(&binding.guild_id)),
                "Unknown server"
            ),
            unknown(
                names.and_then(|names| names.channel(&binding.channel_id)),
                "Unknown channel"
            ),
        );
        if let Some(thread) = thread {
            label.push_str(" › ");
            label.push_str(&unknown(
                thread_title
                    .map(str::to_owned)
                    .or_else(|| names.and_then(|names| names.thread(thread))),
                "Unknown thread",
            ));
        }
        label
    }

    /// The channel does not allow automatic replies: put the one reply in front of the
    /// owner and return at once. The wait belongs to the host, not to the tool call.
    fn ask_owner(
        self: &Arc<Self>,
        call: &ReplyCall,
        current: &CurrentBinding,
        reply: ConfirmedReply,
        card: &TargetCard,
    ) -> ReplyStatus {
        let binding = &current.binding;
        // A message that already has a reply, under way or of unknown outcome, is not worth the
        // owner's attention: the ledger would refuse it after the approval anyway.
        match self
            .storage
            .discord_reply_attempts(binding.channel_id.to_string())
        {
            Ok(attempts)
                if attempts.iter().all(|attempt| {
                    attempt.target_message_id != reply.target().as_str()
                        || attempt.state == DiscordReplyAttemptState::NotDelivered
                }) => {}
            _ => return ReplyStatus::Unavailable,
        }
        let target = reply.target().clone();
        {
            let mut waiting = self
                .waiting
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if waiting.len() >= MAX_PENDING_CONFIRMATIONS || !waiting.insert(target.clone()) {
                return ReplyStatus::Unavailable;
            }
        }
        let slot = WaitingSlot {
            inner: self.clone(),
            target: target.clone(),
        };
        let digest = reply.digest_hex();
        let destination = self.destination_label(
            binding,
            reply.thread().map(|(thread, _)| thread),
            card.thread_title.as_deref(),
        );
        let mut input = json!({
            "action": "Send one reply to a Discord message",
            "destination": destination,
            "replying_to": card.replying_to(),
            "text": reply.text(),
            "digest": digest,
            "mentions": "none: @everyone, @here, roles, users and the replied user are not pinged",
            "link_previews": "suppressed",
            "decide_within_minutes": CONFIRMATION_TTL.as_secs() / 60,
        });
        if let Some(hand_off) = self.hand_off.get().and_then(|source| {
            source(&HandOffAsk {
                call,
                current,
                reply: &reply,
            })
        }) && let Ok(hand_off) = serde_json::to_value(hand_off)
        {
            input["handed_off"] = hand_off;
        }
        // The list of approvals is read without the owner's provenance: it carries no name of a place
        // or of a person. Those are in the full input, which only the owner's ingress can fetch.
        let summary = "Discord reply".to_owned();
        let Ok(pending) = self.registry.register_discord_reply(
            DiscordReplyConfirmation {
                run_id: &call.run_id,
                thread_id: call.thread_id.as_deref(),
                call_id: &call.call_id,
                input,
                summary,
            },
            CONFIRMATION_TTL,
        ) else {
            return ReplyStatus::Unavailable;
        };
        let approval_id = pending.id().clone();
        let inner = self.clone();
        let mut stop = self.stop.subscribe();
        let handle = tokio::spawn(async move {
            let _slot = slot;
            let outcome = tokio::select! {
                outcome = pending.wait() => outcome,
                // Dropping the wait cancels the request in the registry.
                _ = stop.wait_for(|stopping| *stopping) => return,
            };
            if outcome != ApprovalOutcome::Approved || reply.digest_hex() != digest {
                return;
            }
            let status = inner.send_approved(&reply, &approval_id).await;
            // Nobody listening is fine: the ledger has the record.
            let _ = inner.outcomes.send(ApprovedReplyOutcome {
                target_message_id: reply.target().clone(),
                status,
            });
            // What the replies show may have changed. This stores a permit and returns: the
            // task `shutdown` waits for never waits for the poll, its gate or a connection.
            inner.raise_status();
        });
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tasks.retain(|task| !task.is_finished());
        tasks.push(handle);
        ReplyStatus::AwaitingConfirmation
    }

    /// Whether what a reply-only reference rested on still holds: the candidate is live, its route is
    /// the current one and the intake run took its terminal outcome. A reply of an ordinary reference
    /// has no such warrant and is unaffected.
    fn warrant_holds(&self, warrant: &config::CandidateWarrant) -> bool {
        self.storage
            .discord_candidate_reread_post(
                warrant.candidate_id.clone(),
                warrant.intake_run_id.clone(),
            )
            .ok()
            .flatten()
            .is_some()
    }

    fn reply_warrant_holds(&self, reply: &ConfirmedReply) -> bool {
        reply
            .warrant()
            .is_none_or(|warrant| self.warrant_holds(warrant))
    }

    /// The owner approved: everything the approval rested on is looked at again before the
    /// one POST. A reply decided under another connection or policy, a message that is gone
    /// or no longer visible, or a service that is ending sends nothing.
    async fn send_approved(&self, reply: &ConfirmedReply, approval: &ApprovalId) -> ReplyStatus {
        let Some(current) = self.binding.current() else {
            return ReplyStatus::Unavailable;
        };
        if !self.reply_warrant_holds(reply)
            || !reply.is_current(&current.binding, &current.epochs)
            || self
                .replyable_target(&current, &place_of(reply), reply.target())
                .await
                .is_none()
        {
            return ReplyStatus::Unavailable;
        }
        let status = self
            .send(reply, DiscordReplyMode::Confirmed, Some(approval), None)
            .await;
        tracing::info!(
            status = status.as_str(),
            "an approved Discord reply was handled"
        );
        status
    }

    /// Reserve, POST once, settle. Nothing is posted before the attempt is in the ledger,
    /// and nothing is posted for a reply that is not current, a stopped bot, a spent budget
    /// or a message already answered.
    async fn send(
        &self,
        reply: &ConfirmedReply,
        mode: DiscordReplyMode,
        approval: Option<&ApprovalId>,
        live: Option<&CallLive>,
    ) -> ReplyStatus {
        let status = self.send_recorded(reply, mode, approval, live).await;
        self.raise_status();
        status
    }

    fn raise_status(&self) {
        if let Some(signal) = self.status.get() {
            signal.raise();
        }
    }

    async fn send_recorded(
        &self,
        reply: &ConfirmedReply,
        mode: DiscordReplyMode,
        approval: Option<&ApprovalId>,
        live: Option<&CallLive>,
    ) -> ReplyStatus {
        // The core stays up from here to the recorded result.
        let _lease = self.registry.retain();
        if self.is_closing() {
            return ReplyStatus::Unavailable;
        }
        let Some(current) = self.binding.current() else {
            return ReplyStatus::Unavailable;
        };
        let (binding, epochs) = (&current.binding, &current.epochs);
        // The owner may have stopped the run, changed the binding or let the approval lapse
        // while what the reply rested on was looked at again: the last look before the
        // attempt is recorded. The same look is taken again once it is.
        let authorized = || {
            !self.is_closing()
                && !self.faulted.load(Ordering::Acquire)
                && approval.is_none_or(|id| self.registry.approval_still_live(id))
                && live.is_none_or(|live| live())
                && self.reply_warrant_holds(reply)
                && self.binding.current().is_some_and(|now| {
                    now.epochs == *epochs
                        && reply.is_current(&now.binding, &now.epochs)
                        && (mode != DiscordReplyMode::Auto
                            || auto_reply_allowed(&now.binding, reply))
                        && thread_is_followed(&self.storage, &now, reply)
                })
        };
        if !authorized()
            || !reply.is_current(binding, epochs)
            || (mode == DiscordReplyMode::Auto && !auto_reply_allowed(binding, reply))
            || self.adapter.check_reply(binding, epochs, reply).is_err()
        {
            return ReplyStatus::Unavailable;
        }
        let reservation = DiscordReplyReservation {
            bot_user_id: binding.bot_user_id.to_string(),
            channel_id: binding.channel_id.to_string(),
            generation: epochs.generation.get(),
            policy: epochs.policy.get(),
            target_message_id: reply.target().to_string(),
            digest: reply.digest_hex(),
            mode,
            core_epoch: self.core_epoch.clone(),
        };
        let attempt_id = match self
            .storage
            .reserve_discord_reply(reservation, self.clock.now_ms())
        {
            Ok(DiscordReplyReserve::Reserved { attempt_id }) => attempt_id,
            Ok(DiscordReplyReserve::Paused(_) | DiscordReplyReserve::BudgetExhausted) => {
                return ReplyStatus::Paused;
            }
            Ok(DiscordReplyReserve::TargetTaken) | Err(_) => return ReplyStatus::Unavailable,
        };
        // The reservation took time: the owner may have stopped the run or the approval may
        // have lapsed since the last look. Nothing has left yet, so the attempt is closed as
        // not delivered and the target is free again.
        if !authorized() {
            if self
                .storage
                .settle_discord_reply(
                    attempt_id,
                    DiscordReplyResult::NotDelivered,
                    self.clock.now_ms(),
                )
                .is_err()
            {
                self.faulted.store(true, Ordering::Release);
            }
            return ReplyStatus::Unavailable;
        }
        let (result, status) = match self
            .adapter
            .post_reply_gated(binding, epochs, reply, &authorized)
            .await
        {
            Ok(PostOutcome::Sent { .. }) => (DiscordReplyResult::Sent, ReplyStatus::Sent),
            Ok(PostOutcome::NotDelivered(RestError::Unauthorized)) => (
                DiscordReplyResult::NotDeliveredPaused(DiscordReplyPause::Unauthorized),
                ReplyStatus::Paused,
            ),
            // A refusal for one thread (it may be locked, or its permissions differ) does not say that
            // the bot may not write to the parent or to another thread: it stops nothing else.
            Ok(PostOutcome::NotDelivered(RestError::Forbidden)) if reply.thread().is_some() => {
                (DiscordReplyResult::NotDelivered, ReplyStatus::Unavailable)
            }
            Ok(PostOutcome::NotDelivered(RestError::Forbidden)) => (
                DiscordReplyResult::NotDeliveredPaused(DiscordReplyPause::Forbidden),
                ReplyStatus::Paused,
            ),
            Ok(PostOutcome::NotDelivered(_)) => {
                (DiscordReplyResult::NotDelivered, ReplyStatus::Unavailable)
            }
            Ok(PostOutcome::OutcomeUnknown(_)) => {
                (DiscordReplyResult::Unknown, ReplyStatus::OutcomeUnknown)
            }
            Err(SendRefused::WrongDestination | SendRefused::UnexpectedPayload) => (
                DiscordReplyResult::NotDeliveredPaused(DiscordReplyPause::Identity),
                ReplyStatus::Paused,
            ),
            Err(SendRefused::NotCurrent | SendRefused::SecretInText) => {
                (DiscordReplyResult::NotDelivered, ReplyStatus::Unavailable)
            }
        };
        if let DiscordReplyResult::NotDeliveredPaused(reason) = result {
            tracing::warn!(reason = reason.as_str(), "Discord replies stopped");
        } else if result == DiscordReplyResult::Unknown {
            tracing::warn!(
                "a Discord reply may have been sent; replies stopped until the owner re-enables them"
            );
        }
        if self
            .storage
            .settle_discord_reply(attempt_id, result, self.clock.now_ms())
            .is_err()
        {
            // The attempt stays reserved, which the next core reads as unknown. Until the
            // owner acts, this core sends nothing either, whether or not the stop below can
            // be written.
            self.faulted.store(true, Ordering::Release);
            tracing::error!("a Discord reply attempt could not be settled in the ledger");
            let _ = self.storage.pause_discord_replies(
                binding.bot_user_id.to_string(),
                binding.channel_id.to_string(),
                DiscordReplyPause::OutcomeUnknown,
                self.clock.now_ms(),
            );
        }
        status
    }
}
