//! Trusted user settings for the project Discord intake (ADR 0047 §1, §4, §5).
//!
//! Everything here is user configuration only: the loader reads it from the user's
//! main file and included files and ignores the project, environment and CLI layers.
//! A binding is *data*; whether it is currently usable is a host decision that also
//! needs the registered project, the stored intake thread and the keyring.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ConfigError;

/// The only keyring service evorch's credential store reads.
pub const DISCORD_KEYRING_SERVICE: &str = "evorch";
const MAX_NAME: usize = 64;
const MAX_ACCOUNT: usize = 128;
const MAX_NOTE_SCALARS: usize = 200;
const MAX_RULES: usize = 256;

/// A Discord snowflake (guild, channel, user, role or message ID) in its canonical
/// decimal form. Always a string: a TOML integer cannot hold every snowflake.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String")]
pub struct DiscordId(String);

impl DiscordId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for DiscordId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl TryFrom<String> for DiscordId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        const INVALID: &str = "must be a Discord snowflake: a non-zero decimal number without \
                               a sign or leading zeros, quoted as a string";
        if value.is_empty()
            || value.len() > 20
            || !value.bytes().all(|byte| byte.is_ascii_digit())
            || value.starts_with('0')
            || value.parse::<u64>().is_err()
        {
            return Err(INVALID);
        }
        Ok(Self(value))
    }
}

impl TryFrom<&str> for DiscordId {
    type Error = &'static str;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::try_from(value.to_owned())
    }
}

/// How the author of a message is treated. Ordered from the weakest to the strongest
/// restriction, so the effective value of several rules is their maximum (ADR 0047 §4).
#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DiscordVisibility {
    /// Notified and readable.
    #[default]
    Normal,
    /// Never notified or counted, still readable through `discord_read`.
    Ignore,
    /// Never notified, read, referenced or replied to; its existence is not disclosed.
    Blocked,
}

/// The priority the owner gives an author. It is not evorch's user and grants no
/// authority to send anything.
#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum DiscordStanding {
    #[default]
    General,
    /// Someone the owner wants looked at first.
    Owner,
}

/// A rule for one user or one role. An unset `standing` or `note` states no opinion.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DiscordRule {
    pub visibility: DiscordVisibility,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub standing: Option<DiscordStanding>,
    /// A short description of who this is, shown to the intake agent as configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DiscordCredentialKind {
    Keyring,
}

/// A reference to the bot token in the OS keyring. There is no environment or file
/// form, and no field that could hold the token itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiscordCredentialRef {
    #[serde(rename = "type")]
    pub kind: DiscordCredentialKind,
    pub service: String,
    pub account: String,
}

/// One source of a project's Discord intake: its connection to one parent text channel of one
/// guild (ADR 0047 §1, ADR 0049 §1). The owner's text names a binding with its guilds and
/// channels; each channel becomes one of these (see [`super::discord_file`]), and a field the text
/// holds for the binding or the guild is repeated in each of its sources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordBinding {
    /// Off until the owner turns it on. A disabled binding connects to nothing.
    pub enabled: bool,
    /// Absolute path of the registered project's repository root. The host matches it
    /// against the registered project's canonical root; a name or `ProjectId` is not
    /// accepted here.
    pub project_root: PathBuf,
    pub guild_id: DiscordId,
    pub channel_id: DiscordId,
    /// The bot's own user ID: the author to exclude and the user a direct mention names.
    pub bot_user_id: DiscordId,
    /// The dedicated evorch thread that receives notices. Not a Discord thread.
    pub intake_thread: String,
    /// The evorch conversation the owner chose to be offered the work the intake proposes.
    pub lead_thread: Option<String>,
    pub credential: DiscordCredentialRef,
    /// The owner confirms the channel is announced, the `MESSAGE_CONTENT` intent is
    /// enabled on purpose, and what `discord_read` discloses is acceptable (ADR 0047 §5).
    pub content_disclosure_confirmed: bool,
    /// Reply in this channel without asking each time. Reading never implies it.
    pub auto_reply: bool,
    /// Discover the public threads of this channel (ADR 0049 §3).
    pub discover_public_threads: bool,
    /// Reply, without asking each time, in the followed public threads of this channel (ADR 0049
    /// §4). It is the owner's wish for those threads alone: `auto_reply` governs the parent and
    /// neither implies the other, and it never makes a thread followed.
    pub thread_auto_reply: bool,
    /// The one role of this binding's guild the owner chose for the agent to give to a person and
    /// take away again (ADR 0049 §4). Nothing else about roles is ever the agent's to change. In
    /// this binding, and only in it, the host treats the role as an `ignore` rule without the owner
    /// writing one: whoever holds it is neither notified nor counted and stays readable; a `blocked`
    /// rule of the owner for the same role still wins.
    pub quarantine_role_id: Option<DiscordId>,
    /// Rules by author user ID.
    pub users: BTreeMap<DiscordId, DiscordRule>,
    /// Rules by guild role ID, applied to authors who hold the role.
    pub roles: BTreeMap<DiscordId, DiscordRule>,
}

