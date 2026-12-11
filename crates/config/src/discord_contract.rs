//! The values that cross between the Discord detection, delivery and tool stages
//! (ADR 0047 §2, §3). None of them can carry a message body except the confirmed
//! reply, which is text evorch itself will send.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::discord_epoch::{ConnectionGeneration, DiscordEpochs, PolicyVersion};
use crate::discord_trust::{MessageMentions, RoleResolution, TrustDecision, Visibility};
use crate::types::discord::{DiscordBinding, DiscordId, DiscordStanding, Framed};

/// Who wrote a message, as far as detection may care.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorKind {
    Human,
    Bot,
    Webhook,
    System,
}

/// What one page of channel history yields per message. There is no field for the
/// body, an attachment or a quoted message: detection data never holds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedMessage {
    pub id: DiscordId,
    pub author: DiscordId,
    pub kind: AuthorKind,
    pub mentions: MessageMentions,
}

/// A new message worth a notice, without anything the author wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeCandidate {
    pub message: DiscordId,
    pub generation: ConnectionGeneration,
    pub policy: PolicyVersion,
    pub standing: DiscordStanding,
    pub direct_mention: bool,
}

impl NoticeCandidate {
    /// A candidate only for an enabled binding and a new human message from someone who
    /// is neither the bot itself nor ignored or blocked. Everything else yields nothing,
    /// so a suppressed message leaves no record and no count.
    pub fn from_detected(
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        message: &DetectedMessage,
        roles: RoleResolution<'_>,
    ) -> Option<Self> {
        if !binding.enabled
            || message.kind != AuthorKind::Human
            || message.author == binding.bot_user_id
        {
            return None;
        }
        let decision = binding.judge_author(&message.author, roles);
        decision.visibility.can_notify().then(|| Self {
            message: message.id.clone(),
            generation: epochs.generation,
            policy: epochs.policy,
            standing: decision.standing,
            direct_mention: message.mentions.directly_mentions(&binding.bot_user_id),
        })
    }
}

/// Judgement at the moment of use, for read and reply. Hidden means "not there".
pub fn current_visibility(
    binding: &DiscordBinding,
    author: &DiscordId,
    roles: RoleResolution<'_>,
) -> TrustDecision {
    if !binding.enabled {
        return TrustDecision {
            visibility: Visibility::Hidden,
            standing: DiscordStanding::General,
            description: None,
        };
    }
    binding.judge_author(author, roles)
}

/// The service an intake belongs to. Only Discord has one today; a reference names its
/// service so that one service's reference can never open another's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntakeService {
    Discord,
}

/// Whose a reference is: the project, the service and the evorch thread of one intake
/// (ADR 0049 §5). A reference issued for one intake never opens for another, even for
/// another thread of the same project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntakeKey {
    service: IntakeService,
    project_root: PathBuf,
    intake_thread: String,
}

impl DiscordBinding {
    pub fn intake_key(&self) -> IntakeKey {
        IntakeKey {
            service: IntakeService::Discord,
            project_root: self.project_root.clone(),
            intake_thread: self.intake_thread.clone(),
        }
    }
}

/// What a scoped value refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    /// A message the agent may reply to.
    Message,
    /// Where `discord_read` continues.
    Cursor,
    /// A registered parent channel the agent may read (ADR 0049 §3).
    Source,
    /// A public thread of a registered parent (ADR 0049 §3).
    Thread,
    /// A message in a thread whose subscription was current when it was issued.
    ThreadMessage,
}

/// The one failure of opening a reference. It deliberately says nothing about why:
/// malformed, never issued, from another intake or connection, from an older policy,
/// evicted, expired and not visible all look alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefUnavailable;

/// What a reference handle stands for: a message or a cursor of one intake's connection
/// under the policy that issued it. It names a message but proves nothing about it:
/// visibility is judged again at each use. The agent never sees these fields, only the
/// handle of a [`RefTable`], so the scope cannot be written by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedRef {
    kind: RefKind,
    intake: IntakeKey,
    generation: ConnectionGeneration,
    policy: PolicyVersion,
    guild: DiscordId,
    channel: DiscordId,
    message: DiscordId,
    /// The public thread of `channel` this stands in, if any. A reference of a thread never
    /// opens as one of the parent, and the other way round.
    thread: Option<DiscordId>,
    /// The subscription of the thread that was current when this was issued.
    subscription: u64,
    /// Opens for a reply and for nothing else (not a deletion, not a role change, not a proposal),
    /// and only while the candidate and intake run it was issued for are current.
    reply_only: Option<CandidateWarrant>,
}

/// What a reply-only reference rests on: the candidate whose terminal outcome the intake run took.
/// It is judged again, against the ledger, at every use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateWarrant {
    pub candidate_id: String,
    pub intake_run_id: String,
}

/// What a reference of a thread names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadTarget<'a> {
    pub thread: &'a DiscordId,
    pub message: &'a DiscordId,
    pub subscription: u64,
}

impl ScopedRef {
    pub fn issue(
        kind: RefKind,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        message: DiscordId,
    ) -> Self {
        Self {
            kind,
            intake: binding.intake_key(),
            generation: epochs.generation,
            policy: epochs.policy,
            guild: binding.guild_id.clone(),
            channel: binding.channel_id.clone(),
            message,
            thread: None,
            subscription: 0,
            reply_only: None,
        }
    }

    /// The same message, for a reply to it only, bound to the candidate and the intake run whose
    /// terminal outcome earned it.
    #[must_use]
    pub fn reply_only(mut self, warrant: CandidateWarrant) -> Self {
        self.reply_only = Some(warrant);
        self
    }

