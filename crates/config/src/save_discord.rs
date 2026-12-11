//! Writes one Discord binding of the user's main file, and only the keys the editor owns.
//!
//! The text of every other binding, the rules of users and roles, comments and every other
//! section stay as they were. A key whose value is already the wanted one is not rewritten, so
//! a save that changes nothing returns the very same text. What the form saves of a channel is
//! written out whole (replies and discovery included, so an `off` the owner chose is never left to
//! a default), and nothing else is written for a key the save does not name.

use std::path::PathBuf;

use toml_edit::{DocumentMut, Item, Value};

use crate::{ConfigError, DiscordId};

/// What Project settings saves of one parent channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordChannelChange {
    pub channel_id: DiscordId,
    pub content_disclosure_confirmed: bool,
    pub auto_reply: bool,
    pub discover_public_threads: bool,
    pub thread_auto_reply: bool,
}

/// What Project settings saves of one guild: the role the agent may give and take away, and the
/// parent channels. The rules of roles under the guild are never part of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordGuildChange {
    pub guild_id: DiscordId,
    pub quarantine_role_id: Option<DiscordId>,
    pub channels: Vec<DiscordChannelChange>,
}

/// What Project settings changes of a binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordBindingChange {
    /// Add the binding `name`, turned off. It must not exist in the file yet, and a binding of
    /// the Phase 1 text of the same project root in this file is removed: it was closed, and the
    /// owner sets the project up again here.
    Create {
        name: String,
        project_root: PathBuf,
        bot_user_id: DiscordId,
        intake_thread: String,
        lead_thread: Option<String>,
        account: String,
        guilds: Vec<DiscordGuildChange>,
    },
    /// Change keys of the binding `name` the file itself defines; `None` leaves a key alone.
    Update {
        name: String,
        enabled: Option<bool>,
        intake_thread: Option<String>,
        /// `Some(None)` removes the lead.
        lead_thread: Option<Option<String>>,
        /// The guilds and channels the binding has afterwards: what is not named is removed.
        guilds: Option<Vec<DiscordGuildChange>>,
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

fn binding_table<'a>(
    doc: &'a mut DocumentMut,
    name: &str,
) -> Option<&'a mut dyn toml_edit::TableLike> {
    doc.get_mut("discord")
        .and_then(Item::as_table_like_mut)
        .and_then(|discord| discord.get_mut("bindings"))
        .and_then(Item::as_table_like_mut)
        .and_then(|bindings| bindings.get_mut(name))
        .and_then(Item::as_table_like_mut)
}

fn is_phase_one(table: &dyn toml_edit::TableLike) -> bool {
    table.contains_key("guild_id") || table.contains_key("channel_id")
}

