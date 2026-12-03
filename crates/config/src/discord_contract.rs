//! The values that cross between the Discord detection, delivery and tool stages
//! (ADR 0047 §2, §3). None of them can carry a message body except the confirmed
//! reply, which is text evorch itself will send.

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

/// What a scoped value refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    /// A message the agent may reply to.
    Message,
    /// Where `discord_read` continues.
    Cursor,
}

/// The one failure of opening a reference. It deliberately says nothing about why:
/// malformed, from another connection, from an older policy and not visible all look alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefUnavailable;

/// A message reference or cursor handed to the agent. It is tied to the connection and
/// the policy that issued it and fails to open once either changes. It names a message
/// but proves nothing about it: visibility is judged again at each use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedRef {
    kind: RefKind,
    generation: ConnectionGeneration,
    policy: PolicyVersion,
    channel: DiscordId,
    message: DiscordId,
}

const REF_PREFIX: &str = "dref1";

impl ScopedRef {
    pub fn issue(
        kind: RefKind,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
        message: DiscordId,
    ) -> Self {
        Self {
            kind,
            generation: epochs.generation,
            policy: epochs.policy,
            channel: binding.channel_id.clone(),
            message,
        }
    }

    pub fn encode(&self) -> String {
        let kind = match self.kind {
            RefKind::Message => 'm',
            RefKind::Cursor => 'c',
        };
        format!(
            "{REF_PREFIX}.{kind}.{}.{}.{}.{}",
            self.generation, self.policy, self.channel, self.message
        )
    }

    pub fn decode(text: &str) -> Result<Self, RefUnavailable> {
        let parts: Vec<&str> = text.split('.').collect();
        let [prefix, kind, generation, policy, channel, message] = parts.as_slice() else {
            return Err(RefUnavailable);
        };
        let kind = match (*prefix, *kind) {
            (REF_PREFIX, "m") => RefKind::Message,
            (REF_PREFIX, "c") => RefKind::Cursor,
            _ => return Err(RefUnavailable),
        };
        let id = |text: &str| DiscordId::try_from(text).map_err(|_| RefUnavailable);
        let counter = |text: &str| {
            (!text.starts_with('0') && text.bytes().all(|b| b.is_ascii_digit()))
                .then(|| text.parse::<u64>().ok())
                .flatten()
                .ok_or(RefUnavailable)
        };
        Ok(Self {
            kind,
            generation: ConnectionGeneration::from_u64(counter(generation)?),
            policy: PolicyVersion::from_u64(counter(policy)?),
            channel: id(channel)?,
            message: id(message)?,
        })
    }

    /// The message this names, if it is of `kind` and still belongs to the binding's
    /// current connection and policy.
    pub fn open(
        &self,
        kind: RefKind,
        binding: &DiscordBinding,
        epochs: &DiscordEpochs,
    ) -> Result<&DiscordId, RefUnavailable> {
        if !binding.enabled
            || self.kind != kind
            || self.generation != epochs.generation
            || self.policy != epochs.policy
            || self.channel != binding.channel_id
        {
            return Err(RefUnavailable);
        }
        Ok(&self.message)
    }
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
    channel: DiscordId,
    target: DiscordId,
    text: String,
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
        let target = target
            .open(RefKind::Message, binding, epochs)
            .map_err(|_| ReplyRejected::Unsupported)?
            .clone();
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
            text,
        })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn target(&self) -> &DiscordId {
        &self.target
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
                "channel_id": self.channel.as_str(),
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
        let mut digest = Framed::new("evorch.discord.reply.v1");
        digest.text(&self.generation.to_string());
        digest.text(&self.policy.to_string());
        digest.text(self.guild.as_str());
        digest.text(self.channel.as_str());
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

    #[test]
    fn a_reference_opens_only_for_its_kind_connection_and_policy() {
        let base = binding();
        let issued = epochs(&base);
        let message_ref = ScopedRef::issue(RefKind::Message, &base, &issued, id("900"));
        let decoded = ScopedRef::decode(&message_ref.encode()).unwrap();
        assert_eq!(decoded, message_ref);
        assert_eq!(
            decoded.open(RefKind::Message, &base, &issued),
            Ok(&id("900"))
        );
        assert_eq!(
            decoded.open(RefKind::Cursor, &base, &issued),
            Err(RefUnavailable)
        );

        let mut policy = binding();
        policy.auto_reply = false;
        let mut ledger = DiscordEpochLedger::default();
        epochs_in(&mut ledger, &base);
        let after_policy = epochs_in(&mut ledger, &policy);
        assert_eq!(
            decoded.open(RefKind::Message, &policy, &after_policy),
            Err(RefUnavailable)
        );
        let mut moved = binding();
        moved.channel_id = id("201");
        assert_eq!(
            decoded.open(RefKind::Message, &moved, &issued),
            Err(RefUnavailable)
        );
        let mut disabled = binding();
        disabled.enabled = false;
        assert_eq!(
            decoded.open(RefKind::Message, &disabled, &issued),
            Err(RefUnavailable)
        );

        for bad in [
            "",
            "dref1",
            "dref2.m.1.1.c.d",
            "dref1.x.1.1.1.1",
            "dref1.m.01.1.1.1",
            "dref1.m.+1.1.1.1",
            "dref1.m.18446744073709551616.1.1.1",
            &format!("{}.extra", message_ref.encode()),
        ] {
            assert_eq!(ScopedRef::decode(bad), Err(RefUnavailable), "{bad}");
        }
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
}
