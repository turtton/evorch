use config::{
    ClosedReason, Config, ConfigError, DiscordId, DiscordStanding, DiscordVisibility, LoadOptions,
};

const BINDING: &str = r#"
version = 3
[discord.bindings.main]
enabled = true
project_root = "/work/project"
bot_user_id = "300"
intake_thread = "thread-abc12345"
credential = { type = "keyring", service = "evorch", account = "discord-main" }

[discord.bindings.main.users.111]
visibility = "normal"
standing = "owner"
note = "maintainer"

[discord.bindings.main.users.222]
visibility = "blocked"

[discord.bindings.main.guilds.100.roles.333]
visibility = "ignore"

[discord.bindings.main.guilds.100.channels.200]
content_disclosure_confirmed = true
auto_reply = false
"#;

/// The Phase 1 text: one guild and channel in the binding itself.
const PHASE_ONE: &str = r#"
version = 3
[discord.bindings.old]
enabled = true
project_root = "/work/old"
guild_id = "100"
channel_id = "250"
bot_user_id = "300"
intake_thread = "thread-old"
credential = { type = "keyring", service = "evorch", account = "discord-old" }
content_disclosure_confirmed = true
auto_reply = true
"#;

fn user_dir(text: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), text).unwrap();
    dir
}

fn options(dir: &tempfile::TempDir) -> LoadOptions {
    LoadOptions {
        user_config_dir: Some(dir.path().into()),
        read_env: false,
        ..Default::default()
    }
}

fn strict(dir: &tempfile::TempDir) -> Result<Config, ConfigError> {
    Config::load_strict(&options(dir))
}

fn id(text: &str) -> DiscordId {
    DiscordId::try_from(text).unwrap()
}

#[test]
fn nothing_is_configured_or_enabled_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let config = strict(&dir).unwrap();
    assert!(config.discord.bindings.is_empty());
    assert!(config.discord_closed.is_empty());
    assert!(!config.discord.any_enabled());
}

#[test]
fn a_user_binding_loads_strictly_and_survives_a_serialization_round_trip() {
    let dir = user_dir(BINDING);
    let config = strict(&dir).unwrap();
    let binding = &config.discord.bindings["main:100:200"];
    assert!(binding.enabled && !binding.auto_reply);
    assert_eq!(binding.lead_thread, None);
    assert_eq!(
        binding.users[&id("111")].standing,
        Some(DiscordStanding::Owner)
    );
    assert_eq!(
        binding.users[&id("222")].visibility,
        DiscordVisibility::Blocked
    );
    assert_eq!(
        binding.roles[&id("333")].visibility,
        DiscordVisibility::Ignore
    );

    #[derive(serde::Serialize)]
    struct Document<'a> {
        discord: &'a config::DiscordConfig,
    }
    let text = toml::to_string(&Document {
        discord: &config.discord,
    })
    .unwrap();
    let again = user_dir(&format!("version = 3\n{text}"));
    assert_eq!(strict(&again).unwrap().discord, config.discord);
    assert_eq!(
        Config::load_discord_settings(dir.path()).unwrap(),
        config.discord
    );
}

// Given: a Phase 2 binding that says nothing about the replies and discovery
// Then: both replies are on and discovery is off, the binding is off (ADR 0049 §1)
#[test]
fn a_new_binding_has_the_phase_two_defaults() {
    let dir = user_dir(
        r#"
version = 3
[discord.bindings.main]
project_root = "/work/project"
bot_user_id = "300"
intake_thread = "thread-abc12345"
credential = { type = "keyring", service = "evorch", account = "discord-main" }
[discord.bindings.main.guilds.100.channels.200]
"#,
    );
    let config = strict(&dir).unwrap();
    let binding = &config.discord.bindings["main:100:200"];
    assert!(!binding.enabled);
    assert!(!binding.discover_public_threads);
    assert!(binding.auto_reply && binding.thread_auto_reply);
    assert!(!binding.content_disclosure_confirmed);
    assert_eq!(binding.quarantine_role_id, None);
}

