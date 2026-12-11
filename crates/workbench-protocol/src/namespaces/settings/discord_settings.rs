//! The Discord settings of a project the owner edits in Project settings (ADR 0047 §1, §5,
//! issue #1413): the form values of its binding and the two commands that write them.
//!
//! * A project has one binding. The core decides everything the client must not: the project's
//!   root (from the registered project), the binding's name, the keyring account and the bot's
//!   user ID (resolved from the token the owner stored). None of them is an input here, and the
//!   bot's user ID is shown read-only.
//! * **No secret is part of this module.** The bot token is stored and removed through the
//!   `auth` namespace; this one holds only what the configuration file holds (IDs, two flags,
//!   the number of rules) and says where the binding is defined.
//! * Both commands quote the [`SettingsRevision`] of the configuration the form was read at,
//!   answer as a settings operation, and are accepted only over a verified local connection.
//!   `enabled` and the fields are separate commands: turning a binding on or off never saves a
//!   half-typed form, and saving the fields never turns a binding on.
//! * A binding that an included file defines, even in part, is read-only here: both commands
//!   are refused, and the view names the files to edit.
use super::SettingsRevision;
use crate::{
    ids::{OperationId, ProjectId},
    limits::MAX_NAME_BYTES,
    validation::{ValidationError, check_count, check_line},
};
use serde::{Deserialize, Serialize};

/// Most included files a view names.
pub const MAX_DEFINING_FILES: usize = 4;
/// The most other bindings and providers a keyring account is quoted with.
pub const MAX_SHARED: usize = 64;
/// The most conversations a view names as able to take a hand-off.
pub const MAX_HAND_OFF_CANDIDATES: usize = 512;
/// Longest intake thread ID, as the configuration accepts it.
pub const MAX_INTAKE_THREAD_BYTES: usize = 128;

fn invalid(field: &'static str, reason: &'static str) -> ValidationError {
    ValidationError::OutOfRange { field, reason }
}

/// A Discord snowflake as the configuration spells it: a non-zero decimal number without a sign
/// or leading zeros that fits 64 bits.
fn check_snowflake(field: &'static str, value: &str) -> Result<(), ValidationError> {
    if value.is_empty()
        || value.len() > 20
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || value.starts_with('0')
        || value.parse::<u64>().is_err()
    {
        return Err(invalid(field, "expected a Discord ID (digits only)"));
    }
    Ok(())
}

fn check_thread_id(field: &'static str, value: &str) -> Result<(), ValidationError> {
    if value.is_empty()
        || value.len() > MAX_INTAKE_THREAD_BYTES
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(invalid(
            field,
            "expected a thread ID of letters, digits, '-' or '_'",
        ));
    }
    Ok(())
}

/// Most guilds one binding holds, and most parent channels over all of its guilds.
pub const MAX_GUILDS: usize = 8;
pub const MAX_CHANNELS: usize = 16;

/// One parent channel of a guild and what the owner allows there. A new channel starts with both
/// kinds of automatic reply on and discovery off (ADR 0049 §1); a save writes all four out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordChannelSettings {
    pub channel_id: String,
    /// The owner confirms the channel is announced and what `discord_read` discloses is
    /// acceptable. A binding cannot be turned on without it for every channel.
    pub content_disclosure_confirmed: bool,
    /// Reply in the channel without asking each time.
    pub auto_reply: bool,
    /// Discover the public threads of the channel; the owner has told their participants.
    pub discover_public_threads: bool,
    /// Reply in the followed public threads of the channel without asking each time.
    pub thread_auto_reply: bool,
}

/// One guild of a binding: the one role the intake agent may give and take away, and the parent
/// channels the binding reads in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordGuildSettings {
    pub guild_id: String,
    /// The role of this guild the agent may give and take away. In this project, whoever holds it
    /// is quiet without a rule of the owner; nothing about the role itself is edited here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantine_role_id: Option<String>,
    pub channels: Vec<DiscordChannelSettings>,
}

fn check_guilds(guilds: &[DiscordGuildSettings]) -> Result<(), ValidationError> {
    check_count("guilds", guilds.len(), MAX_GUILDS)?;
    if guilds.is_empty() {
        return Err(invalid("guilds", "a binding needs at least one guild"));
    }
    let mut guild_ids = std::collections::BTreeSet::new();
    let mut channel_ids = std::collections::BTreeSet::new();
    for guild in guilds {
        check_snowflake("guild_id", &guild.guild_id)?;
        if let Some(role) = &guild.quarantine_role_id {
            check_snowflake("quarantine_role_id", role)?;
        }
        if !guild_ids.insert(guild.guild_id.as_str()) || guild.channels.is_empty() {
            return Err(invalid(
                "guilds",
                "a guild is named once and needs at least one channel",
            ));
        }
        for channel in &guild.channels {
            check_snowflake("channel_id", &channel.channel_id)?;
            if !channel_ids.insert(channel.channel_id.as_str()) {
                return Err(invalid("channels", "a channel is named once"));
            }
        }
    }
    check_count("channels", channel_ids.len(), MAX_CHANNELS)
}

