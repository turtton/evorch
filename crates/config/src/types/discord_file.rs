//! The Phase 2 text of the Discord settings (ADR 0049 §1) and how it becomes the sources the host
//! judges.
//!
//! One binding names one project, one evorch intake thread and one bot, and holds its guilds and,
//! in each guild, its parent channels. The host works on one *source* (one parent channel) at a
//! time, so loading turns each channel of the text into one [`DiscordBinding`] named
//! `<binding>:<guild>:<channel>`, and saving the typed settings turns the sources back into the
//! text. The text is the owner's alone: nothing here reads a repository, an environment variable
//! or a tool argument.
//!
//! A binding of the Phase 1 text (one `guild_id` and `channel_id` in the binding itself) is never
//! read as a Phase 2 binding: it is taken out before anything else is checked and reported as
//! closed, with the reason and what to do, so one such binding neither opens nor spoils the load.

use std::collections::BTreeMap;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::discord::{
    DiscordBinding, DiscordConfig, DiscordCredentialRef, DiscordId, DiscordRule, valid_binding_name,
};

/// Most guilds one binding names.
pub const MAX_GUILDS_PER_BINDING: usize = 8;
/// Most parent channels one binding names, over all its guilds.
pub const MAX_CHANNELS_PER_BINDING: usize = 16;

/// The keys that only a Phase 1 binding has: one guild and one channel in the binding itself.
const LEGACY_KEYS: [&str; 2] = ["guild_id", "channel_id"];

fn default_true() -> bool {
    true
}

/// One parent channel of a guild: what the owner allows there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiscordChannelFile {
    /// The owner confirms the channel is announced, the `MESSAGE_CONTENT` intent is enabled on
    /// purpose, and what `discord_read` discloses is acceptable (ADR 0047 §5).
    #[serde(default)]
    pub content_disclosure_confirmed: bool,
    /// Reply in this channel without asking each time. On unless the owner turns it off here.
    #[serde(default = "default_true")]
    pub auto_reply: bool,
    /// Discover the public threads of this channel (ADR 0049 §3). Off until the owner confirms
    /// that the participants of a thread are told.
    #[serde(default)]
    pub discover_public_threads: bool,
    /// Reply, without asking each time, in the followed public threads of this channel. On unless
    /// the owner turns it off here; it never makes a thread followed.
    #[serde(default = "default_true")]
    pub thread_auto_reply: bool,
}

impl Default for DiscordChannelFile {
    fn default() -> Self {
        Self {
            content_disclosure_confirmed: false,
            auto_reply: true,
            discover_public_threads: false,
            thread_auto_reply: true,
        }
    }
}

/// One guild of a binding.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DiscordGuildFile {
    /// The one role of this guild the intake agent may give to a person and take away. Whoever
    /// holds it is treated as `ignore` in this binding without a rule of the owner.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quarantine_role_id: Option<DiscordId>,
    /// Rules by guild role ID, applied to authors who hold the role.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<DiscordId, DiscordRule>,
    /// The registered parent channels of the guild.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub channels: BTreeMap<DiscordId, DiscordChannelFile>,
}

/// One binding: a project's connection to Discord.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiscordIntakeFile {
    /// Off until the owner turns it on. A disabled binding connects to nothing.
    #[serde(default)]
    pub enabled: bool,
    /// Absolute path of the registered project's repository root.
    pub project_root: PathBuf,
    /// The dedicated evorch thread that receives notices. Not a Discord thread.
    pub intake_thread: String,
    /// The evorch conversation that is offered the work the intake proposes. Without it nothing
    /// is proposed to anyone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_thread: Option<String>,
    /// The bot's own user ID, as the core resolved it from the stored token.
    pub bot_user_id: DiscordId,
    pub credential: DiscordCredentialRef,
    /// Rules by author user ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub users: BTreeMap<DiscordId, DiscordRule>,
    /// The guilds the bot is invited to, by guild ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub guilds: BTreeMap<DiscordId, DiscordGuildFile>,
}

/// The `[discord]` section as the text has it.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DiscordFile {
    pub bindings: BTreeMap<String, DiscordIntakeFile>,
}

/// The name of the source of `channel` in `guild` of the binding `binding`.
pub fn source_name(binding: &str, guild: &DiscordId, channel: &DiscordId) -> String {
    format!("{binding}:{guild}:{channel}")
}

/// The binding a source belongs to, from its name.
pub fn binding_of_source(source: &str) -> &str {
    source.split(':').next().unwrap_or(source)
}

fn invalid(path: &str, message: &str) -> crate::ConfigError {
    crate::ConfigError::InvalidField {
        path: path.to_owned(),
        message: message.to_owned(),
    }
}

impl TryFrom<DiscordFile> for DiscordConfig {
    type Error = crate::ConfigError;