/// The sources of the project Discord intakes, by name (`<binding>:<guild>:<channel>`). The owner's
/// text and its schema are [`DiscordFile`](super::discord_file::DiscordFile): maps merge by key, so
/// an included file can add a binding without restating the others.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    try_from = "super::discord_file::DiscordFile",
    into = "super::discord_file::DiscordFile"
)]
#[schemars(with = "super::discord_file::DiscordFile")]
pub struct DiscordConfig {
    pub bindings: BTreeMap<String, DiscordBinding>,
}

fn invalid(path: String, message: &str) -> ConfigError {
    ConfigError::InvalidField {
        path,
        message: message.to_owned(),
    }
}

fn valid_name(name: &str, max: usize) -> bool {
    !name.is_empty()
        && name.len() <= max
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(super) fn valid_binding_name(name: &str) -> bool {
    valid_name(name, MAX_NAME)
}

pub(super) fn valid_thread_id(thread: &str) -> bool {
    valid_name(thread, 128)
}

impl DiscordBinding {
    /// Whether an author's holding `role` changes how this binding treats them: the owner has a
    /// rule for the role, or chose it as the role the agent gives and takes away.
    pub fn rules_for_role(&self, role: &DiscordId) -> bool {
        self.roles.contains_key(role) || self.quarantine_role_id.as_ref() == Some(role)
    }

    /// Whether an author's holding `role` keeps this binding from noticing them: the owner chose it
    /// as the role the agent gives and takes away, or has an `ignore` or `blocked` rule for it. A rule
    /// that leaves visibility `normal` (a standing or a note only) does not quiet anyone, so a role
    /// change for the author is no reason to hold back, retire or skip what this binding has of them.
    pub fn quiets_role(&self, role: &DiscordId) -> bool {
        self.quarantine_role_id.as_ref() == Some(role)
            || self
                .roles
                .get(role)
                .is_some_and(|rule| rule.visibility != DiscordVisibility::Normal)
    }

    /// Every role whose holders this binding keeps quiet now: [`Self::quiets_role`] for each.
    pub fn quiet_roles(&self) -> Vec<DiscordId> {
        self.quarantine_role_id
            .iter()
            .chain(
                self.roles
                    .iter()
                    .filter(|(_, rule)| rule.visibility != DiscordVisibility::Normal)
                    .map(|(role, _)| role),
            )
            .cloned()
            .collect()
    }
}

impl DiscordConfig {
    /// Whether any binding is switched on.
    pub fn any_enabled(&self) -> bool {
        self.bindings.values().any(|binding| binding.enabled)
    }

    /// Check what the text of the configuration can promise.
    ///
    /// Besides each source, one channel belongs to at most one source, and one project root and one
    /// intake thread to at most one intake (the sources that agree on project, thread, bot and
    /// credential), so no destination is shared between projects, including under a second keyring
    /// reference to the same bot.
    ///
    /// # Errors
    /// The first violated rule, with its config path.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut roots: BTreeMap<PathBuf, IntakeFingerprint> = BTreeMap::new();
        let mut channels = BTreeSet::new();
        let mut threads: BTreeMap<&str, PathBuf> = BTreeMap::new();
        for (name, binding) in &self.bindings {
            let path = format!("discord.bindings.{name}");
            if !valid_binding_name(super::discord_file::binding_of_source(name)) {
                return Err(invalid(
                    path,
                    "binding name must be 1-64 ASCII letters, digits, '-' or '_'",
                ));
            }
            binding.validate(&path)?;
            let root = lexical_root(&binding.project_root);
            let intake = binding.intake_fingerprint();
            match roots.get(&root) {
                Some(known) if *known != intake => {
                    return Err(invalid(
                        format!("{path}.project_root"),
                        "a project can have only one Discord binding",
                    ));
                }
                _ => {
                    roots.insert(root.clone(), intake);
                }
            }
            if !channels.insert(binding.channel_id.as_str()) {
                return Err(invalid(
                    format!("{path}.channel_id"),
                    "a channel can belong to only one binding, whichever bot or credential reference it uses",
                ));
            }
            if threads
                .insert(binding.intake_thread.as_str(), root.clone())
                .is_some_and(|other| other != root)
            {
                return Err(invalid(
                    format!("{path}.intake_thread"),
                    "an intake thread can belong to only one binding",
                ));
            }
        }
        Ok(())
    }
}