/// Write the fields of the project's binding. A project that has none gets one, turned off; the
/// core names it and resolves the bot's user ID from the token stored under its keyring account,
/// so a first save needs a stored token. The guilds and channels are the whole set the binding
/// has afterwards: a guild or channel left out is removed, and the rules of users and roles stay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveProjectDiscordSettings {
    pub operation_id: OperationId,
    pub project: ProjectId,
    /// [`ProjectDiscordSettingsView::revision`], the revision the form was read at.
    pub expected_revision: SettingsRevision,
    /// The evorch thread (not a Discord thread) that receives the notices.
    pub intake_thread: String,
    /// The conversation offered the work the intake proposes; none, and nothing is proposed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_thread: Option<String>,
    pub guilds: Vec<DiscordGuildSettings>,
}

impl SaveProjectDiscordSettings {
    pub(in crate::namespaces) fn validate(&self) -> Result<(), ValidationError> {
        check_thread_id("intake_thread", &self.intake_thread)?;
        if let Some(lead) = &self.lead_thread {
            check_thread_id("lead_thread", lead)?;
            if lead == &self.intake_thread {
                return Err(invalid(
                    "lead_thread",
                    "the intake thread cannot be its own lead",
                ));
            }
        }
        check_guilds(&self.guilds)
    }
}

/// Turn the project's binding on or off. Turning it on needs the owner's disclosure
/// confirmation; turning it off needs nothing, whatever the token and the thread are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetProjectDiscordEnabled {
    pub operation_id: OperationId,
    pub project: ProjectId,
    pub expected_revision: SettingsRevision,
    pub enabled: bool,
}

/// What an owner lifts for one parent channel after looking at Discord: the stop of the replies
/// of the channel (and its threads), of the deletions in them, or of the role changes of its
/// guild (ADR 0049 §4). A stop is never lifted by an agent, by a timer or by a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordWriteScope {
    Replies,
    Deletes,
    Roles,
}

/// Lift one stop of one parent channel of the project's binding. It changes no configuration (so it
/// quotes no revision), is accepted only over a verified local connection, and lifts nothing for a
/// channel the project's binding does not hold. A write whose outcome is unknown stays taken: it is
/// never sent or reverted again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeProjectDiscordWrites {
    pub operation_id: OperationId,
    pub project: ProjectId,
    /// The parent channel whose stop is lifted; for the role changes, the stop of its guild.
    pub channel_id: String,
    pub scope: DiscordWriteScope,
}

impl ResumeProjectDiscordWrites {
    pub(in crate::namespaces) fn validate(&self) -> Result<(), ValidationError> {
        check_snowflake("channel_id", &self.channel_id)
    }
}

/// Where the project's binding is defined, and so where it is edited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum DiscordDefinition {
    /// The project has no binding. A save adds one to `config.toml`.
    None,
    /// `config.toml` alone defines the binding.
    MainFile,
    /// These included files define the binding, in whole or in part: it is read-only here and
    /// is edited in them.
    IncludedFiles { files: Vec<String> },
}

/// The values of a binding that the form shows. The bot's user ID is the one the core resolved;
/// the rules of users and roles are only counted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordBindingSettings {
    pub enabled: bool,
    pub bot_user_id: String,
    pub intake_thread: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_thread: Option<String>,
    pub guilds: Vec<DiscordGuildSettings>,
    /// How many author rules the binding has; edited in the Config file.
    pub users: u32,
    /// How many role rules the binding has, over all its guilds; edited in the Config file.
    pub roles: u32,
}

/// Why a binding of the project's text stays closed instead of being read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordClosedReason {
    /// It is in the Phase 1 form (one guild and channel in the binding itself). Nothing is connected
    /// or sent for it; the project is set up again in Phase 2 form.
    PhaseOneFormat,
}