// Given: replies the owner turned off, and discovery and a role the owner turned on
// Then: they come back as written, and a text of the typed settings has them explicitly
#[test]
fn what_the_owner_set_survives_a_round_trip_and_an_explicit_false_is_not_lost() {
    let dir = user_dir(
        r#"
version = 3
[discord.bindings.main]
project_root = "/work/project"
bot_user_id = "300"
intake_thread = "thread-abc12345"
lead_thread = "thread-lead"
credential = { type = "keyring", service = "evorch", account = "discord-main" }
[discord.bindings.main.guilds.100]
quarantine_role_id = "20"
[discord.bindings.main.guilds.100.channels.200]
auto_reply = false
thread_auto_reply = false
discover_public_threads = true
[discord.bindings.main.guilds.100.channels.201]
[discord.bindings.main.guilds.101.channels.210]
"#,
    );
    let config = strict(&dir).unwrap();
    assert_eq!(config.discord.bindings.len(), 3);
    let first = &config.discord.bindings["main:100:200"];
    assert!(!first.auto_reply && !first.thread_auto_reply && first.discover_public_threads);
    assert_eq!(first.lead_thread.as_deref(), Some("thread-lead"));
    assert_eq!(first.quarantine_role_id, Some(id("20")));
    let sibling = &config.discord.bindings["main:100:201"];
    assert!(sibling.auto_reply && sibling.thread_auto_reply && !sibling.discover_public_threads);
    assert_eq!(sibling.quarantine_role_id, Some(id("20")));
    assert_eq!(
        config.discord.bindings["main:101:210"].quarantine_role_id,
        None
    );

    #[derive(serde::Serialize)]
    struct Document<'a> {
        discord: &'a config::DiscordConfig,
    }
    let text = toml::to_string(&Document {
        discord: &config.discord,
    })
    .unwrap();
    assert!(text.contains("auto_reply = false"), "{text}");
    let again = user_dir(&format!("version = 3\n{text}"));
    assert_eq!(strict(&again).unwrap().discord, config.discord);
}

#[test]
fn drop_ins_add_bindings_without_restating_the_others() {
    let dir = user_dir(&format!("include = [\"config.d/*.toml\"]\n{BINDING}"));
    std::fs::create_dir(dir.path().join("config.d")).unwrap();
    std::fs::write(
        dir.path().join("config.d/other.toml"),
        r#"
version = 3
[discord.bindings.other]
project_root = "/work/other"
bot_user_id = "300"
intake_thread = "thread-other"
credential = { type = "keyring", service = "evorch", account = "discord-other" }
[discord.bindings.other.guilds.100.channels.201]
"#,
    )
    .unwrap();
    let config = strict(&dir).unwrap();
    assert_eq!(config.discord.bindings.len(), 2);
    assert!(config.discord.bindings["main:100:200"].enabled);
    assert!(!config.discord.bindings["other:100:201"].enabled);
}

#[test]
fn project_environment_and_cli_layers_cannot_enable_or_change_a_binding() {
    let user = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let project_config = project.path().join(".agents/evorch");
    std::fs::create_dir_all(&project_config).unwrap();
    std::fs::write(project_config.join("config.toml"), BINDING).unwrap();
    let opts = |user_text: Option<&str>| {
        if let Some(text) = user_text {
            std::fs::write(user.path().join("config.toml"), text).unwrap();
        }
        LoadOptions {
            project_dir: Some(project.path().into()),
            user_config_dir: Some(user.path().into()),
            env: Some(
                [
                    (
                        "EVORCH_DISCORD__BINDINGS__MAIN__ENABLED".into(),
                        "true".into(),
                    ),
                    (
                        "EVORCH_DISCORD__BINDINGS__MAIN__LEAD_THREAD".into(),
                        "thread-lead".into(),
                    ),
                ]
                .into(),
            ),
            cli_overrides: Some(
                toml::from_str("[discord.bindings.main]\nenabled = true\nlead_thread = \"x\"\n")
                    .unwrap(),
            ),
            ..Default::default()
        }
    };
    let effective = Config::load(&opts(None)).unwrap();
    assert!(effective.discord.bindings.is_empty());

    let user_binding = BINDING.replace("enabled = true", "enabled = false");
    let effective = Config::load_strict(&opts(Some(&user_binding))).unwrap();
    let binding = &effective.discord.bindings["main:100:200"];
    assert!(!binding.enabled);
    assert!(!binding.auto_reply);
    assert_eq!(binding.lead_thread, None);
}

