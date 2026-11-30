use config::{Config, EscalationApproval, LoadOptions, SandboxConfig, save_sandbox};

#[test]
fn cpu_limit_is_file_only_and_project_can_only_tighten_it_separately() {
    let user = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let project_config = project.path().join(config::PROJECT_CONFIG_DIR);
    std::fs::create_dir_all(project_config.join("config.d")).unwrap();
    let user_config = user.path().join("config.toml");
    std::fs::write(&user_config, "[sandbox]\ncpu_limit = 6\n").unwrap();
    std::fs::write(
        project_config.join("config.toml"),
        "[sandbox]\ncpu_limit = 2\nweb_tools_enabled = false\nescalation_approval = 'yolo'\n",
    )
    .unwrap();
    let override_file = project_config.join("config.d/90-final.toml");
    let opts = LoadOptions {
        user_config_dir: Some(user.path().to_owned()),
        project_dir: Some(project.path().to_owned()),
        env: Some([("EVORCH_SANDBOX__CPU_LIMIT".to_owned(), "9".to_owned())].into()),
        cli_overrides: Some(toml::from_str("[sandbox]\ncpu_limit = 100\n").unwrap()),
        ..Default::default()
    };

    let loaded = Config::load_strict(&opts).unwrap();
    assert_eq!(loaded.sandbox.cpu_limit.unwrap().get(), 6);
    assert!(loaded.sandbox.web_tools_enabled);
    assert_eq!(loaded.sandbox.escalation_approval, EscalationApproval::Auto);
    assert_eq!(
        config::project_cpu_limit(project.path())
            .unwrap()
            .unwrap()
            .get(),
        2
    );
    std::fs::write(&override_file, "[sandbox]\ncpu_limit = 'invalid'\n").unwrap();
    assert_eq!(config::project_cpu_limit(project.path()).unwrap(), None);
    assert_eq!(
        Config::load_strict(&opts)
            .unwrap()
            .sandbox
            .cpu_limit
            .unwrap()
            .get(),
        6
    );
    std::fs::write(&override_file, "[sandbox]\ncpu_limit = 4294967295\n").unwrap();
    assert_eq!(
        config::project_cpu_limit(project.path())
            .unwrap()
            .unwrap()
            .get(),
        u32::MAX
    );

    for invalid in ["0", "-1", "1.0", "'3'", "4294967296"] {
        std::fs::write(&user_config, format!("[sandbox]\ncpu_limit = {invalid}\n")).unwrap();
        assert!(
            Config::load_strict(&opts)
                .unwrap_err()
                .to_string()
                .contains("sandbox.cpu_limit")
        );
    }
    std::fs::write(&user_config, "[sandbox]\n").unwrap();
    assert_eq!(Config::load_strict(&opts).unwrap().sandbox.cpu_limit, None);

    std::fs::remove_dir_all(project_config).unwrap();
    let legacy = project.path().join(".evorch");
    std::fs::create_dir(&legacy).unwrap();
    std::fs::write(legacy.join("config.toml"), "[sandbox]\ncpu_limit = 2\n").unwrap();
    assert_eq!(config::project_cpu_limit(project.path()).unwrap(), None);
}

#[test]
fn saving_interactive_sandbox_settings_preserves_only_the_destination_limit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let interactive = SandboxConfig {
        cpu_limit: std::num::NonZeroU32::new(9),
        web_tools_enabled: false,
        ..Default::default()
    };
    let opts = LoadOptions {
        user_config_dir: Some(dir.path().to_owned()),
        read_env: false,
        ..Default::default()
    };
    save_sandbox(&path, interactive).unwrap();
    assert_eq!(Config::load_strict(&opts).unwrap().sandbox.cpu_limit, None);

    std::fs::write(&path, "[sandbox]\ncpu_limit = 7\n").unwrap();
    save_sandbox(&path, interactive).unwrap();
    let loaded = Config::load_strict(&opts).unwrap().sandbox;
    assert_eq!(loaded.cpu_limit.unwrap().get(), 7);
    assert!(!loaded.web_tools_enabled);
}

#[test]
fn web_tools_default_to_enabled_and_round_trip_disabled() {
    for input in [
        "version = 3",
        "[sandbox]",
        "[sandbox]\nescalation_approval = \"user\"",
    ] {
        let defaults: Config = toml::from_str(input).expect("defaults");
        assert!(defaults.sandbox.web_tools_enabled);
    }

    let dir = tempfile::tempdir().expect("temp");
    std::fs::create_dir_all(dir.path().join(".agents/evorch")).expect("config directory");
    let path = dir.path().join(".agents/evorch/config.toml");
    save_sandbox(
        &path,
        SandboxConfig {
            web_tools_enabled: false,
            ..Default::default()
        },
    )
    .expect("save");
    let loaded = Config::load(&LoadOptions {
        user_config_dir: Some(dir.path().join(".agents/evorch")),
        read_env: false,
        ..Default::default()
    })
    .expect("load");
    assert!(!loaded.sandbox.web_tools_enabled);
    let saved = std::fs::read_to_string(&path).expect("read");
    assert!(saved.contains("web_tools_enabled = false"));
    assert!(!saved.contains("allow_network"));
    assert!(!saved.contains("web_tool_access"));
}