/// The root without a trailing separator, so two spellings of one path collide.
fn lexical_root(root: &std::path::Path) -> PathBuf {
    root.components().collect()
}

impl DiscordBinding {
    pub(super) fn validate(&self, path: &str) -> Result<(), ConfigError> {
        let root = &self.project_root;
        if !root.is_absolute()
            || root.components().count() < 2
            || root
                .components()
                .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
            || root
                .to_str()
                .is_none_or(|text| text.chars().any(char::is_control))
        {
            return Err(invalid(
                format!("{path}.project_root"),
                "must be an absolute path to a project root, without '.' or '..'",
            ));
        }
        if !valid_name(&self.intake_thread, 128) {
            return Err(invalid(
                format!("{path}.intake_thread"),
                "must be a thread ID of ASCII letters, digits, '-' or '_'",
            ));
        }
        if self.credential.service != DISCORD_KEYRING_SERVICE {
            return Err(invalid(
                format!("{path}.credential.service"),
                "the OS keyring service must be \"evorch\"",
            ));
        }
        if !valid_name(&self.credential.account, MAX_ACCOUNT)
            || self.credential.account.starts_with("__")
        {
            return Err(invalid(
                format!("{path}.credential.account"),
                "must be a keyring account of ASCII letters, digits, '-' or '_', not starting with '__'",
            ));
        }
        if crate::is_cloud_account(&self.credential.account) {
            return Err(invalid(
                format!("{path}.credential.account"),
                "must not be a cloud provider token account (\"evorch-cloud-\" prefix)",
            ));
        }
        if self.enabled && !self.content_disclosure_confirmed {
            return Err(invalid(
                format!("{path}.content_disclosure_confirmed"),
                "an enabled binding requires the owner's explicit disclosure confirmation",
            ));
        }
        for (kind, rules) in [("users", &self.users), ("roles", &self.roles)] {
            if rules.len() > MAX_RULES {
                return Err(invalid(
                    format!("{path}.{kind}"),
                    "too many rules in one binding",
                ));
            }
            for (id, rule) in rules {
                if let Some(note) = &rule.note
                    && (note.trim().is_empty()
                        || note.chars().count() > MAX_NOTE_SCALARS
                        || note.chars().any(char::is_control))
                {
                    return Err(invalid(
                        format!("{path}.{kind}.{id}.note"),
                        "must be a one-line description of at most 200 characters",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Content of what identifies the connection. It only detects a change: the value that
    /// stands for a connection is the issued generation of [`crate::discord_epoch`], which
    /// never comes back once the content has changed (ADR 0047 §1).
    pub fn connection_fingerprint(&self) -> ConnectionFingerprint {
        let mut digest = Framed::new("evorch.discord.connection.v1");
        digest.text(&self.project_root.to_string_lossy());
        digest.text(self.guild_id.as_str());
        digest.text(self.channel_id.as_str());
        digest.text(self.bot_user_id.as_str());
        digest.text(&self.intake_thread);
        digest.text(&self.credential.service);
        digest.text(&self.credential.account);
        ConnectionFingerprint(digest.finish())
    }

    /// Which intake this binding feeds, whatever source it is: the project and the evorch
    /// thread. Sources of one intake share it, so adding or removing a source never moves
    /// the intake's generation (ADR 0049 §1).
    pub fn intake_slot(&self) -> String {
        let mut digest = Framed::new("evorch.discord.intake-slot.v1");
        digest.text(&self.project_root.to_string_lossy());
        digest.text(&self.intake_thread);
        to_hex(&digest.finish())
    }

    /// Content of what identifies the intake itself: its slot, the bot and the credential.
    /// A change (another bot, another credential) is a new intake generation; a source
    /// coming or going is not.
    pub fn intake_fingerprint(&self) -> IntakeFingerprint {
        let mut digest = Framed::new("evorch.discord.intake.v1");
        digest.text(&self.project_root.to_string_lossy());
        digest.text(&self.intake_thread);
        digest.text(self.bot_user_id.as_str());
        digest.text(&self.credential.service);
        digest.text(&self.credential.account);
        IntakeFingerprint(digest.finish())
    }

    /// Content of what the owner allows on this connection. Like the connection
    /// fingerprint it only detects a change; the issued policy version is the value in use.
    pub fn policy_fingerprint(&self) -> PolicyFingerprint {
        let mut digest = Framed::new("evorch.discord.policy.v1");
        digest.flag(self.enabled);
        digest.flag(self.content_disclosure_confirmed);
        digest.flag(self.auto_reply);
        // Only when it is on, so that every binding of this build (where it never is) keeps the
        // fingerprint it had before the field existed and no policy version is issued for it.
        if self.discover_public_threads {
            digest.text("discover_public_threads");
        }
        if self.thread_auto_reply {
            digest.text("thread_auto_reply");
        }
        // Likewise only when chosen: choosing, replacing or dropping the role moves the policy
        // version of this connection (and of no other), so what was judged under the old choice is
        // not delivered under the new one.
        if let Some(role) = &self.quarantine_role_id {
            digest.text("quarantine_role_id");
            digest.text(role.as_str());
        }
        for (tag, rules) in [("users", &self.users), ("roles", &self.roles)] {
            digest.text(tag);
            digest.count(rules.len());
            for (id, rule) in rules {
                digest.text(id.as_str());
                digest.text(match rule.visibility {
                    DiscordVisibility::Normal => "normal",
                    DiscordVisibility::Ignore => "ignore",
                    DiscordVisibility::Blocked => "blocked",
                });
                digest.text(match rule.standing {
                    None => "unset",
                    Some(DiscordStanding::General) => "general",
                    Some(DiscordStanding::Owner) => "owner",
                });
                digest.text(rule.note.as_deref().unwrap_or(""));
            }
        }
        PolicyFingerprint(digest.finish())
    }
}

/// Length-prefixed SHA-256 input, so no two field sequences share a byte string.
pub(crate) struct Framed(Sha256);

impl Framed {
    pub(crate) fn new(domain: &str) -> Self {
        let mut framed = Self(Sha256::new());
        framed.text(domain);
        framed
    }

    pub(crate) fn text(&mut self, value: &str) {
        self.0.update((value.len() as u64).to_be_bytes());
        self.0.update(value.as_bytes());
    }

    pub(crate) fn flag(&mut self, value: bool) {
        self.0.update([u8::from(value)]);
    }

    pub(crate) fn count(&mut self, value: usize) {
        self.0.update((value as u64).to_be_bytes());
    }

    pub(crate) fn finish(self) -> [u8; 32] {
        self.0.finalize().into()
    }
}

fn to_hex(bytes: &[u8; 32]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

fn from_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut bytes = [0_u8; 32];
    for (slot, pair) in bytes.iter_mut().zip(text.as_bytes().chunks(2)) {
        *slot = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(bytes)
}

macro_rules! digest_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        pub struct $name([u8; 32]);

        impl $name {
            pub fn to_hex(&self) -> String {
                to_hex(&self.0)
            }

            pub fn from_hex(text: &str) -> Option<Self> {
                from_hex(text).map(Self)
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(formatter, concat!(stringify!($name), "({})"), &self.to_hex()[..12])
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(&self.to_hex())
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.to_hex())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                Self::from_hex(&text).ok_or_else(|| {
                    serde::de::Error::custom("expected 64 lowercase hexadecimal characters")
                })
            }
        }
    };
}

digest_id!(
    /// Content digest of one connection: project, guild, channel, bot and intake thread.
    ConnectionFingerprint
);
digest_id!(
    /// Content digest of the owner's visibility and reply policy for one connection.
    PolicyFingerprint
);
digest_id!(
    /// Content digest of one intake: project, intake thread, bot and credential.
    IntakeFingerprint
);

#[cfg(test)]
mod tests {
    use super::*;

    fn id(text: &str) -> DiscordId {
        DiscordId::try_from(text).expect("snowflake")
    }

    fn binding() -> DiscordBinding {
        DiscordBinding {
            enabled: true,
            project_root: "/work/project".into(),
            guild_id: id("100"),
            channel_id: id("200"),
            bot_user_id: id("300"),
            intake_thread: "thread-abc12345".into(),
            credential: DiscordCredentialRef {
                kind: DiscordCredentialKind::Keyring,
                service: "evorch".into(),
                account: "discord-project".into(),
            },
            content_disclosure_confirmed: true,
            auto_reply: false,
            discover_public_threads: false,
            thread_auto_reply: false,
            lead_thread: None,
            quarantine_role_id: None,
            users: BTreeMap::new(),
            roles: BTreeMap::new(),
        }
    }

    fn config(entries: impl IntoIterator<Item = (&'static str, DiscordBinding)>) -> DiscordConfig {
        DiscordConfig {
            bindings: entries
                .into_iter()
                .map(|(name, binding)| (name.to_owned(), binding))
                .collect(),
        }
    }

    #[test]
    fn snowflakes_are_canonical_decimal_strings() {
        for good in ["1", "123456789012345678", "18446744073709551615"] {
            assert!(DiscordId::try_from(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "0",
            "01",
            "-1",
            "+1",
            " 1",
            "1 ",
            "1.0",
            "0x10",
            "18446744073709551616",
            "１２",
        ] {
            assert!(DiscordId::try_from(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_complete_binding_validates_and_a_disabled_default_needs_nothing() {
        assert!(config([("main", binding())]).validate().is_ok());
        assert!(DiscordConfig::default().validate().is_ok());
        assert!(!DiscordConfig::default().any_enabled());
    }

    #[test]
    fn enabling_requires_the_disclosure_confirmation() {
        let mut unconfirmed = binding();
        unconfirmed.content_disclosure_confirmed = false;
        let error = config([("main", unconfirmed.clone())])
            .validate()
            .unwrap_err();
        assert!(error.to_string().contains("content_disclosure_confirmed"));
        unconfirmed.enabled = false;
        assert!(config([("main", unconfirmed)]).validate().is_ok());
    }

    #[test]
    fn one_channel_root_and_thread_belong_to_one_binding() {
        let mut other = binding();
        other.project_root = "/work/other".into();
        other.channel_id = id("201");
        other.intake_thread = "thread-other".into();
        assert!(
            config([("a", binding()), ("b", other.clone())])
                .validate()
                .is_ok()
        );

        let mut same_channel = other.clone();
        same_channel.channel_id = binding().channel_id;
        // A second keyring reference to the same bot changes nothing.
        same_channel.credential.account = "discord-alias".into();
        for (name, duplicate) in [
            ("channel_id", same_channel),
            ("project_root", {
                let mut copy = other.clone();
                copy.project_root = "/work/project/".into();
                copy
            }),
            ("intake_thread", {
                let mut copy = other;
                copy.intake_thread = binding().intake_thread;
                copy
            }),
        ] {
            let error = config([("a", binding()), ("b", duplicate)])
                .validate()
                .unwrap_err()
                .to_string();
            assert!(error.contains(name), "{name}: {error}");
        }
    }

    #[test]
    fn unsafe_roots_threads_credentials_and_notes_are_rejected() {
        type Edit = fn(&mut DiscordBinding);
        let cases: [(&str, Edit); 9] = [
            ("project_root", |b| b.project_root = "relative/path".into()),
            ("project_root", |b| b.project_root = "/".into()),
            ("project_root", |b| b.project_root = "/work/../etc".into()),
            ("intake_thread", |b| b.intake_thread = "../x".into()),
            ("intake_thread", |b| b.intake_thread = String::new()),
            ("credential.service", |b| {
                b.credential.service = "other".into()
            }),
            ("credential.account", |b| {
                b.credential.account = "__evorch_probe__".into()
            }),
            ("credential.account", |b| {
                b.credential.account = "a b".into()
            }),
            ("note", |b| {
                b.users.insert(
                    id("9"),
                    DiscordRule {
                        note: Some("two\nlines".into()),
                        ..Default::default()
                    },
                );
            }),
        ];
        for (field, edit) in cases {
            let mut candidate = binding();
            edit(&mut candidate);
            let error = config([("main", candidate)])
                .validate()
                .unwrap_err()
                .to_string();
            assert!(error.contains(field), "{field}: {error}");
        }
        let error = config([("bad name", binding())])
            .validate()
            .unwrap_err()
            .to_string();
        assert!(error.contains("binding name"), "{error}");
    }

    #[test]
    fn the_connection_fingerprint_follows_the_destination_and_the_policy_fingerprint_the_owner_rules()
     {
        let base = binding();
        let mut policy_edit = binding();
        policy_edit.auto_reply = true;
        assert_eq!(
            base.connection_fingerprint(),
            policy_edit.connection_fingerprint()
        );
        assert_ne!(base.policy_fingerprint(), policy_edit.policy_fingerprint());

        let mut rule_edit = binding();
        rule_edit.users.insert(id("5"), DiscordRule::default());
        assert_eq!(
            base.connection_fingerprint(),
            rule_edit.connection_fingerprint()
        );
        assert_ne!(base.policy_fingerprint(), rule_edit.policy_fingerprint());

        for edit in [
            (|b: &mut DiscordBinding| b.channel_id = id("201")) as fn(&mut DiscordBinding),
            |b| b.guild_id = id("101"),
            |b| b.bot_user_id = id("301"),
            |b| b.intake_thread = "thread-other".into(),
            |b| b.project_root = "/work/other".into(),
            |b| b.credential.account = "discord-other".into(),
        ] {
            let mut moved = binding();
            edit(&mut moved);
            assert_ne!(
                base.connection_fingerprint(),
                moved.connection_fingerprint()
            );
            assert_eq!(base.policy_fingerprint(), moved.policy_fingerprint());
        }
    }

    #[test]
    fn digests_round_trip_through_hex_and_reject_other_text() {
        let fingerprint = binding().connection_fingerprint();
        assert_eq!(
            ConnectionFingerprint::from_hex(&fingerprint.to_hex()),
            Some(fingerprint)
        );
        for bad in ["", "zz", &"A".repeat(64), &"a".repeat(63)] {
            assert_eq!(ConnectionFingerprint::from_hex(bad), None);
        }
    }
}