fn apply_guilds(
    doc: &mut DocumentMut,
    name: &str,
    guilds: &[DiscordGuildChange],
) -> Result<(), ConfigError> {
    let wanted: Vec<&str> = guilds.iter().map(|guild| guild.guild_id.as_str()).collect();
    if let Some(existing) = binding_table(doc, name)
        .and_then(|binding| binding.get_mut("guilds"))
        .and_then(Item::as_table_like_mut)
    {
        let stale: Vec<String> = existing
            .iter()
            .map(|(key, _)| key.to_owned())
            .filter(|key| !wanted.contains(&key.as_str()))
            .collect();
        for key in stale {
            existing.remove(&key);
        }
    }
    for guild in guilds {
        let guild_id = guild.guild_id.as_str();
        let table = crate::save_agent_features::table_at(
            doc,
            &["discord", "bindings", name, "guilds", guild_id],
        )?;
        match &guild.quarantine_role_id {
            Some(role) => set(table, "quarantine_role_id", Value::from(role.as_str())),
            None => {
                table.remove("quarantine_role_id");
            }
        }
        let wanted: Vec<&str> = guild
            .channels
            .iter()
            .map(|channel| channel.channel_id.as_str())
            .collect();
        if let Some(existing) = table.get_mut("channels").and_then(Item::as_table_like_mut) {
            let stale: Vec<String> = existing
                .iter()
                .map(|(key, _)| key.to_owned())
                .filter(|key| !wanted.contains(&key.as_str()))
                .collect();
            for key in stale {
                existing.remove(&key);
            }
        }
        for channel in &guild.channels {
            let table = crate::save_agent_features::table_at(
                doc,
                &[
                    "discord",
                    "bindings",
                    name,
                    "guilds",
                    guild_id,
                    "channels",
                    channel.channel_id.as_str(),
                ],
            )?;
            set(
                table,
                "content_disclosure_confirmed",
                Value::from(channel.content_disclosure_confirmed),
            );
            set(table, "auto_reply", Value::from(channel.auto_reply));
            set(
                table,
                "discover_public_threads",
                Value::from(channel.discover_public_threads),
            );
            set(
                table,
                "thread_auto_reply",
                Value::from(channel.thread_auto_reply),
            );
        }
    }
    Ok(())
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
            bot_user_id,
            intake_thread,
            lead_thread,
            account,
            guilds,
        } => {
            let root = project_root
                .to_str()
                .ok_or_else(|| text_error("the project root is not text"))?;
            if let Some(bindings) = doc
                .get_mut("discord")
                .and_then(Item::as_table_like_mut)
                .and_then(|discord| discord.get_mut("bindings"))
                .and_then(Item::as_table_like_mut)
            {
                if bindings
                    .get(name)
                    .is_some_and(|existing| !existing.as_table_like().is_some_and(is_phase_one))
                {
                    return Err(text_error("the binding already exists"));
                }
                let closed: Vec<String> = bindings
                    .iter()
                    .filter(|(_, item)| {
                        item.as_table_like().is_some_and(|table| {
                            is_phase_one(table)
                                && table
                                    .get("project_root")
                                    .and_then(Item::as_str)
                                    .is_some_and(|text| text == root)
                        })
                    })
                    .map(|(key, _)| key.to_owned())
                    .chain(bindings.get(name).is_some().then(|| name.clone()))
                    .collect();
                for key in closed {
                    bindings.remove(&key);
                }
            }
            {
                let table =
                    crate::save_agent_features::table_at(&mut doc, &["discord", "bindings", name])?;
                table.insert("enabled", toml_edit::value(false));
                table.insert("project_root", toml_edit::value(root));
                table.insert("bot_user_id", toml_edit::value(bot_user_id.as_str()));
                table.insert("intake_thread", toml_edit::value(intake_thread.as_str()));
                if let Some(lead) = lead_thread {
                    table.insert("lead_thread", toml_edit::value(lead.as_str()));
                }
            }
            let credential = crate::save_agent_features::table_at(
                &mut doc,
                &["discord", "bindings", name, "credential"],
            )?;
            credential.insert("type", toml_edit::value("keyring"));
            credential.insert("service", toml_edit::value(crate::DISCORD_KEYRING_SERVICE));
            credential.insert("account", toml_edit::value(account.as_str()));
            apply_guilds(&mut doc, name, guilds)?;
        }
        DiscordBindingChange::Update {
            name,
            enabled,
            intake_thread,
            lead_thread,
            guilds,
        } => {
            let table = binding_table(&mut doc, name)
                .filter(|table| !is_phase_one(*table))
                .ok_or_else(|| text_error("the binding is not defined in this file"))?;
            if let Some(enabled) = enabled {
                set(table, "enabled", Value::from(*enabled));
            }
            if let Some(thread) = intake_thread {
                set(table, "intake_thread", Value::from(thread.as_str()));
            }
            match lead_thread {
                Some(Some(lead)) => set(table, "lead_thread", Value::from(lead.as_str())),
                Some(None) => {
                    table.remove("lead_thread");
                }
                None => {}
            }
            if let Some(guilds) = guilds {
                apply_guilds(&mut doc, name, guilds)?;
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

    fn channel(channel: &str, auto_reply: bool) -> DiscordChannelChange {
        DiscordChannelChange {
            channel_id: id(channel),
            content_disclosure_confirmed: true,
            auto_reply,
            discover_public_threads: false,
            thread_auto_reply: true,
        }
    }

    fn guild(guild: &str, channels: Vec<DiscordChannelChange>) -> DiscordGuildChange {
        DiscordGuildChange {
            guild_id: id(guild),
            quarantine_role_id: None,
            channels,
        }
    }

    fn create() -> DiscordBindingChange {
        DiscordBindingChange::Create {
            name: "p-abc".into(),
            project_root: "/work/project".into(),
            bot_user_id: id("300"),
            intake_thread: "thread-1".into(),
            lead_thread: None,
            account: "discord-abc".into(),
            guilds: vec![guild("100", vec![channel("200", true)])],
        }
    }

    fn update(guilds: Option<Vec<DiscordGuildChange>>) -> DiscordBindingChange {
        DiscordBindingChange::Update {
            name: "mine".into(),
            enabled: None,
            intake_thread: None,
            lead_thread: None,
            guilds,
        }
    }

    const MINE: &str = "[discord.bindings.mine]\nenabled = false # off\nproject_root = \"/work/project\"\nbot_user_id = \"300\"\nintake_thread = \"t\"\n[discord.bindings.mine.users.9]\nvisibility = \"blocked\"\n[discord.bindings.mine.guilds.100]\nquarantine_role_id = \"20\"\n[discord.bindings.mine.guilds.100.roles.30]\nvisibility = \"ignore\"\n[discord.bindings.mine.guilds.100.channels.200]\ncontent_disclosure_confirmed = true\nauto_reply = false # asks\nthread_auto_reply = true\ndiscover_public_threads = false\n";

    // Given: a file with comments, another section and another binding
    // When: a new binding is created
    // Then: it loads as a turned-off binding of the keyring with its channel written out whole, and
    //       the rest of the text is byte for byte what it was
    #[test]
    fn a_new_binding_is_appended_and_nothing_else_moves() {
        let original = "# my settings\n[metrics]\nretention_days = 3 # keep\n\n[discord.bindings.mine]\n# the old one\nenabled = false\n";
        let text = discord_binding_text(original, &create()).unwrap();
        assert!(text.starts_with(original), "{text}");
        let parsed: toml::Table = toml::from_str(&text).unwrap();
        let binding = &parsed["discord"]["bindings"]["p-abc"];
        assert_eq!(binding["enabled"].as_bool(), Some(false));
        assert_eq!(binding["bot_user_id"].as_str(), Some("300"));
        assert_eq!(
            binding["credential"]["account"].as_str(),
            Some("discord-abc")
        );
        let channel = &binding["guilds"]["100"]["channels"]["200"];
        assert_eq!(channel["auto_reply"].as_bool(), Some(true));
        assert_eq!(channel["discover_public_threads"].as_bool(), Some(false));
        assert_eq!(channel["thread_auto_reply"].as_bool(), Some(true));
        assert!(binding.get("lead_thread").is_none());
    }

    #[test]
    fn creating_in_an_empty_file_writes_no_empty_parent_tables() {
        let text = discord_binding_text("", &create()).unwrap();
        for header in [
            "[discord]\n",
            "[discord.bindings]\n",
            "[discord.bindings.p-abc.guilds]\n",
            "[discord.bindings.p-abc.guilds.100.channels]\n",
        ] {
            assert!(!text.contains(header), "{header}: {text}");
        }
        assert!(text.contains("[discord.bindings.p-abc]"), "{text}");
    }

    #[test]
    fn a_binding_that_exists_is_never_created_over() {
        let once = discord_binding_text("", &create()).unwrap();
        assert!(discord_binding_text(&once, &create()).is_err());
    }

    // Given: bindings of the Phase 1 text, one of this project (under the name a new binding gets)
    //        and one of another project
    // When: the project is set up again
    // Then: the project's closed binding is replaced and the other project's stays
    #[test]
    fn setting_up_again_replaces_the_closed_phase_one_binding_of_the_project_only() {
        let old = "[discord.bindings.p-abc]\nproject_root = \"/work/project\"\nguild_id = \"1\"\nchannel_id = \"2\"\n[discord.bindings.other]\nproject_root = \"/work/other\"\nguild_id = \"1\"\nchannel_id = \"3\"\n[discord.bindings.alias]\nproject_root = \"/work/project\"\nguild_id = \"1\"\nchannel_id = \"4\"\n";
        let text = discord_binding_text(old, &create()).unwrap();
        let parsed: toml::Table = toml::from_str(&text).unwrap();
        let bindings = parsed["discord"]["bindings"].as_table().unwrap();
        assert!(bindings["p-abc"].get("guild_id").is_none());
        assert!(bindings["p-abc"].get("guilds").is_some());
        assert!(bindings.get("alias").is_none());
        assert!(bindings["other"].get("guild_id").is_some());
    }

    // Given: a binding with comments, users, role rules and a channel the owner turned replies off in
    // When: it is updated with the same channels, then with a changed channel
    // Then: the same save leaves the text identical, the changed one writes that key only, and the
    //       rules and comments stay
    #[test]
    fn an_update_changes_only_the_named_keys_and_keeps_rules_and_comments() {
        let mut same = guild("100", vec![channel("200", false)]);
        same.quarantine_role_id = Some(id("20"));
        assert_eq!(
            discord_binding_text(MINE, &update(Some(vec![same.clone()]))).unwrap(),
            MINE
        );
        let mut changed = same;
        changed.channels[0].auto_reply = true;
        let text = discord_binding_text(MINE, &update(Some(vec![changed]))).unwrap();
        assert_eq!(
            text,
            MINE.replace("auto_reply = false # asks", "auto_reply = true # asks")
        );
        assert!(text.contains("[discord.bindings.mine.guilds.100.roles.30]"));
        assert!(text.contains("[discord.bindings.mine.users.9]"));
    }

    #[test]
    fn channels_guilds_and_the_role_the_save_does_not_name_are_removed() {
        let wanted = vec![guild(
            "100",
            vec![channel("200", false), channel("201", true)],
        )];
        let text = discord_binding_text(MINE, &update(Some(wanted))).unwrap();
        let parsed: toml::Table = toml::from_str(&text).unwrap();
        let guild = &parsed["discord"]["bindings"]["mine"]["guilds"]["100"];
        assert!(guild.get("quarantine_role_id").is_none());
        assert_eq!(guild["channels"].as_table().unwrap().len(), 2);

        let text = discord_binding_text(
            &text,
            &update(Some(vec![guild_of("101", vec![channel("210", true)])])),
        )
        .unwrap();
        let parsed: toml::Table = toml::from_str(&text).unwrap();
        let guilds = parsed["discord"]["bindings"]["mine"]["guilds"]
            .as_table()
            .unwrap();
        assert_eq!(guilds.keys().collect::<Vec<_>>(), ["101"]);
    }

    fn guild_of(id_text: &str, channels: Vec<DiscordChannelChange>) -> DiscordGuildChange {
        guild(id_text, channels)
    }

    #[test]
    fn the_enabled_flag_and_the_lead_change_without_touching_the_channels() {
        let change = DiscordBindingChange::Update {
            name: "mine".into(),
            enabled: Some(true),
            intake_thread: None,
            lead_thread: Some(Some("thread-lead".into())),
            guilds: None,
        };
        let text = discord_binding_text(MINE, &change).unwrap();
        assert!(text.contains("enabled = true # off"), "{text}");
        assert!(text.contains("lead_thread = \"thread-lead\""), "{text}");
        assert!(text.contains("auto_reply = false # asks"), "{text}");
        let cleared = DiscordBindingChange::Update {
            name: "mine".into(),
            enabled: None,
            intake_thread: None,
            lead_thread: Some(None),
            guilds: None,
        };
        let text = discord_binding_text(&text, &cleared).unwrap();
        assert!(!text.contains("lead_thread"), "{text}");
    }

    #[test]
    fn an_update_of_a_binding_the_file_does_not_define_is_refused() {
        assert!(discord_binding_text("[metrics]\n", &update(None)).is_err());
        assert!(discord_binding_text("not toml [", &update(None)).is_err());
        let closed = "[discord.bindings.mine]\nguild_id = \"1\"\nchannel_id = \"2\"\n";
        assert!(discord_binding_text(closed, &update(None)).is_err());
    }
}