#[test]
fn token_like_keys_and_environment_credentials_are_refused() {
    for (name, text) in [
        (
            "token beside the reference",
            BINDING.replace(
                "bot_user_id = \"300\"",
                "bot_user_id = \"300\"\ntoken = \"abc\"",
            ),
        ),
        (
            "token inside the credential",
            BINDING.replace(
                "account = \"discord-main\" }",
                "account = \"discord-main\", token = \"abc\" }",
            ),
        ),
        (
            "environment credential",
            BINDING.replace(
                "{ type = \"keyring\", service = \"evorch\", account = \"discord-main\" }",
                "{ type = \"env\", var = \"DISCORD_TOKEN\" }",
            ),
        ),
        (
            "bot_token key in a channel",
            BINDING.replace(
                "auto_reply = false",
                "auto_reply = false\nbot_token = \"abc\"",
            ),
        ),
        (
            "token in a binding that is closed",
            PHASE_ONE.replace("auto_reply = true", "auto_reply = true\ntoken = \"abc\""),
        ),
    ] {
        let dir = user_dir(&text);
        for result in [
            strict(&dir).map(|_| ()),
            Config::load(&options(&dir)).map(|_| ()),
        ] {
            let error = result.expect_err(name).to_string();
            assert!(!error.contains("abc"), "{name}: {error}");
        }
    }
}