/// What the Discord form of a project shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectDiscordSettingsView {
    /// The revision of the configuration this was read at; quote it in a command.
    pub revision: SettingsRevision,
    pub definition: DiscordDefinition,
    /// The binding, when the project has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<DiscordBindingSettings>,
    /// A binding of the Phase 1 text names this project and stays closed; saving the form sets the
    /// project up again and replaces it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<DiscordClosedReason>,
    /// The OS keyring account the bot token is (or will be) stored under: the binding's own, or
    /// the one the core names for a new binding.
    pub account: String,
    /// The other bindings (`binding <name>`) and providers (`provider <name>`) that use that
    /// account. Storing or removing the token changes it for them too, so the form asks first and
    /// quotes this list in the command.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_with: Vec<String>,
    /// The conversations of the project the core judged able to take handed-off work (an ordinary,
    /// not archived conversation that is not a lane, a branch, a helper or an intake). The form
    /// offers only these; a save names one again and the core judges it again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hand_off_candidates: Vec<String>,
    /// What the owner's screen shows beside the IDs of the saved guilds and channels: their names,
    /// whether another project's binding uses the same guild, and the roles to choose a quarantine
    /// role from. Display only: none of it is read by a save, a judgement or an agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guild_hints: Vec<DiscordGuildHint>,
}

/// The most roles a hint lists for one guild.
pub const MAX_ROLE_CHOICES: usize = 250;

/// What the screen knows of one saved guild. Every name is absent when the core has not seen it
/// since it started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordGuildHint {
    pub guild_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guild_name: Option<String>,
    /// Another project's binding uses this guild too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<DiscordChannelHint>,
    /// The guild's ordinary roles (not `@everyone`, not a bot's own), highest first, as the core
    /// last saw them since it started. The screen offers them only while its latest status says the
    /// guild is connected; otherwise, or when empty, the role's ID is typed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<DiscordRoleChoice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordChannelHint {
    pub channel_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// One role to choose as a guild's quarantine role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordRoleChoice {
    pub role_id: String,
    pub name: String,
    /// The role's colour as Discord gives it (`0`: none).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub color: u32,
    /// The role carries a permission that can reshape the server or remove members: the screen
    /// warns. It never stops a save or a change.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub powerful: bool,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl DiscordGuildHint {
    fn validate(&self) -> Result<(), ValidationError> {
        check_snowflake("guild_id", &self.guild_id)?;
        if let Some(name) = &self.guild_name {
            check_line("guild_name", name, super::MAX_DISPLAY_NAME_BYTES, false)?;
        }
        check_count("channel_hints", self.channels.len(), super::MAX_CHANNELS)?;
        for channel in &self.channels {
            check_snowflake("channel_id", &channel.channel_id)?;
            if let Some(name) = &channel.name {
                check_line("channel_name", name, super::MAX_DISPLAY_NAME_BYTES, false)?;
            }
        }
        check_count("roles", self.roles.len(), MAX_ROLE_CHOICES)?;
        for role in &self.roles {
            check_snowflake("role_id", &role.role_id)?;
            check_line(
                "role_name",
                &role.name,
                super::MAX_DISPLAY_NAME_BYTES,
                false,
            )?;
        }
        Ok(())
    }
}

impl ProjectDiscordSettingsView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("account", &self.account, MAX_NAME_BYTES, false)?;
        check_count("shared_with", self.shared_with.len(), MAX_SHARED)?;
        check_count(
            "hand_off_candidates",
            self.hand_off_candidates.len(),
            MAX_HAND_OFF_CANDIDATES,
        )?;
        self.hand_off_candidates
            .iter()
            .try_for_each(|thread| check_thread_id("hand_off_candidates", thread))?;
        check_count("guild_hints", self.guild_hints.len(), MAX_GUILDS)?;
        self.guild_hints
            .iter()
            .try_for_each(DiscordGuildHint::validate)?;
        self.shared_with
            .iter()
            .try_for_each(|name| check_line("shared_with", name, MAX_NAME_BYTES + 16, false))?;
        if let DiscordDefinition::IncludedFiles { files } = &self.definition {
            check_count("files", files.len(), MAX_DEFINING_FILES)?;
            files
                .iter()
                .try_for_each(|file| check_line("file", file, 4096, false))?;
        }
        if let Some(binding) = &self.binding {
            check_snowflake("bot_user_id", &binding.bot_user_id)?;
            check_thread_id("intake_thread", &binding.intake_thread)?;
            if let Some(lead) = &binding.lead_thread {
                check_thread_id("lead_thread", lead)?;
            }
            check_guilds(&binding.guilds)?;
        }
        Ok(())
    }
}

/// The answer to `get_project_discord_settings`: the view of `project`, or none when the user
/// configuration cannot be read strictly (the status card says so).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectDiscordSettingsReply {
    pub project: ProjectId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<ProjectDiscordSettingsView>,
}

