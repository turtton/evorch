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

/// Write the fields of the project's binding. A project that has none gets one, turned off, with
/// automatic replies off; the core names it and resolves the bot's user ID from the token stored
/// under its keyring account, so a first save needs a stored token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveProjectDiscordSettings {
    pub operation_id: OperationId,
    pub project: ProjectId,
    /// [`ProjectDiscordSettingsView::revision`], the revision the form was read at.
    pub expected_revision: SettingsRevision,
    pub guild_id: String,
    pub channel_id: String,
    /// The evorch thread (not a Discord thread) that receives the notices.
    pub intake_thread: String,
    /// The owner confirms the channel is announced and what `discord_read` discloses is
    /// acceptable. A binding cannot be turned on without it.
    pub content_disclosure_confirmed: bool,
    /// Reply in the channel without asking each time. Off for a new binding.
    pub auto_reply: bool,
}

impl SaveProjectDiscordSettings {
    pub(in crate::namespaces) fn validate(&self) -> Result<(), ValidationError> {
        check_snowflake("guild_id", &self.guild_id)?;
        check_snowflake("channel_id", &self.channel_id)?;
        check_thread_id("intake_thread", &self.intake_thread)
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
    pub guild_id: String,
    pub channel_id: String,
    pub bot_user_id: String,
    pub intake_thread: String,
    pub content_disclosure_confirmed: bool,
    pub auto_reply: bool,
    /// How many author rules the binding has; edited in the Config file.
    pub users: u32,
    /// How many role rules the binding has; edited in the Config file.
    pub roles: u32,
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
    /// The OS keyring account the bot token is (or will be) stored under: the binding's own, or
    /// the one the core names for a new binding.
    pub account: String,
    /// The other bindings (`binding <name>`) and providers (`provider <name>`) that use that
    /// account. Storing or removing the token changes it for them too, so the form asks first and
    /// quotes this list in the command.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_with: Vec<String>,
}

impl ProjectDiscordSettingsView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("account", &self.account, MAX_NAME_BYTES, false)?;
        check_count("shared_with", self.shared_with.len(), MAX_SHARED)?;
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
            check_snowflake("guild_id", &binding.guild_id)?;
            check_snowflake("channel_id", &binding.channel_id)?;
            check_snowflake("bot_user_id", &binding.bot_user_id)?;
            check_thread_id("intake_thread", &binding.intake_thread)?;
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

    fn save() -> SaveProjectDiscordSettings {
        SaveProjectDiscordSettings {
            operation_id: OperationId::new("op").unwrap(),
            project: ProjectId::new("p1").unwrap(),
            expected_revision: SettingsRevision::new("0".repeat(64)).unwrap(),
            guild_id: "111".into(),
            channel_id: "222".into(),
            intake_thread: "thread-abc_1".into(),
            content_disclosure_confirmed: true,
            auto_reply: false,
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
            command.guild_id = bad.into();
            assert!(command.validate().is_err(), "guild {bad:?}");
            let mut command = save();
            command.channel_id = bad.into();
            assert!(command.validate().is_err(), "channel {bad:?}");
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
        }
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
