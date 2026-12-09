use config::{Config, ConfigError, DiscordId, DiscordStanding, DiscordVisibility, LoadOptions};

const BINDING: &str = r#"
version = 3
[discord.bindings.main]
enabled = true
project_root = "/work/project"
guild_id = "100"
channel_id = "200"
bot_user_id = "300"
intake_thread = "thread-abc12345"
credential = { type = "keyring", service = "evorch", account = "discord-main" }
content_disclosure_confirmed = true
auto_reply = false

[discord.bindings.main.users.111]
visibility = "normal"
standing = "owner"
note = "maintainer"

[discord.bindings.main.users.222]
visibility = "blocked"

[discord.bindings.main.roles.333]
visibility = "ignore"
"#;

fn user_dir(text: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), text).unwrap();
    dir
}

fn strict(dir: &tempfile::TempDir) -> Result<Config, ConfigError> {
    Config::load_strict(&LoadOptions {
        user_config_dir: Some(dir.path().into()),
        read_env: false,
        ..Default::default()
    })
}

fn id(text: &str) -> DiscordId {
    DiscordId::try_from(text).unwrap()
}

#[test]
fn nothing_is_configured_or_enabled_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let config = strict(&dir).unwrap();
    assert!(config.discord.bindings.is_empty());
    assert!(!config.discord.any_enabled());
}

#[test]
fn a_user_binding_loads_strictly_and_survives_a_serialization_round_trip() {
    let dir = user_dir(BINDING);
    let config = strict(&dir).unwrap();
    let binding = &config.discord.bindings["main"];
    assert!(binding.enabled && !binding.auto_reply);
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
guild_id = "100"
channel_id = "201"
bot_user_id = "300"
intake_thread = "thread-other"
credential = { type = "keyring", service = "evorch", account = "discord-other" }
"#,
    )
    .unwrap();
    let config = strict(&dir).unwrap();
    assert_eq!(config.discord.bindings.len(), 2);
    assert!(config.discord.bindings["main"].enabled);
    assert!(!config.discord.bindings["other"].enabled);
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
                        "EVORCH_DISCORD__BINDINGS__MAIN__AUTO_REPLY".into(),
                        "true".into(),
                    ),
                ]
                .into(),
            ),
            cli_overrides: Some(
                toml::from_str("[discord.bindings.main]\nenabled = true\nauto_reply = true\n")
                    .unwrap(),
            ),
            ..Default::default()
        }
    };
    let effective = Config::load(&opts(None)).unwrap();
    assert!(effective.discord.bindings.is_empty());

    let user_binding = BINDING.replace("enabled = true", "enabled = false");
    let effective = Config::load_strict(&opts(Some(&user_binding))).unwrap();
    let binding = &effective.discord.bindings["main"];
    assert!(!binding.enabled);
    assert!(!binding.auto_reply);
}

#[test]
fn token_like_keys_and_environment_credentials_are_refused() {
    for (name, text) in [
        (
            "token beside the reference",
            BINDING.replace("auto_reply = false", "auto_reply = false\ntoken = \"abc\""),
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
            "bot_token key",
            BINDING.replace(
                "auto_reply = false",
                "auto_reply = false\nbot_token = \"abc\"",
            ),
        ),
    ] {
        let dir = user_dir(&text);
        for result in [
            strict(&dir).map(|_| ()),
            Config::load(&LoadOptions {
                user_config_dir: Some(dir.path().into()),
                read_env: false,
                ..Default::default()
            })
            .map(|_| ()),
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
guild_id = \"100\"
channel_id = \"200\"
bot_user_id = \"300\"
intake_thread = \"thread-other\"
credential = {{ type = \"keyring\", service = \"evorch\", account = \"discord-alias\" }}
"
    );
    let error = strict(&user_dir(&shared)).unwrap_err().to_string();
    assert!(error.contains("channel_id"), "{error}");

    let unconfirmed = user_dir(&BINDING.replace("content_disclosure_confirmed = true", ""));
    let error = strict(&unconfirmed).unwrap_err().to_string();
    assert!(error.contains("content_disclosure_confirmed"), "{error}");

    let integer_id = user_dir(&BINDING.replace("channel_id = \"200\"", "channel_id = 200"));
    assert!(strict(&integer_id).is_err());

    // Discovering public threads has no setting in this build (DC-13): no file, include, or layer
    // can switch it on, and the schema does not offer it.
    let discovery = user_dir(&BINDING.replace(
        "auto_reply = false",
        "auto_reply = false\ndiscover_public_threads = true",
    ));
    assert!(strict(&discovery).is_err());
    let loaded = strict(&user_dir(BINDING)).unwrap();
    assert!(
        loaded
            .discord
            .bindings
            .values()
            .all(|binding| !binding.discover_public_threads)
    );
    let schema = serde_json::to_string(&schemars::schema_for!(config::DiscordBinding)).unwrap();
    assert!(!schema.contains("discover_public_threads"));

    // The same holds for replying in followed threads: it is not a setting of this build, and a
    // binding from the settings has it off.
    let thread_reply = user_dir(&BINDING.replace(
        "auto_reply = false",
        "auto_reply = false\nthread_auto_reply = true",
    ));
    assert!(strict(&thread_reply).is_err());
    assert!(
        loaded
            .discord
            .bindings
            .values()
            .all(|binding| !binding.thread_auto_reply)
    );
    assert!(!schema.contains("thread_auto_reply"));

    // Choosing the role the agent may give and take away has no setting in this build either
    // (DC-13): nothing in the settings selects one, and the schema does not offer it.
    let quarantine = user_dir(&BINDING.replace(
        "auto_reply = false",
        "auto_reply = false\nquarantine_role_id = \"20\"",
    ));
    assert!(strict(&quarantine).is_err());
    assert!(
        loaded
            .discord
            .bindings
            .values()
            .all(|binding| binding.quarantine_role_id.is_none())
    );
    assert!(!schema.contains("quarantine_role_id"));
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
            "guild given as a table",
            "guild_id = \"100\"",
            format!("guild_id = {{ x = \"{SECRET}\" }}"),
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
        let unresolved_error = Config::load_unresolved(&LoadOptions {
            user_config_dir: Some(dir.path().into()),
            read_env: false,
            ..Default::default()
        })
        .expect_err(case);
        for error in [strict_error, discord_error, unresolved_error] {
            let text = format!("{error} {error:?}");
            assert!(!text.contains(SECRET), "{case}: {text}");
            assert!(text.contains("discord"), "{case}: {text}");
        }
    }
}