    /// Whether this opens for a reply to the message and for nothing else.
    pub fn is_reply_only(&self) -> bool {
        self.reply_only.is_some()
    }

    /// The candidate and intake run a reply-only reference was issued for.
    pub fn warrant(&self) -> Option<&CandidateWarrant> {
        self.reply_only.as_ref()
    }

    /// A reference that stands in `thread`, under the subscription of it that is current now.
    pub fn issue_in_thread(
        kind: RefKind,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        thread: DiscordId,
        message: DiscordId,
        subscription: u64,
    ) -> Self {
        Self {
            thread: Some(thread),
            subscription,
            ..Self::issue(kind, binding, epochs, message)
        }
    }

    fn belongs(
        &self,
        kind: RefKind,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
    ) -> Result<(), RefUnavailable> {
        if !binding.enabled
            || self.kind != kind
            || self.intake != binding.intake_key()
            || self.generation != epochs.generation
            || self.policy != epochs.policy
            || self.guild != binding.guild_id
            || self.channel != binding.channel_id
        {
            return Err(RefUnavailable);
        }
        Ok(())
    }

    /// The message this names, if it is of `kind` and still belongs to the binding's
    /// intake, current connection and policy. Expiry belongs to the [`RefTable`] that
    /// holds the handle.
    pub fn open(
        &self,
        kind: RefKind,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
    ) -> Result<&DiscordId, RefUnavailable> {
        self.belongs(kind, binding, epochs)?;
        if self.thread.is_some() {
            return Err(RefUnavailable);
        }
        Ok(&self.message)
    }

    /// What this names if it stands in a thread, is of `kind` and still belongs to the
    /// binding's intake, connection and policy. Whether the subscription it carries is still
    /// the current one is for the caller to compare.
    pub fn open_in_thread(
        &self,
        kind: RefKind,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
    ) -> Result<ThreadTarget<'_>, RefUnavailable> {
        self.belongs(kind, binding, epochs)?;
        let thread = self.thread.as_ref().ok_or(RefUnavailable)?;
        Ok(ThreadTarget {
            thread,
            message: &self.message,
            subscription: self.subscription,
        })
    }
}

/// Most live handles a [`RefTable`] keeps. Issuing more evicts the oldest, which then has
/// to be read again.
pub const REF_TABLE_CAPACITY: usize = 4_096;
/// How long a handle opens, in milliseconds.
pub const REF_TTL_MS: i64 = 24 * 60 * 60 * 1_000;

const HANDLE_PREFIX: &str = "dref2.";
const ENTROPY_BYTES: usize = 16;
const ISSUE_ATTEMPTS: usize = 8;

struct Issued {
    scope: ScopedRef,
    expires_at_ms: i64,
}

/// The table of the handles a host issued (ADR 0049 §5). A handle is random text that
/// carries nothing: what it stands for lives here only, so a handle that was not issued
/// by this table (guessed, forged, from before a restart) opens nothing. The table holds
/// scopes, never a message body, and is bounded in size and in time. Nothing is written
/// to storage: after a restart every handle is dead and the agent reads again.
pub struct RefTable {
    entries: HashMap<String, Issued>,
    order: VecDeque<String>,
    capacity: usize,
    ttl_ms: i64,
}

impl Default for RefTable {
    fn default() -> Self {
        Self::with_limits(REF_TABLE_CAPACITY, REF_TTL_MS)
    }
}

impl RefTable {
    pub fn with_limits(capacity: usize, ttl_ms: i64) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity: capacity.max(1),
            ttl_ms,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// A handle for `scope`, which opens for the table's time to live from `now_ms`. `entropy`
    /// supplies fresh random bytes for each attempt; a handle that is already in use is
    /// never replaced, and `None` comes back only if the source keeps repeating itself.
    /// Nothing is evicted for a handle that is not issued.
    pub fn issue(
        &mut self,
        scope: ScopedRef,
        now_ms: i64,
        mut entropy: impl FnMut() -> [u8; ENTROPY_BYTES],
    ) -> Option<String> {
        let handle = (0..ISSUE_ATTEMPTS)
            .map(|_| format!("{HANDLE_PREFIX}{}", hex(&entropy())))
            .find(|handle| !self.entries.contains_key(handle))?;
        self.make_room(now_ms);
        self.entries.insert(
            handle.clone(),
            Issued {
                scope,
                expires_at_ms: now_ms.saturating_add(self.ttl_ms),
            },
        );
        self.order.push_back(handle.clone());
        Some(handle)
    }

    /// The scope `handle` stands for, if it is a live handle of `kind` that still belongs
    /// to `binding`'s intake, connection and policy.
    pub fn open(
        &mut self,
        handle: &str,
        kind: RefKind,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        now_ms: i64,
    ) -> Result<ScopedRef, RefUnavailable> {
        if !well_formed(handle) {
            return Err(RefUnavailable);
        }
        let issued = self.entries.get(handle).ok_or(RefUnavailable)?;
        if now_ms >= issued.expires_at_ms {
            self.entries.remove(handle);
            return Err(RefUnavailable);
        }
        issued.scope.open(kind, binding, epochs)?;
        Ok(issued.scope.clone())
    }

    /// [`Self::open`] for a handle that was issued in a thread.
    pub fn open_in_thread(
        &mut self,
        handle: &str,
        kind: RefKind,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        now_ms: i64,
    ) -> Result<ScopedRef, RefUnavailable> {
        if !well_formed(handle) {
            return Err(RefUnavailable);
        }
        let issued = self.entries.get(handle).ok_or(RefUnavailable)?;
        if now_ms >= issued.expires_at_ms {
            self.entries.remove(handle);
            return Err(RefUnavailable);
        }
        issued.scope.open_in_thread(kind, binding, epochs)?;
        Ok(issued.scope.clone())
    }