#[test]
fn removed_network_settings_are_rejected_at_the_strict_boundary() {
    for setting in ["allow_network = true", "web_tool_access = \"opt-in\""] {
        let dir = tempfile::tempdir().expect("temp");
        std::fs::create_dir_all(dir.path().join(".agents/evorch")).expect("config directory");
        std::fs::write(
            dir.path().join(".agents/evorch/config.toml"),
            format!("[sandbox]\n{setting}\n"),
        )
        .expect("write");
        let error = Config::load_strict(&LoadOptions {
            user_config_dir: Some(dir.path().join(".agents/evorch")),
            read_env: false,
            ..Default::default()
        })
        .expect_err("removed keys must be rejected");
        assert!(
            error
                .to_string()
                .contains(setting.split(' ').next().unwrap())
        );
    }
}

#[test]
fn escalation_approval_defaults_to_auto_when_section_absent() {
    // Given: a configuration without a sandbox section.
    let config: Config = toml::from_str("version = 3").expect("config");

    // When: inspecting the default sandbox settings.
    let sandbox = config.sandbox;

    // Then: escalation approval is Auto and deny escalation is disabled.
    assert_eq!(sandbox.escalation_approval, EscalationApproval::Auto);
    assert!(!sandbox.escalate_to_user_on_deny);
}

#[test]
fn approval_mode_deserializes_auto_and_legacy_quick_alias() {
    // Given: current and legacy on-disk approval values.
    let auto: Config = toml::from_str("[sandbox]\nescalation_approval = \"auto\"").expect("auto");
    let legacy: Config =
        toml::from_str("[sandbox]\nescalation_approval = \"quick\"").expect("legacy quick");

    // When: serializing the parsed values.
    let serialized = toml::to_string(&auto).expect("serialize");

    // Then: both values select Auto and serialization emits the current name.
    assert_eq!(auto.sandbox.escalation_approval, EscalationApproval::Auto);
    assert_eq!(legacy.sandbox.escalation_approval, EscalationApproval::Auto);
    let serialized_config: Config = toml::from_str(&serialized).expect("serialized TOML");
    assert_eq!(
        serialized_config.sandbox.escalation_approval,
        EscalationApproval::Auto
    );
}

#[test]
fn escalation_approval_parses_user_off_and_yolo_values() {
    // Given: each kebab-case escalation approval value on disk.
    for (value, expected) in [
        ("user", EscalationApproval::User),
        ("off", EscalationApproval::Off),
        ("yolo", EscalationApproval::Yolo),
    ] {
        let text = format!("[sandbox]\nescalation_approval = \"{value}\"\n");

        // When: parsing and serializing the configuration.
        let config: Config = toml::from_str(&text).expect("config");
        let serialized = toml::to_string(&config).expect("serialize");
        let reparsed: Config = toml::from_str(&serialized).expect("reparse");

        // Then: the selected value survives the round trip.
        assert_eq!(reparsed.sandbox.escalation_approval, expected);
    }
}

#[test]
fn save_sandbox_round_trips_every_approval_mode_through_the_file() {
    for mode in [
        EscalationApproval::Auto,
        EscalationApproval::User,
        EscalationApproval::Off,
        EscalationApproval::Yolo,
    ] {
        let tmp = tempfile::tempdir().expect("temp");
        std::fs::create_dir_all(tmp.path().join(".agents/evorch")).expect("config directory");
        let path = tmp.path().join(".agents/evorch/config.toml");

        save_sandbox(
            &path,
            SandboxConfig {
                escalation_approval: mode,
                ..Default::default()
            },
        )
        .expect("save sandbox");
        let config = Config::load_strict(&LoadOptions {
            user_config_dir: Some(tmp.path().join(".agents/evorch")),
            read_env: false,
            ..Default::default()
        })
        .expect("strict load");

        assert_eq!(config.sandbox.escalation_approval, mode);
    }
    assert_eq!(
        SandboxConfig::default().escalation_approval,
        EscalationApproval::Auto,
        "yolo must never become the default"
    );
}

#[test]
fn escalate_to_user_on_deny_defaults_to_false_and_round_trips() {
    // Given: deny escalation enabled in the sandbox section.
    let text = "[sandbox]\nescalate_to_user_on_deny = true\n";

    // When: parsing and serializing the configuration.
    let config: Config = toml::from_str(text).expect("config");
    let serialized = toml::to_string(&config).expect("serialize");
    let reparsed: Config = toml::from_str(&serialized).expect("reparse");

    // Then: the explicit value survives and omission remains false by default.
    assert!(reparsed.sandbox.escalate_to_user_on_deny);
    let defaults: Config = toml::from_str("version = 3").expect("config");
    assert!(!defaults.sandbox.escalate_to_user_on_deny);
}

#[test]
fn save_sandbox_persists_escalation_fields_and_keeps_other_sections() {
    // Given: a document containing an unrelated provider section.
    let tmp = tempfile::tempdir().expect("temp");
    std::fs::create_dir_all(tmp.path().join(".agents/evorch")).expect("config directory");
    let path = tmp.path().join(".agents/evorch/config.toml");
    std::fs::write(
        &path,
        "version = 3\n\n[providers.keep]\nprovider_type = \"openai\"\n",
    )
    .expect("write");
    let sandbox = SandboxConfig {
        web_tools_enabled: false,
        escalation_approval: EscalationApproval::User,
        escalate_to_user_on_deny: true,
        ..Default::default()
    };

    // When: saving only the sandbox section and reloading the document.
    save_sandbox(&path, sandbox).expect("save sandbox");
    let config = Config::load(&LoadOptions {
        user_config_dir: Some(tmp.path().join(".agents/evorch")),
        read_env: false,
        ..LoadOptions::default()
    })
    .expect("reload");

    // Then: both new fields and the unrelated provider remain intact.
    assert_eq!(config.sandbox, sandbox);
    assert!(config.providers.contains_key("keep"));
}