impl ProjectDiscordSettingsReply {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.view
            .as_ref()
            .map_or(Ok(()), ProjectDiscordSettingsView::validate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(id: &str) -> DiscordChannelSettings {
        DiscordChannelSettings {
            channel_id: id.into(),
            content_disclosure_confirmed: true,
            auto_reply: true,
            discover_public_threads: false,
            thread_auto_reply: true,
        }
    }

    fn save() -> SaveProjectDiscordSettings {
        SaveProjectDiscordSettings {
            operation_id: OperationId::new("op").unwrap(),
            project: ProjectId::new("p1").unwrap(),
            expected_revision: SettingsRevision::new("0".repeat(64)).unwrap(),
            intake_thread: "thread-abc_1".into(),
            lead_thread: None,
            guilds: vec![DiscordGuildSettings {
                guild_id: "111".into(),
                quarantine_role_id: None,
                channels: vec![channel("222")],
            }],
        }
    }

    #[test]
    fn a_save_takes_only_ids_the_configuration_accepts() {
        assert!(save().validate().is_ok());
        for bad in [
            "",
            "0",
            "012",
            "-1",
            "1 2",
            "99999999999999999999999",
            "１２",
        ] {
            let mut command = save();
            command.guilds[0].guild_id = bad.into();
            assert!(command.validate().is_err(), "guild {bad:?}");
            let mut command = save();
            command.guilds[0].channels[0].channel_id = bad.into();
            assert!(command.validate().is_err(), "channel {bad:?}");
            let mut command = save();
            command.guilds[0].quarantine_role_id = Some(bad.into());
            assert!(command.validate().is_err(), "role {bad:?}");
        }
        for bad in [
            "",
            "a b",
            "a/b",
            "a.b",
            &"x".repeat(MAX_INTAKE_THREAD_BYTES + 1),
        ] {
            let mut command = save();
            command.intake_thread = bad.into();
            assert!(command.validate().is_err(), "thread {bad:?}");
            let mut command = save();
            command.lead_thread = Some(bad.into());
            assert!(command.validate().is_err(), "lead {bad:?}");
        }
        let mut own_lead = save();
        own_lead.lead_thread = Some(own_lead.intake_thread.clone());
        assert!(own_lead.validate().is_err());
    }

    #[test]
    fn the_set_of_guilds_and_channels_is_bounded_and_has_no_duplicate() {
        let mut command = save();
        command.guilds.clear();
        assert!(command.validate().is_err(), "no guild");
        let mut command = save();
        command.guilds[0].channels.clear();
        assert!(command.validate().is_err(), "a guild without a channel");
        let mut command = save();
        command.guilds.push(command.guilds[0].clone());
        assert!(command.validate().is_err(), "a guild twice");
        let mut command = save();
        command.guilds[0].channels.push(channel("222"));
        assert!(command.validate().is_err(), "a channel twice");
        let mut command = save();
        command.guilds[0].channels = (0..=MAX_CHANNELS)
            .map(|index| channel(&(300 + index).to_string()))
            .collect();
        assert!(command.validate().is_err(), "too many channels");
        let mut many = save();
        many.guilds = (0..MAX_GUILDS)
            .map(|index| DiscordGuildSettings {
                guild_id: (100 + index).to_string(),
                quarantine_role_id: Some("9".into()),
                channels: vec![channel(&(500 + index).to_string())],
            })
            .collect();
        assert!(many.validate().is_ok());
        many.guilds.push(DiscordGuildSettings {
            guild_id: "999".into(),
            quarantine_role_id: None,
            channels: vec![channel("998")],
        });
        assert!(many.validate().is_err(), "too many guilds");
    }

    #[test]
    fn a_resume_names_one_channel_by_its_id_and_nothing_else() {
        let resume = ResumeProjectDiscordWrites {
            operation_id: OperationId::new("op").unwrap(),
            project: ProjectId::new("p1").unwrap(),
            channel_id: "222".into(),
            scope: DiscordWriteScope::Roles,
        };
        assert!(resume.validate().is_ok());
        for bad in ["", "0", "01", "a", "-1"] {
            let mut command = resume.clone();
            command.channel_id = bad.into();
            assert!(command.validate().is_err(), "{bad:?}");
        }
        let mut wire = serde_json::to_value(&resume).unwrap();
        assert_eq!(wire["scope"], "roles");
        wire["bot_user_id"] = "300".into();
        assert!(serde_json::from_value::<ResumeProjectDiscordWrites>(wire).is_err());
    }

    #[test]
    fn the_commands_refuse_fields_a_client_must_not_choose() {
        for forbidden in ["project_root", "binding", "account", "bot_user_id"] {
            let mut wire = serde_json::to_value(save()).unwrap();
            wire[forbidden] = "x".into();
            assert!(
                serde_json::from_value::<SaveProjectDiscordSettings>(wire).is_err(),
                "{forbidden}"
            );
        }
    }
}
