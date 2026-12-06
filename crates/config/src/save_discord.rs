//! Writes one Discord binding of the user's main file, and only the keys the editor owns.
//!
//! The text of every other binding, the rules of users and roles, comments and every other
//! section stay as they were. A key whose value is already the wanted one is not rewritten, so
//! a save that changes nothing returns the very same text.

use std::path::PathBuf;

use toml_edit::{DocumentMut, Item, Value};

use crate::{ConfigError, DiscordId};

/// What Project settings changes of a binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordBindingChange {
    /// Add the binding `name`, turned off and with automatic replies off. It must not exist in
    /// the file yet.
    Create {
        name: String,
        project_root: PathBuf,
        guild_id: DiscordId,
        channel_id: DiscordId,
        bot_user_id: DiscordId,
        intake_thread: String,
        account: String,
        content_disclosure_confirmed: bool,
    },
    /// Change keys of the binding `name` the file itself defines; `None` leaves a key alone.
    Update {
        name: String,
        enabled: Option<bool>,
        guild_id: Option<DiscordId>,
        channel_id: Option<DiscordId>,
        intake_thread: Option<String>,
        content_disclosure_confirmed: Option<bool>,
        auto_reply: Option<bool>,
    },
}

fn text_error(message: impl AsRef<str>) -> ConfigError {
    crate::save::invalid_field("config.toml", message.as_ref())
}

fn set(table: &mut dyn toml_edit::TableLike, key: &str, wanted: Value) {
    match table.get_mut(key) {
        Some(Item::Value(current)) => {
            let same = match (&*current, &wanted) {
                (Value::Boolean(a), Value::Boolean(b)) => a.value() == b.value(),
                (Value::String(a), Value::String(b)) => a.value() == b.value(),
                _ => false,
            };
            if !same {
                let decor = current.decor().clone();
                *current = wanted;
                *current.decor_mut() = decor;
            }
        }
        _ => {
            table.insert(key, Item::Value(wanted));
        }
    }
}