    /// The parent channel `handle` was issued for, if it is a live handle. This only routes a
    /// call to the source that issued it; opening the handle is still [`Self::open`], which
    /// judges the kind, the intake, the connection and the policy.
    pub fn channel_of(&self, handle: &str, now_ms: i64) -> Option<DiscordId> {
        if !well_formed(handle) {
            return None;
        }
        let issued = self.entries.get(handle)?;
        (now_ms < issued.expires_at_ms).then(|| issued.scope.channel.clone())
    }

    /// Drops what has expired at the front of the issue order, then the oldest until one
    /// more handle fits.
    fn make_room(&mut self, now_ms: i64) {
        while let Some(front) = self.order.front() {
            let expired = self
                .entries
                .get(front)
                .is_none_or(|issued| now_ms >= issued.expires_at_ms);
            if !expired && self.entries.len() < self.capacity {
                break;
            }
            if let Some(handle) = self.order.pop_front() {
                self.entries.remove(&handle);
            }
        }
    }
}

fn well_formed(handle: &str) -> bool {
    handle.strip_prefix(HANDLE_PREFIX).is_some_and(|rest| {
        rest.len() == ENTROPY_BYTES * 2
            && rest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Why a reply text was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyRejected {
    Empty,
    TooLong,
    Unsupported,
}

/// A reply fully decided: where, to what and with which words. The preview, the digest
/// and the POST body all come from this one value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedReply {
    generation: ConnectionGeneration,
    policy: PolicyVersion,
    guild: DiscordId,
    /// The registered parent channel: the connection the reply belongs to and the scope of its
    /// budget, whether it is posted in the parent or in one of its threads.
    channel: DiscordId,
    target: DiscordId,
    /// The public thread of `channel` the reply is posted in, and the subscription of it that
    /// the target was issued under (ADR 0049 §4). `None` is a reply in the parent itself.
    thread: Option<(DiscordId, u64)>,
    text: String,
    /// What a reference issued for a reply only rested on, if it was one.
    warrant: Option<CandidateWarrant>,
}

impl ConfirmedReply {
    /// Longest text accepted, in Unicode scalars.
    pub const MAX_TEXT_SCALARS: usize = 1_000;
    /// Discord message flag `SUPPRESS_EMBEDS`.
    const SUPPRESS_EMBEDS: u64 = 1 << 2;

    /// `text` must already be what will be sent (credentials masked by the adapter).
    /// Too long a text is rejected, never cut.
    ///
    /// # Errors
    /// [`ReplyRejected`] for empty, over-long or control-character text, or a
    /// reference that no longer opens for the binding.
    pub fn new(
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        target: &ScopedRef,
        text: String,
    ) -> Result<Self, ReplyRejected> {
        let warrant = target.warrant().cloned();
        let target = target
            .open(RefKind::Message, binding, epochs)
            .map_err(|_| ReplyRejected::Unsupported)?
            .clone();
        Self::decided(binding, epochs, target, None, text, warrant)
    }

    /// [`Self::new`] for a message of a public thread: it is answered in that thread, under the
    /// subscription its reference was issued under. Whether that subscription is still the
    /// current one is for the caller to compare.
    ///
    /// # Errors
    /// As [`Self::new`].
    pub fn new_in_thread(
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        target: &ScopedRef,
        text: String,
    ) -> Result<Self, ReplyRejected> {
        let held = target
            .open_in_thread(RefKind::ThreadMessage, binding, epochs)
            .map_err(|_| ReplyRejected::Unsupported)?;
        let (message, thread) = (
            held.message.clone(),
            (held.thread.clone(), held.subscription),
        );
        let warrant = target.warrant().cloned();
        Self::decided(binding, epochs, message, Some(thread), text, warrant)
    }

    fn decided(
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        target: DiscordId,
        thread: Option<(DiscordId, u64)>,
        text: String,
        warrant: Option<CandidateWarrant>,
    ) -> Result<Self, ReplyRejected> {
        if text.trim().is_empty() {
            return Err(ReplyRejected::Empty);
        }
        if text.chars().count() > Self::MAX_TEXT_SCALARS {
            return Err(ReplyRejected::TooLong);
        }
        if text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        {
            return Err(ReplyRejected::Unsupported);
        }
        Ok(Self {
            generation: epochs.generation,
            policy: epochs.policy,
            guild: binding.guild_id.clone(),
            channel: binding.channel_id.clone(),
            target,
            thread,
            text,
            warrant,
        })
    }

    /// The candidate and run the target's reference was issued for, when it was one for a reply only.
    pub fn warrant(&self) -> Option<&CandidateWarrant> {
        self.warrant.as_ref()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn target(&self) -> &DiscordId {
        &self.target
    }

    /// The thread the reply is posted in and the subscription its target was issued under, or
    /// `None` for a reply in the registered parent.
    pub fn thread(&self) -> Option<(&DiscordId, u64)> {
        self.thread
            .as_ref()
            .map(|(thread, subscription)| (thread, *subscription))
    }

    /// The channel the reply is posted in: the thread, or else the registered parent.
    pub fn destination(&self) -> &DiscordId {
        self.thread
            .as_ref()
            .map_or(&self.channel, |(thread, _)| thread)
    }

    /// The registered parent channel the reply belongs to.
    pub fn parent(&self) -> &DiscordId {
        &self.channel
    }

    /// Whether the binding still is the one this was decided under.
    pub fn is_current(&self, binding: &DiscordBinding, epochs: &DiscordEpochs) -> bool {
        binding.enabled && self.generation == epochs.generation && self.policy == epochs.policy
    }

    /// The only JSON body ever sent: a same-channel reply that fails if its target is
    /// gone, mentions nobody and shows no link previews.
    pub fn payload(&self) -> Value {
        json!({
            "content": self.text,
            "message_reference": {
                "message_id": self.target.as_str(),
                "channel_id": self.destination().as_str(),
                "guild_id": self.guild.as_str(),
                "fail_if_not_exists": true,
            },
            "allowed_mentions": { "parse": [], "replied_user": false },
            "flags": Self::SUPPRESS_EMBEDS,
        })
    }

    /// Binds an approval to this exact connection, policy, destination, target, text and
    /// mention policy.
    pub fn digest_hex(&self) -> String {
        // A reply in the parent keeps the digest it has always had. One in a thread is another
        // frame that also binds the thread and the subscription, so an approval of one can never
        // stand for the other.
        let mut digest = Framed::new(if self.thread.is_some() {
            "evorch.discord.reply.thread.v1"
        } else {
            "evorch.discord.reply.v1"
        });
        digest.text(&self.generation.to_string());
        digest.text(&self.policy.to_string());
        digest.text(self.guild.as_str());
        digest.text(self.channel.as_str());
        if let Some((thread, subscription)) = &self.thread {
            digest.text(thread.as_str());
            digest.text(&subscription.to_string());
        }
        digest.text(self.target.as_str());
        digest.text(&self.text);
        digest.text("allowed_mentions:none;replied_user:false;suppress_embeds");
        digest
            .finish()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

/// What a proposal of work answers: a fixed state, never a reason (ADR 0049 §7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateStatus {
    /// Reserved for delivery to the lead. It is not an adoption and starts no work.
    Queued,
    /// The room for waiting candidates is spent. Nothing was stored and nothing was used.
    Paused,
    /// A reference that does not open, a message that is hidden, gone, quiet or not of this intake,
    /// no lead chosen, an unreadable ledger: all look alike, and nothing was used.
    Unavailable,
}

impl CandidateStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Paused => "paused",
            Self::Unavailable => "unavailable",
        }
    }
}

/// The start of every candidate ID. It is a different name space from the `msg-<number>` of an
/// agent message and the `file-touch-<number>` of a notice, so a candidate ID can never be taken for
/// either. The name space only tells which route a call takes; it is no authority.
pub const CANDIDATE_ID_PREFIX: &str = "dcand-";

/// The opaque name of one candidate (ADR 0049 §7.2): random text that says nothing of the message,
/// its author, the channel or the project. It names the candidate on its way to the lead and back.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CandidateId(String);

impl CandidateId {
    /// A fresh ID from random bytes the caller drew.
    pub fn from_entropy(entropy: [u8; ENTROPY_BYTES]) -> Self {
        Self(format!("{CANDIDATE_ID_PREFIX}{}", hex(&entropy)))
    }

    /// Whether `text` lies in the candidate name space, well formed or not. A call whose `reply_to`
    /// does is the candidate route's alone, whatever else it says.
    pub fn in_namespace(text: &str) -> bool {
        text.starts_with(CANDIDATE_ID_PREFIX)
    }

    /// The ID `text` spells, if it is exactly one of the form [`Self::from_entropy`] makes.
    pub fn parse(text: &str) -> Option<Self> {
        let rest = text.strip_prefix(CANDIDATE_ID_PREFIX)?;
        (rest.len() == ENTROPY_BYTES * 2
            && rest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
        .then(|| Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// What the lead records of a candidate it received: three words and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateOutcome {
    Accepted,
    Declined,
    Completed,
}

impl CandidateOutcome {
    /// Exactly `accepted`, `declined` or `completed`: no case folding, no surrounding space, no
    /// addition. Anything else is not an outcome, and is never kept, forwarded or shown.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "accepted" => Some(Self::Accepted),
            "declined" => Some(Self::Declined),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Declined => "declined",
            Self::Completed => "completed",
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::discord_epoch::DiscordEpochLedger;
    use crate::types::discord::{
        DiscordCredentialKind, DiscordCredentialRef, DiscordRule, DiscordVisibility,
    };

    fn id(text: &str) -> DiscordId {
        DiscordId::try_from(text).expect("snowflake")
    }

    fn epochs_in(ledger: &mut DiscordEpochLedger, binding: &DiscordBinding) -> DiscordEpochs {
        let mut config = crate::types::discord::DiscordConfig::default();
        config.bindings.insert("main".into(), binding.clone());
        ledger.observe(&config);
        ledger.epochs(binding).expect("observed")
    }

    fn epochs(binding: &DiscordBinding) -> DiscordEpochs {
        epochs_in(&mut DiscordEpochLedger::default(), binding)
    }

    fn binding() -> DiscordBinding {
        DiscordBinding {
            enabled: true,
            project_root: "/work/project".into(),
            guild_id: id("100"),
            channel_id: id("200"),
            bot_user_id: id("300"),
            intake_thread: "thread-1".into(),
            credential: DiscordCredentialRef {
                kind: DiscordCredentialKind::Keyring,
                service: "evorch".into(),
                account: "discord".into(),
            },
            content_disclosure_confirmed: true,
            auto_reply: true,
            discover_public_threads: false,
            thread_auto_reply: false,
            lead_thread: None,
            quarantine_role_id: None,
            users: BTreeMap::new(),
            roles: BTreeMap::new(),
        }
    }

    fn message(author: &str, kind: AuthorKind) -> DetectedMessage {
        DetectedMessage {
            id: id("900"),
            author: id(author),
            kind,
            mentions: MessageMentions {
                users: vec![id("300")],
                ..Default::default()
            },
        }
    }

    #[test]
    fn notices_exclude_non_humans_the_bot_itself_and_disabled_bindings() {
        let enabled = binding();
        let roles = RoleResolution::Resolved(&[]);
        let notice = NoticeCandidate::from_detected(
            &enabled,
            &epochs(&enabled),
            &message("5", AuthorKind::Human),
            roles,
        )
        .expect("human message");
        assert!(notice.direct_mention);
        assert_eq!(notice.generation, epochs(&enabled).generation);
        for kind in [AuthorKind::Bot, AuthorKind::Webhook, AuthorKind::System] {
            assert!(
                NoticeCandidate::from_detected(
                    &enabled,
                    &epochs(&enabled),
                    &message("5", kind),
                    roles
                )
                .is_none()
            );
        }
        assert!(
            NoticeCandidate::from_detected(
                &enabled,
                &epochs(&enabled),
                &message("300", AuthorKind::Human),
                roles
            )
            .is_none()
        );
        let mut disabled = binding();
        disabled.enabled = false;
        assert!(
            NoticeCandidate::from_detected(
                &disabled,
                &epochs(&disabled),
                &message("5", AuthorKind::Human),
                roles
            )
            .is_none()
        );
    }

    #[test]
    fn ignored_and_blocked_authors_leave_no_notice_but_only_ignore_stays_readable() {
        let mut owner = binding();
        owner.users.insert(
            id("6"),
            DiscordRule {
                visibility: DiscordVisibility::Ignore,
                ..Default::default()
            },
        );
        owner.users.insert(
            id("7"),
            DiscordRule {
                visibility: DiscordVisibility::Blocked,
                ..Default::default()
            },
        );
        let roles = RoleResolution::Resolved(&[]);
        for author in ["6", "7"] {
            assert!(
                NoticeCandidate::from_detected(
                    &owner,
                    &epochs(&owner),
                    &message(author, AuthorKind::Human),
                    roles
                )
                .is_none()
            );
        }
        assert_eq!(
            current_visibility(&owner, &id("6"), roles).visibility,
            Visibility::Quiet
        );
        assert_eq!(
            current_visibility(&owner, &id("7"), roles).visibility,
            Visibility::Hidden
        );
        let mut disabled = owner.clone();
        disabled.enabled = false;
        assert_eq!(
            current_visibility(&disabled, &id("5"), roles).visibility,
            Visibility::Hidden
        );
    }

    fn fixed_entropy(byte: u8) -> impl FnMut() -> [u8; 16] {
        move || [byte; 16]
    }

    /// Entropy that differs on every call, as the host's random source does.
    fn counting_entropy() -> impl FnMut() -> [u8; 16] {
        let mut next = 0u8;
        move || {
            next = next.wrapping_add(1);
            [next; 16]
        }
    }

    fn issue_message(table: &mut RefTable, binding: &DiscordBinding, at: i64) -> String {
        let issued = epochs(binding);
        let scope = ScopedRef::issue(RefKind::Message, binding, &issued, id("900"));
        table
            .issue(scope, at, fixed_entropy(0xab))
            .expect("a handle")
    }

    #[test]
    fn a_thread_handle_opens_only_as_a_thread_handle_and_carries_its_subscription() {
        let base = binding();
        let issued = epochs(&base);
        let mut table = RefTable::default();
        let scope = ScopedRef::issue_in_thread(
            RefKind::ThreadMessage,
            &base,
            &issued,
            id("7001"),
            id("7002"),
            3,
        );
        let handle = table
            .issue(scope, 0, fixed_entropy(0xcd))
            .expect("a handle");
        let opened = table
            .open_in_thread(&handle, RefKind::ThreadMessage, &base, &issued, 1)
            .expect("opens as a thread reference");
        let target = opened
            .open_in_thread(RefKind::ThreadMessage, &base, &issued)
            .unwrap();
        assert_eq!(
            (target.thread, target.message, target.subscription),
            (&id("7001"), &id("7002"), 3)
        );
        // A reference of a thread is no reference of a parent message, and the other way round.
        assert!(
            table
                .open(&handle, RefKind::ThreadMessage, &base, &issued, 1)
                .is_err()
        );
        assert!(
            table
                .open(&handle, RefKind::Message, &base, &issued, 1)
                .is_err()
        );
        assert!(
            table
                .open_in_thread(&handle, RefKind::Thread, &base, &issued, 1)
                .is_err(),
            "another kind"
        );
        let parent = issue_message(&mut table, &base, 0);
        assert!(
            table
                .open_in_thread(&parent, RefKind::Message, &base, &issued, 1)
                .is_err(),
            "a parent message has no thread"
        );
        // Another policy or intake, and the end of its time, close it as for any handle.
        let mut other = base.clone();
        other.intake_thread = "thread-2".into();
        assert!(
            table
                .open_in_thread(&handle, RefKind::ThreadMessage, &other, &epochs(&other), 1)
                .is_err()
        );
        assert!(
            table
                .open_in_thread(&handle, RefKind::ThreadMessage, &base, &issued, REF_TTL_MS)
                .is_err()
        );
    }

    #[test]
    fn a_handle_opens_only_for_its_kind_intake_connection_and_policy() {
        let base = binding();
        let issued = epochs(&base);
        let mut table = RefTable::default();
        let handle = issue_message(&mut table, &base, 0);
        let scope = table
            .open(&handle, RefKind::Message, &base, &issued, 1)
            .expect("the issued handle opens");
        assert_eq!(scope.open(RefKind::Message, &base, &issued), Ok(&id("900")));
        // The handle is random text: it names neither the channel nor the message.
        assert!(!handle.contains("200") && !handle.contains("900"));

        let cursor = ScopedRef::issue(RefKind::Cursor, &base, &issued, id("900"));
        let cursor_handle = table.issue(cursor, 0, fixed_entropy(9)).unwrap();
        assert_eq!(
            table.open(&cursor_handle, RefKind::Message, &base, &issued, 1),
            Err(RefUnavailable)
        );
        assert!(
            table
                .open(&handle, RefKind::Cursor, &base, &issued, 1)
                .is_err()
        );
        assert!(
            table
                .open(&cursor_handle, RefKind::Cursor, &base, &issued, 1)
                .is_ok()
        );

        let mut policy = binding();
        policy.auto_reply = false;
        let mut ledger = DiscordEpochLedger::default();
        epochs_in(&mut ledger, &base);
        let after_policy = epochs_in(&mut ledger, &policy);
        assert_eq!(
            table.open(&handle, RefKind::Message, &policy, &after_policy, 1),
            Err(RefUnavailable)
        );
        let mut moved = binding();
        moved.channel_id = id("201");
        assert_eq!(
            table.open(&handle, RefKind::Message, &moved, &issued, 1),
            Err(RefUnavailable)
        );
        let mut other_guild = binding();
        other_guild.guild_id = id("101");
        assert_eq!(
            table.open(&handle, RefKind::Message, &other_guild, &issued, 1),
            Err(RefUnavailable)
        );
        let mut disabled = binding();
        disabled.enabled = false;
        assert_eq!(
            table.open(&handle, RefKind::Message, &disabled, &issued, 1),
            Err(RefUnavailable)
        );
    }

    #[test]
    fn a_handle_of_one_project_or_intake_thread_opens_for_no_other() {
        let base = binding();
        let issued = epochs(&base);
        let mut table = RefTable::default();
        let handle = issue_message(&mut table, &base, 0);

        let mut other_project = binding();
        other_project.project_root = "/work/another".into();
        let mut other_thread = binding();
        other_thread.intake_thread = "thread-2".into();
        for (name, other) in [
            ("another project", other_project),
            ("another intake thread of the same project", other_thread),
        ] {
            assert_eq!(
                table.open(&handle, RefKind::Message, &other, &issued, 1),
                Err(RefUnavailable),
                "{name}"
            );
            // The same epochs of another binding do not help either: the scope is the
            // handle's, not the caller's.
            assert_eq!(
                table.open(&handle, RefKind::Message, &other, &epochs(&other), 1),
                Err(RefUnavailable),
                "{name}"
            );
        }
        assert!(
            table
                .open(&handle, RefKind::Message, &base, &issued, 1)
                .is_ok()
        );
        assert_eq!(base.intake_key().service, IntakeService::Discord);
    }

    #[test]
    fn forged_and_stale_handles_open_nothing() {
        let base = binding();
        let issued = epochs(&base);
        let mut table = RefTable::default();
        let handle = issue_message(&mut table, &base, 0);
        let live = handle.strip_prefix("dref2.").unwrap().to_owned();
        let forged = [
            String::new(),
            "dref2.".into(),
            "dref2.00000000000000000000000000000000".into(),
            format!("dref2.{}", live.to_uppercase()),
            format!("dref2.{}0", live),
            format!("dref2.{}", &live[1..]),
            format!("dref3.{live}"),
            live.clone(),
            format!("{handle}.extra"),
            // What the stateless references of the first version looked like.
            "dref1.m.1.1.200.900".into(),
            format!("dref1.m.{}.{}.200.900", issued.generation, issued.policy),
        ];
        for bad in &forged {
            assert_eq!(
                table.open(bad, RefKind::Message, &base, &issued, 1),
                Err(RefUnavailable),
                "{bad}"
            );
        }
        // A table that never issued it (a restarted core) opens nothing, whatever it says.
        let mut fresh = RefTable::default();
        assert_eq!(
            fresh.open(&handle, RefKind::Message, &base, &issued, 1),
            Err(RefUnavailable)
        );
    }

    #[test]
    fn a_handle_expires_at_its_deadline_and_the_table_stays_bounded() {
        let base = binding();
        let issued = epochs(&base);
        let mut table = RefTable::with_limits(3, 1_000);
        let handle = issue_message(&mut table, &base, 100);
        let open = |table: &mut RefTable, at| {
            table
                .open(&handle, RefKind::Message, &base, &issued, at)
                .is_ok()
        };
        assert!(open(&mut table, 100));
        assert!(open(&mut table, 1_099));
        assert!(!open(&mut table, 1_100), "the deadline itself is expired");
        assert!(!open(&mut table, 100), "an expired handle is gone for good");
        assert!(table.is_empty());

        // Over capacity the oldest goes first, and the table never grows past it.
        let mut table = RefTable::with_limits(3, 1_000_000);
        let scope = |message: &str| ScopedRef::issue(RefKind::Message, &base, &issued, id(message));
        let mut entropy = counting_entropy();
        let handles: Vec<String> = ["1", "2", "3", "4", "5"]
            .iter()
            .map(|message| table.issue(scope(message), 0, &mut entropy).unwrap())
            .collect();
        assert_eq!(table.len(), 3);
        for (index, handle) in handles.iter().enumerate() {
            let opened = table.open(handle, RefKind::Message, &base, &issued, 1);
            assert_eq!(opened.is_ok(), index >= 2, "handle {index}");
        }

        // Expired handles make room before live ones are evicted.
        let mut table = RefTable::with_limits(2, 100);
        let mut entropy = counting_entropy();
        let old = table.issue(scope("1"), 0, &mut entropy).unwrap();
        let young = table.issue(scope("2"), 60, &mut entropy).unwrap();
        let newest = table.issue(scope("3"), 150, &mut entropy).unwrap();
        for (handle, alive) in [(old, false), (young, true), (newest, true)] {
            assert_eq!(
                table
                    .open(&handle, RefKind::Message, &base, &issued, 150)
                    .is_ok(),
                alive
            );
        }
    }

    #[test]
    fn a_repeated_random_value_never_replaces_a_live_handle() {
        let base = binding();
        let issued = epochs(&base);
        let mut table = RefTable::default();
        let first = ScopedRef::issue(RefKind::Message, &base, &issued, id("1"));
        let second = ScopedRef::issue(RefKind::Message, &base, &issued, id("2"));
        let handle = table.issue(first, 0, fixed_entropy(7)).unwrap();
        assert!(table.issue(second.clone(), 0, fixed_entropy(7)).is_none());
        let opened = table
            .open(&handle, RefKind::Message, &base, &issued, 1)
            .unwrap();
        assert_eq!(opened.open(RefKind::Message, &base, &issued), Ok(&id("1")));
        // A source that moves on afterwards is served.
        assert!(table.issue(second, 0, counting_entropy()).is_some());
        assert_eq!(table.len(), 2);

        // A table at capacity does not evict anything for a handle it then cannot issue.
        let mut full = RefTable::with_limits(1, 1_000_000);
        let kept = full
            .issue(
                ScopedRef::issue(RefKind::Message, &base, &issued, id("1")),
                0,
                fixed_entropy(7),
            )
            .unwrap();
        let third = ScopedRef::issue(RefKind::Message, &base, &issued, id("3"));
        assert!(full.issue(third, 0, fixed_entropy(7)).is_none());
        assert!(
            full.open(&kept, RefKind::Message, &base, &issued, 1)
                .is_ok()
        );
    }

    #[test]
    fn a_reference_and_a_reply_stay_dead_after_the_settings_go_a_b_a() {
        let a = binding();
        let mut b = binding();
        b.auto_reply = false;
        let mut ledger = DiscordEpochLedger::default();
        let first = epochs_in(&mut ledger, &a);
        let message_ref = ScopedRef::issue(RefKind::Message, &a, &first, id("900"));
        let cursor = ScopedRef::issue(RefKind::Cursor, &a, &first, id("900"));
        let reply = ConfirmedReply::new(&a, &first, &message_ref, "Thanks.".into()).unwrap();

        epochs_in(&mut ledger, &b);
        let again = epochs_in(&mut ledger, &a);
        assert_eq!(again.generation, first.generation);
        assert_ne!(again.policy, first.policy);
        assert_eq!(
            message_ref.open(RefKind::Message, &a, &again),
            Err(RefUnavailable)
        );
        assert_eq!(
            cursor.open(RefKind::Cursor, &a, &again),
            Err(RefUnavailable)
        );
        assert!(!reply.is_current(&a, &again));
        assert_eq!(
            ConfirmedReply::new(&a, &again, &message_ref, "Thanks.".into()).unwrap_err(),
            ReplyRejected::Unsupported
        );

        let mut elsewhere = binding();
        elsewhere.intake_thread = "thread-2".into();
        epochs_in(&mut ledger, &elsewhere);
        let back = epochs_in(&mut ledger, &a);
        assert_ne!(back.generation, first.generation);
        assert_eq!(
            message_ref.open(RefKind::Message, &a, &back),
            Err(RefUnavailable)
        );
        assert!(!reply.is_current(&a, &back));
    }

    #[test]
    fn nothing_issued_before_a_channel_move_or_a_removal_opens_after_the_binding_returns() {
        let reopen = |ledger: &DiscordEpochLedger| -> DiscordEpochLedger {
            serde_json::from_str(&serde_json::to_string(ledger).unwrap()).unwrap()
        };
        let a = binding();
        let mut elsewhere = binding();
        elsewhere.channel_id = id("201");
        for removed_by in ["another channel", "no binding at all"] {
            let mut ledger = DiscordEpochLedger::default();
            let first = epochs_in(&mut ledger, &a);
            let message_ref = ScopedRef::issue(RefKind::Message, &a, &first, id("900"));
            let cursor = ScopedRef::issue(RefKind::Cursor, &a, &first, id("900"));
            let reply = ConfirmedReply::new(&a, &first, &message_ref, "Thanks.".into()).unwrap();

            if removed_by == "another channel" {
                epochs_in(&mut ledger, &elsewhere);
            } else {
                ledger.observe(&crate::types::discord::DiscordConfig::default());
            }
            let mut ledger = reopen(&ledger);
            let back = epochs_in(&mut ledger, &a);

            assert_ne!(back.generation, first.generation, "{removed_by}");
            assert_ne!(back.policy, first.policy, "{removed_by}");
            assert_eq!(
                message_ref.open(RefKind::Message, &a, &back),
                Err(RefUnavailable),
                "{removed_by}"
            );
            assert_eq!(
                cursor.open(RefKind::Cursor, &a, &back),
                Err(RefUnavailable),
                "{removed_by}"
            );
            assert!(!reply.is_current(&a, &back), "{removed_by}");
            // What is issued after the return is the only thing that opens.
            let fresh = ScopedRef::issue(RefKind::Message, &a, &back, id("900"));
            assert_eq!(
                fresh.open(RefKind::Message, &a, &back),
                Ok(&id("900")),
                "{removed_by}"
            );
        }
    }

    #[test]
    fn a_confirmed_reply_has_one_fixed_payload_and_a_digest_bound_to_all_of_it() {
        let base = binding();
        let issued = epochs(&base);
        let target = ScopedRef::issue(RefKind::Message, &base, &issued, id("900"));
        let reply =
            ConfirmedReply::new(&base, &issued, &target, "Thanks, looking.".into()).unwrap();
        let payload = reply.payload();
        assert_eq!(payload["content"], "Thanks, looking.");
        assert_eq!(
            payload["allowed_mentions"],
            json!({"parse": [], "replied_user": false})
        );
        assert_eq!(payload["message_reference"]["fail_if_not_exists"], true);
        assert_eq!(payload["message_reference"]["message_id"], "900");
        assert_eq!(payload["message_reference"]["channel_id"], "200");
        assert_eq!(payload["flags"], 4);
        assert_eq!(payload.as_object().unwrap().len(), 4);

        let same = ConfirmedReply::new(&base, &issued, &target, "Thanks, looking.".into()).unwrap();
        assert_eq!(same.digest_hex(), reply.digest_hex());
        let other_text = ConfirmedReply::new(&base, &issued, &target, "Thanks.".into()).unwrap();
        assert_ne!(other_text.digest_hex(), reply.digest_hex());
        let other_target = ScopedRef::issue(RefKind::Message, &base, &issued, id("901"));
        let moved =
            ConfirmedReply::new(&base, &issued, &other_target, "Thanks, looking.".into()).unwrap();
        assert_ne!(moved.digest_hex(), reply.digest_hex());

        let mut changed = binding();
        changed.users.insert(id("5"), DiscordRule::default());
        let mut ledger = DiscordEpochLedger::default();
        epochs_in(&mut ledger, &base);
        let after = epochs_in(&mut ledger, &changed);
        assert!(!reply.is_current(&changed, &after));
        assert!(reply.is_current(&base, &issued));
    }

    #[test]
    fn reply_text_is_never_cut_and_unsendable_text_is_refused() {
        let base = binding();
        let issued = epochs(&base);
        let target = ScopedRef::issue(RefKind::Message, &base, &issued, id("900"));
        let make = |text: String| ConfirmedReply::new(&base, &issued, &target, text);
        assert!(make("あ".repeat(1_000)).is_ok());
        assert_eq!(
            make("あ".repeat(1_001)).unwrap_err(),
            ReplyRejected::TooLong
        );
        assert_eq!(make("  \n".into()).unwrap_err(), ReplyRejected::Empty);
        assert_eq!(
            make("a\u{0}b".into()).unwrap_err(),
            ReplyRejected::Unsupported
        );
        let cursor = ScopedRef::issue(RefKind::Cursor, &base, &issued, id("900"));
        assert_eq!(
            ConfirmedReply::new(&base, &issued, &cursor, "x".into()).unwrap_err(),
            ReplyRejected::Unsupported
        );
    }

    // Given: candidate IDs, the agent message IDs `msg-<n>` and the notice IDs `file-touch-<n>`
    // When: each is looked at for the candidate name space and parsed
    // Then: only an ID made here is a candidate; neither of the others can be, and a near miss is in
    //       the name space (so it takes the candidate route and fails there) without parsing
    #[test]
    fn candidate_ids_never_meet_message_ids_and_parse_only_what_was_made() {
        let made = CandidateId::from_entropy([0xab; 16]);
        assert_eq!(CandidateId::parse(made.as_str()), Some(made.clone()));
        assert!(CandidateId::in_namespace(made.as_str()));
        for other in [
            "msg-1",
            "msg-4096",
            "file-touch-7",
            "file-touch-",
            "",
            "dcan",
        ] {
            assert!(!CandidateId::in_namespace(other), "{other}");
            assert!(CandidateId::parse(other).is_none(), "{other}");
        }
        for near in [
            "dcand-",
            "dcand-AB",
            &format!("{CANDIDATE_ID_PREFIX}{}", "A".repeat(32)),
            &format!("{CANDIDATE_ID_PREFIX}{}", "a".repeat(31)),
            &format!("{} ", made.as_str()),
        ] {
            assert!(CandidateId::in_namespace(near), "{near}");
            assert!(CandidateId::parse(near).is_none(), "{near}");
        }
        assert_ne!(
            CandidateId::from_entropy([1; 16]),
            CandidateId::from_entropy([2; 16])
        );
    }

    // Given: the words an agent may put in `message`
    // When: they are parsed
    // Then: exactly the three outcomes pass; case, space, additions and look-alikes do not
    #[test]
    fn only_the_three_outcome_words_parse() {
        for outcome in [
            CandidateOutcome::Accepted,
            CandidateOutcome::Declined,
            CandidateOutcome::Completed,
        ] {
            assert_eq!(CandidateOutcome::parse(outcome.as_str()), Some(outcome));
        }
        for bad in [
            "",
            "Accepted",
            "completed ",
            " completed",
            "completed\n",
            "completed: done",
            "complete",
            "完了",
            "ｃompleted",
            "completed\u{200b}",
        ] {
            assert!(CandidateOutcome::parse(bad).is_none(), "{bad:?}");
        }
    }
}