    fn try_from(file: DiscordFile) -> Result<Self, Self::Error> {
        let mut roots = std::collections::BTreeSet::new();
        let mut bindings = BTreeMap::new();
        for (name, intake) in file.bindings {
            let path = format!("discord.bindings.{name}");
            if !valid_binding_name(&name) {
                return Err(invalid(
                    &path,
                    "binding name must be 1-64 ASCII letters, digits, '-' or '_'",
                ));
            }
            if !roots.insert(intake.project_root.components().collect::<PathBuf>()) {
                return Err(invalid(
                    &format!("{path}.project_root"),
                    "a project can have only one Discord binding",
                ));
            }
            if intake.lead_thread.as_deref().is_some_and(|lead| {
                lead == intake.intake_thread || !super::discord::valid_thread_id(lead)
            }) {
                return Err(invalid(
                    &format!("{path}.lead_thread"),
                    "must be another evorch thread than the intake thread, of ASCII letters, digits, '-' or '_'",
                ));
            }
            if intake.guilds.is_empty()
                || intake.guilds.len() > MAX_GUILDS_PER_BINDING
                || intake
                    .guilds
                    .values()
                    .any(|guild| guild.channels.is_empty())
                || intake
                    .guilds
                    .values()
                    .map(|guild| guild.channels.len())
                    .sum::<usize>()
                    > MAX_CHANNELS_PER_BINDING
            {
                return Err(invalid(
                    &format!("{path}.guilds"),
                    "a binding needs at least one guild, every guild needs a channel, and a binding has at most 8 guilds and 16 channels",
                ));
            }
            for (guild_id, guild) in &intake.guilds {
                for (channel_id, channel) in &guild.channels {
                    let source = DiscordBinding {
                        enabled: intake.enabled,
                        project_root: intake.project_root.clone(),
                        guild_id: guild_id.clone(),
                        channel_id: channel_id.clone(),
                        bot_user_id: intake.bot_user_id.clone(),
                        intake_thread: intake.intake_thread.clone(),
                        lead_thread: intake.lead_thread.clone(),
                        credential: intake.credential.clone(),
                        content_disclosure_confirmed: channel.content_disclosure_confirmed,
                        auto_reply: channel.auto_reply,
                        discover_public_threads: channel.discover_public_threads,
                        thread_auto_reply: channel.thread_auto_reply,
                        quarantine_role_id: guild.quarantine_role_id.clone(),
                        users: intake.users.clone(),
                        roles: guild.roles.clone(),
                    };
                    let name_of = source_name(&name, guild_id, channel_id);
                    source.validate(&format!("{path}.guilds.{guild_id}.channels.{channel_id}"))?;
                    bindings.insert(name_of, source);
                }
            }
        }
        let config = Self { bindings };
        config.validate()?;
        Ok(config)
    }
}

impl From<DiscordConfig> for DiscordFile {
    fn from(config: DiscordConfig) -> Self {
        let mut file = Self::default();
        for (name, source) in config.bindings {
            let intake = file
                .bindings
                .entry(binding_of_source(&name).to_owned())
                .or_insert_with(|| DiscordIntakeFile {
                    enabled: source.enabled,
                    project_root: source.project_root.clone(),
                    intake_thread: source.intake_thread.clone(),
                    lead_thread: source.lead_thread.clone(),
                    bot_user_id: source.bot_user_id.clone(),
                    credential: source.credential.clone(),
                    users: source.users.clone(),
                    guilds: BTreeMap::new(),
                });
            let guild = intake.guilds.entry(source.guild_id.clone()).or_default();
            guild.quarantine_role_id = source.quarantine_role_id.clone();
            guild.roles = source.roles.clone();
            guild.channels.insert(
                source.channel_id.clone(),
                DiscordChannelFile {
                    content_disclosure_confirmed: source.content_disclosure_confirmed,
                    auto_reply: source.auto_reply,
                    discover_public_threads: source.discover_public_threads,
                    thread_auto_reply: source.thread_auto_reply,
                },
            );
        }
        file
    }
}

/// Why a binding of the text is closed instead of being read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosedReason {
    /// It is in the Phase 1 form (one guild and channel in the binding itself).
    PhaseOneFormat,
}

impl ClosedReason {
    /// A fixed sentence for the person: what happened and what to do. It names no value.
    pub const fn message(self) -> &'static str {
        match self {
            Self::PhaseOneFormat => {
                "this binding is in the Phase 1 format and stays closed: nothing is connected and \
                 nothing is sent. Set the project's Discord connection up again in Project \
                 settings (or write guilds and channels under the binding) and turn it on"
            }
        }
    }
}

/// A binding of the text that was not read: it stays closed until the owner sets it up again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedDiscordBinding {
    pub name: String,
    /// The project root the text names, as written. Never used to open anything.
    pub project_root: Option<PathBuf>,
    /// The intake thread the text names, as written: it stays reserved for this binding.
    pub intake_thread: Option<String>,
    pub reason: ClosedReason,
}

/// Whether a binding table is a Phase 1 binding.
fn is_phase_one(table: &toml::value::Table) -> bool {
    LEGACY_KEYS.iter().any(|key| table.contains_key(*key))
}

/// Take the Phase 1 bindings out of the `discord` section of `trusted`, so that they are neither
/// validated nor read as Phase 2 ones. A key that reads like a pasted secret is still refused:
/// closing a binding never lets one through.
///
/// # Errors
/// A closed binding that carries a secret-like key.
pub(crate) fn take_phase_one(
    trusted: &mut toml::Value,
) -> Result<Vec<ClosedDiscordBinding>, crate::ConfigError> {
    let Some(bindings) = trusted
        .get_mut("discord")
        .and_then(|discord| discord.get_mut("bindings"))
        .and_then(toml::Value::as_table_mut)
    else {
        return Ok(Vec::new());
    };
    let names: Vec<String> = bindings
        .iter()
        .filter(|(_, value)| value.as_table().is_some_and(is_phase_one))
        .map(|(name, _)| name.clone())
        .collect();
    let mut closed = Vec::new();
    for name in names {
        let Some(toml::Value::Table(table)) = bindings.get(&name) else {
            continue;
        };
        crate::strict::reject_discord_secrets(table, &format!("discord.bindings.{name}"))?;
        let project_root = table
            .get("project_root")
            .and_then(toml::Value::as_str)
            .map(PathBuf::from);
        let intake_thread = table
            .get("intake_thread")
            .and_then(toml::Value::as_str)
            .map(String::from);
        bindings.remove(&name);
        closed.push(ClosedDiscordBinding {
            name,
            project_root,
            intake_thread,
            reason: ClosedReason::PhaseOneFormat,
        });
    }
    Ok(closed)
}