#[test]
fn unknown_keys_and_shared_destinations_are_rejected_strictly() {
    let unknown = user_dir(&BINDING.replace("auto_reply = false", "auto_reply = false\nmode = 1"));
    assert!(strict(&unknown).is_err());

    let shared = format!(
        "{BINDING}
[discord.bindings.alias]
project_root = \"/work/other\"
bot_user_id = \"300\"
intake_thread = \"thread-other\"
credential = {{ type = \"keyring\", service = \"evorch\", account = \"discord-alias\" }}
[discord.bindings.alias.guilds.100.channels.200]
"
    );
    let error = strict(&user_dir(&shared)).unwrap_err().to_string();
    assert!(error.contains("channel_id"), "{error}");

    let unconfirmed = user_dir(&BINDING.replace("content_disclosure_confirmed = true", ""));
    let error = strict(&unconfirmed).unwrap_err().to_string();
    assert!(error.contains("content_disclosure_confirmed"), "{error}");

    let integer_id = user_dir(&BINDING.replace("channels.200", "channels.0200"));
    assert!(strict(&integer_id).is_err());

    let no_channel = user_dir(&BINDING.replace(
        "[discord.bindings.main.guilds.100.channels.200]\ncontent_disclosure_confirmed = true\nauto_reply = false\n",
        "",
    ));
    assert!(strict(&no_channel).is_err());

    let own_lead = user_dir(&BINDING.replace(
        "bot_user_id = \"300\"",
        "bot_user_id = \"300\"\nlead_thread = \"thread-abc12345\"",
    ));
    assert!(strict(&own_lead).is_err());
}

// Given: a binding in the Phase 1 text (one guild and channel in the binding itself)
// Then: every way to load the settings succeeds, the binding is closed with a reason and opens
//       nothing, and a Phase 2 binding next to it is read as usual (ADR 0049 §1, DC-4(a))
#[test]
fn a_phase_one_binding_is_closed_whatever_it_said_about_replies() {
    for replies in ["", "auto_reply = true", "auto_reply = false"] {
        let old = PHASE_ONE.replace("auto_reply = true", replies);
        let both = format!("{old}{}", BINDING.replace("version = 3", ""));
        for text in [old, both] {
            let dir = user_dir(&text);
            let loaded = [
                strict(&dir),
                Config::load(&options(&dir)),
                Config::load_unresolved(&options(&dir)),
            ];
            for config in loaded {
                let config = config.unwrap();
                assert!(
                    config
                        .discord
                        .bindings
                        .keys()
                        .all(|name| !name.starts_with("old")),
                    "the old binding must open nothing"
                );
                if text.contains("bindings.main") {
                    assert!(config.discord.bindings["main:100:200"].enabled);
                }
                assert_eq!(config.discord_closed.len(), 1);
                assert_eq!(config.discord_closed[0].name, "old");
                assert_eq!(
                    config.discord_closed[0].reason,
                    ClosedReason::PhaseOneFormat
                );
                assert_eq!(
                    config.discord_closed[0].project_root.as_deref(),
                    Some(std::path::Path::new("/work/old"))
                );
            }
            let settings = Config::load_discord_settings(dir.path()).unwrap();
            assert!(
                settings
                    .bindings
                    .keys()
                    .all(|name| !name.starts_with("old"))
            );
        }
    }
    let both = user_dir(&format!(
        "{PHASE_ONE}{}",
        BINDING.replace("version = 3", "")
    ));
    let config = strict(&both).unwrap();
    assert!(config.discord.bindings["main:100:200"].enabled);
}

// A file that is not TOML at all is a different failure: no authority can be established.
#[test]
fn a_file_that_is_not_toml_still_fails_the_load() {
    let dir = user_dir("[discord.bindings.old\nenabled = ");
    assert!(strict(&dir).is_err());
    assert!(Config::load_discord_settings(dir.path()).is_err());
}

#[test]
fn a_value_of_the_wrong_type_is_never_echoed_in_the_error() {
    const SECRET: &str = "MTA0fictional.secret.value-do-not-leak";
    let wrong_types = [
        (
            "credential given as text",
            r#"credential = { type = "keyring", service = "evorch", account = "discord-main" }"#,
            format!("credential = \"{SECRET}\""),
        ),
        (
            "enabled given as text",
            "enabled = true",
            format!("enabled = \"{SECRET}\""),
        ),
        (
            "channel given as text",
            "auto_reply = false",
            format!("auto_reply = \"{SECRET}\""),
        ),
        (
            "credential type unknown",
            "type = \"keyring\"",
            format!("type = \"{SECRET}\""),
        ),
    ];
    for (case, from, to) in wrong_types {
        let dir = user_dir(&BINDING.replace(from, &to));
        let strict_error = strict(&dir).expect_err(case);
        let discord_error = Config::load_discord_settings(dir.path()).expect_err(case);
        let unresolved_error = Config::load_unresolved(&options(&dir)).expect_err(case);
        for error in [strict_error, discord_error, unresolved_error] {
            let text = format!("{error} {error:?}");
            assert!(!text.contains(SECRET), "{case}: {text}");
            assert!(text.contains("discord"), "{case}: {text}");
        }
    }
}

fn quarantine_only(blocked_too: bool) -> String {
    format!(
        r#"
version = 3
[discord.bindings.main]
project_root = "/work/project"
bot_user_id = "300"
intake_thread = "thread-abc12345"
credential = {{ type = "keyring", service = "evorch", account = "discord-main" }}
[discord.bindings.main.guilds.100]
quarantine_role_id = "400"
[discord.bindings.main.guilds.100.channels.200]
{}"#,
        if blocked_too {
            "[discord.bindings.main.guilds.100.roles.400]\nvisibility = \"blocked\"\n"
        } else {
            ""
        }
    )
}

// Given: a new binding that only chooses a role for the agent to give and take away, no `roles.<id>`
// When: an author who holds it, one who does not, and one whose roles are unknown are judged
// Then: the holder is quiet (readable, never notified), the others are normal (or quiet while
//       unknown), and the owner's `blocked` for the same role hides it
#[test]
fn a_chosen_role_alone_quiets_its_holders_and_a_blocked_rule_for_it_hides_them() {
    use config::{RoleResolution, Visibility};
    let judge = |text: &str, held: &[&str]| {
        let dir = user_dir(text);
        let config = strict(&dir).unwrap();
        let binding = &config.discord.bindings["main:100:200"];
        let held: Vec<DiscordId> = held.iter().map(|role| id(role)).collect();
        binding
            .judge_author(&id("5"), RoleResolution::Resolved(&held))
            .visibility
    };
    let only = quarantine_only(false);
    assert_eq!(judge(&only, &["400"]), Visibility::Quiet);
    assert_eq!(judge(&only, &["401"]), Visibility::Normal);
    assert_eq!(judge(&only, &[]), Visibility::Normal);
    let dir = user_dir(&only);
    let config = strict(&dir).unwrap();
    let binding = &config.discord.bindings["main:100:200"];
    assert_eq!(
        binding
            .judge_author(&id("5"), RoleResolution::Unresolved)
            .visibility,
        Visibility::Quiet
    );
    assert_eq!(judge(&quarantine_only(true), &["400"]), Visibility::Hidden);
    assert_eq!(judge(&quarantine_only(true), &["401"]), Visibility::Normal);
}

// Given: a Phase 1 binding that names its intake thread
// When: the settings are loaded
// Then: the closed binding says which thread it names and nothing else of the load changes
#[test]
fn phase_one_binding_exposes_intake_thread_and_discord_load_unchanged() {
    let dir = user_dir(PHASE_ONE);
    let config = strict(&dir).unwrap();
    assert_eq!(
        config.discord_closed[0].intake_thread.as_deref(),
        Some("thread-old")
    );
    let without = user_dir(&PHASE_ONE.replace("intake_thread = \"thread-old\"\n", ""));
    let unnamed = strict(&without).unwrap();
    assert_eq!(unnamed.discord_closed[0].intake_thread, None);
    assert_eq!(config.discord, unnamed.discord);
    assert!(config.discord.bindings.is_empty());
}