/// The text of `original` with `change` applied.
///
/// # Errors
/// `original` is not TOML, the binding to add is already there, the binding to change is not
/// a table of this file, or a name or value is not one the configuration accepts.
pub fn discord_binding_text(
    original: &str,
    change: &DiscordBindingChange,
) -> Result<String, ConfigError> {
    let mut doc: DocumentMut = original
        .parse()
        .map_err(|error: toml_edit::TomlError| text_error(error.message()))?;
    match change {
        DiscordBindingChange::Create {
            name,
            project_root,
            guild_id,
            channel_id,
            bot_user_id,
            intake_thread,
            account,
            content_disclosure_confirmed,
        } => {
            let root = project_root
                .to_str()
                .ok_or_else(|| text_error("the project root is not text"))?;
            if doc
                .get("discord")
                .and_then(|discord| discord.get("bindings"))
                .and_then(|bindings| bindings.get(name))
                .is_some()
            {
                return Err(text_error("the binding already exists"));
            }
            {
                let table =
                    crate::save_agent_features::table_at(&mut doc, &["discord", "bindings", name])?;
                table.insert("enabled", toml_edit::value(false));
                table.insert("project_root", toml_edit::value(root));
                table.insert("guild_id", toml_edit::value(guild_id.as_str()));
                table.insert("channel_id", toml_edit::value(channel_id.as_str()));
                table.insert("bot_user_id", toml_edit::value(bot_user_id.as_str()));
                table.insert("intake_thread", toml_edit::value(intake_thread.as_str()));
                table.insert(
                    "content_disclosure_confirmed",
                    toml_edit::value(*content_disclosure_confirmed),
                );
                table.insert("auto_reply", toml_edit::value(false));
            }
            let credential = crate::save_agent_features::table_at(
                &mut doc,
                &["discord", "bindings", name, "credential"],
            )?;
            credential.insert("type", toml_edit::value("keyring"));
            credential.insert("service", toml_edit::value(crate::DISCORD_KEYRING_SERVICE));
            credential.insert("account", toml_edit::value(account.as_str()));
        }
        DiscordBindingChange::Update {
            name,
            enabled,
            guild_id,
            channel_id,
            intake_thread,
            content_disclosure_confirmed,
            auto_reply,
        } => {
            let table = doc
                .get_mut("discord")
                .and_then(Item::as_table_like_mut)
                .and_then(|discord| discord.get_mut("bindings"))
                .and_then(Item::as_table_like_mut)
                .and_then(|bindings| bindings.get_mut(name))
                .and_then(Item::as_table_like_mut)
                .ok_or_else(|| text_error("the binding is not defined in this file"))?;
            if let Some(enabled) = enabled {
                set(table, "enabled", Value::from(*enabled));
            }
            if let Some(guild) = guild_id {
                set(table, "guild_id", Value::from(guild.as_str()));
            }
            if let Some(channel) = channel_id {
                set(table, "channel_id", Value::from(channel.as_str()));
            }
            if let Some(thread) = intake_thread {
                set(table, "intake_thread", Value::from(thread.as_str()));
            }
            if let Some(confirmed) = content_disclosure_confirmed {
                set(
                    table,
                    "content_disclosure_confirmed",
                    Value::from(*confirmed),
                );
            }
            if let Some(auto) = auto_reply {
                set(table, "auto_reply", Value::from(*auto));
            }
        }
    }
    Ok(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(text: &str) -> DiscordId {
        DiscordId::try_from(text).unwrap()
    }

    fn create() -> DiscordBindingChange {
        DiscordBindingChange::Create {
            name: "p-abc".into(),
            project_root: "/work/project".into(),
            guild_id: id("100"),
            channel_id: id("200"),
            bot_user_id: id("300"),
            intake_thread: "thread-1".into(),
            account: "discord-abc".into(),
            content_disclosure_confirmed: true,
        }
    }

    fn update(auto_reply: Option<bool>) -> DiscordBindingChange {
        DiscordBindingChange::Update {
            name: "mine".into(),
            enabled: None,
            guild_id: None,
            channel_id: None,
            intake_thread: None,
            content_disclosure_confirmed: None,
            auto_reply,
        }
    }

    // Given: a file with comments, another section and another binding
    // When: a new binding is created
    // Then: the new binding loads as a turned-off binding of the keyring, and the rest of the
    //       text is byte for byte what it was
    #[test]
    fn a_new_binding_is_appended_and_nothing_else_moves() {
        let original = "# my settings\n[metrics]\nretention_days = 3 # keep\n\n[discord.bindings.mine]\n# the old one\nenabled = false\nauto_reply = true\n";
        let text = discord_binding_text(original, &create()).unwrap();
        assert!(text.starts_with(original), "{text}");
        let parsed: toml::Table = toml::from_str(&text).unwrap();
        let binding = &parsed["discord"]["bindings"]["p-abc"];
        assert_eq!(binding["enabled"].as_bool(), Some(false));
        assert_eq!(binding["auto_reply"].as_bool(), Some(false));
        assert_eq!(binding["bot_user_id"].as_str(), Some("300"));
        assert_eq!(binding["credential"]["service"].as_str(), Some("evorch"));
        assert_eq!(
            binding["credential"]["account"].as_str(),
            Some("discord-abc")
        );
    }

    // Given: an empty file
    // When: a binding is created
    // Then: no empty [discord] or [discord.bindings] header is written
    #[test]
    fn creating_in_an_empty_file_writes_no_empty_parent_tables() {
        let text = discord_binding_text("", &create()).unwrap();
        assert!(!text.contains("[discord]\n"), "{text}");
        assert!(!text.contains("[discord.bindings]\n"), "{text}");
        assert!(text.contains("[discord.bindings.p-abc]"), "{text}");
    }

    #[test]
    fn a_binding_that_exists_is_never_created_over() {
        let once = discord_binding_text("", &create()).unwrap();
        assert!(discord_binding_text(&once, &create()).is_err());
    }

    // Given: a binding with comments and a value already wanted
    // When: it is updated with the same value, then with another
    // Then: the same value leaves the text identical, the other changes that key only
    #[test]
    fn an_update_changes_only_the_named_key_and_keeps_comments() {
        let original = "[discord.bindings.mine]\nenabled = false # off\nauto_reply = true # asks no one\nintake_thread = \"t\"\n";
        assert_eq!(
            discord_binding_text(original, &update(Some(true))).unwrap(),
            original
        );
        let changed = discord_binding_text(original, &update(Some(false))).unwrap();
        assert_eq!(
            changed,
            "[discord.bindings.mine]\nenabled = false # off\nauto_reply = false # asks no one\nintake_thread = \"t\"\n"
        );
    }

    #[test]
    fn an_update_of_a_binding_the_file_does_not_define_is_refused() {
        assert!(discord_binding_text("[metrics]\n", &update(Some(true))).is_err());
        assert!(discord_binding_text("not toml [", &update(Some(true))).is_err());
    }
}
