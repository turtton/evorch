use config::{Config, LoadOptions};

#[test]
fn core_and_web_are_opt_in_trusted_settings_and_strictly_typed() {
    let dir = tempfile::tempdir().unwrap();
    let opts = LoadOptions {
        user_config_dir: Some(dir.path().join("user")),
        project_dir: Some(dir.path().join("project")),
        read_env: false,
        ..Default::default()
    };
    let defaults = Config::load_strict(&opts).unwrap();
    assert!(!defaults.web.enabled);
    assert_eq!(defaults.web.port, 7878);
    assert_eq!(defaults.core.idle_grace_secs, 60);
    std::fs::create_dir_all(dir.path().join("user")).unwrap();
    std::fs::create_dir_all(dir.path().join("project/.agents/evorch")).unwrap();
    std::fs::write(
        dir.path().join("project/.agents/evorch/config.toml"),
        "[web]\nenabled = true\n",
    )
    .unwrap();
    assert!(!Config::load_strict(&opts).unwrap().web.enabled);
    let path = dir.path().join("user/config.toml");
    std::fs::write(&path, "[web]\nenabled = true\nport = 8080\nallowed_hosts = ['core.tailnet.ts.net']\n[core]\nidle_grace_secs = 120\n").unwrap();
    let configured = Config::load_strict(&opts).unwrap();
    assert!(configured.web.enabled);
    assert_eq!(configured.web.allowed_hosts, ["core.tailnet.ts.net"]);
    assert_eq!(configured.core.idle_grace_secs, 120);
    std::fs::write(&path, "[web]\nenabeld = true\n").unwrap();
    assert!(
        Config::load_strict(&opts)
            .unwrap_err()
            .to_string()
            .contains("web.enabeld")
    );
    std::fs::write(&path, "[web]\nport = 65536\n").unwrap();
    assert!(Config::load_strict(&opts).is_err());
}

// Keep the allowlist scenarios identical while using native absolute paths.
fn program(path: &str) -> String {
    if cfg!(windows) {
        format!("C:{path}")
    } else {
        path.to_owned()
    }
}
fn target_toml(text: &str) -> String {
    if cfg!(windows) {
        text.replace("'/", "'C:/")
    } else {
        text.to_owned()
    }
}

#[cfg(windows)]
#[test]
fn windows_restart_programs_require_a_drive_and_a_normal_file_path() {
    let mut settings = config::RestartConfig::default();
    for (path, accepted) in [
        (r"C:\作業\evorch-core.exe", true),
        ("D:/Program Files/evorch-core.exe", true),
        (r"\\?\D:\作業\evorch-core.exe", true),
        (r"\\machine\share\evorch-core.exe", false),
        (r"\\?\UNC\machine\share\core.exe", false),
        (r"C:core.exe", false),
        (r"C:\", false),
        (r"C:\bin\", false),
        ("D:/bin/", false),
        (r"C:\bin\..\core.exe", false),
        (r"C:\data:core.exe", false),
    ] {
        settings.targets.insert(
            "next".into(),
            config::RestartTargetConfig::Fixed { path: path.into() },
        );
        assert_eq!(settings.validate().is_ok(), accepted, "{path}");
    }
}

#[test]
fn restart_allowlist_is_local_file_only_and_reloaded() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::create_dir_all(project.join(".agents/evorch")).unwrap();
    std::fs::write(
        user.join("config.toml"),
        target_toml("[core.restart.targets.next]\npath='/local/core'\n"),
    )
    .unwrap();
    std::fs::write(
        project.join(".agents/evorch/config.toml"),
        target_toml("[core.restart.targets.next]\npath='/project/injected'\n"),
    )
    .unwrap();
    let options = LoadOptions {
        user_config_dir: Some(user.clone()), project_dir: Some(project), read_env: false,
        cli_overrides: Some(toml::from_str(&target_toml("[core.restart.targets.next]\npath='/cli/injected'\n[core.restart.targets.evil]\npath='/evil'")).unwrap()),
        ..Default::default()
    };
    let first = Config::load_strict(&options).unwrap().core.restart;
    assert_eq!(first.timeout_secs, 300);
    assert_eq!(first.targets.len(), 1);
    assert_eq!(
        first.targets["next"],
        config::RestartTargetConfig::Fixed {
            path: program("/local/core").into()
        }
    );
    std::fs::write(
        user.join("config.toml"),
        target_toml(
            "[core.restart]\ntimeout_secs=21\n[core.restart.targets.next]\npath='/updated/core'\n",
        ),
    )
    .unwrap();
    let second = Config::load_restart_settings(&user).unwrap();
    assert!(second.target("current").unwrap().is_none());
    assert_eq!(
        second.target("next").unwrap().unwrap(),
        &config::RestartTargetConfig::Fixed {
            path: program("/updated/core").into()
        }
    );
    assert!(second.target("missing").is_err());
    assert_eq!(first.timeout_secs, 300);
    assert_eq!(second.timeout_secs, 21);
    assert_ne!(first.targets, second.targets);
}
#[test]
fn restart_config_enforces_bounds_and_reserved_current() {
    use config::{RestartConfig, RestartTargetConfig, validate_restart_target_id};
    for id in ["", "../next", "next.path", "日本語", &"a".repeat(65)] {
        assert!(validate_restart_target_id(id).is_err());
    }
    validate_restart_target_id(&"a".repeat(64)).unwrap();
    let mut config = RestartConfig::default();
    for seconds in [0, 3601] {
        config.timeout_secs = seconds;
        assert!(config.validate().is_err());
    }
    for seconds in [1, 3600] {
        config.timeout_secs = seconds;
        config.validate().unwrap();
    }
    for path in [
        "relative",
        &program("/has\0nul"),
        &program(&format!("/{}", "a".repeat(4096))),
    ] {
        config.targets.insert(
            "next".into(),
            RestartTargetConfig::Fixed { path: path.into() },
        );
        assert!(config.validate().is_err());
    }
    config.targets.clear();
    config.targets.insert(
        "current".into(),
        RestartTargetConfig::Fixed {
            path: program("/absolute").into(),
        },
    );
    assert!(config.validate().is_err());
    config.targets.clear();
    for n in 0..32 {
        config.targets.insert(
            format!("t{n}"),
            RestartTargetConfig::Fixed {
                path: program("/absolute").into(),
            },
        );
    }
    config.validate().unwrap();
    config.targets.insert(
        "extra".into(),
        RestartTargetConfig::Fixed {
            path: program("/absolute").into(),
        },
    );
    assert!(config.validate().is_err());
}
#[test]
fn settings_save_guard_rejects_add_delete_change_but_preserves_omitted_patch() {
    use config::{RestartTargetConfig, reject_restart_target_changes};
    let mut current = Config::default();
    current.core.restart.targets.insert(
        "next".into(),
        RestartTargetConfig::Fixed {
            path: program("/original").into(),
        },
    );
    let mut patch_candidate = current.clone();
    patch_candidate.core.idle_grace_secs += 1;
    reject_restart_target_changes(&current, &patch_candidate).unwrap();
    assert!(reject_restart_target_changes(&current, &Config::default()).is_err());
    for id in ["next", "extra"] {
        let mut candidate = current.clone();
        candidate.core.restart.targets.insert(
            id.into(),
            RestartTargetConfig::Fixed {
                path: program("/changed").into(),
            },
        );
        assert!(reject_restart_target_changes(&current, &candidate).is_err());
    }
}

#[test]
fn restart_resolver_config_requires_exactly_one_complete_selection() {
    let dir = tempfile::tempdir().unwrap();
    let load = |body: &str| {
        std::fs::write(
            dir.path().join("config.toml"),
            target_toml(&format!("[core.restart.targets.next]\n{body}")),
        )
        .unwrap();
        Config::load_restart_settings(dir.path())
    };
    let command =
        "argv=['/nix/bin/nix','build']\nresult_suffix='bin/evorch-core'\nresolve_timeout_secs=1\n";
    for body in [
        "",
        "argv=['/bin/tool']",
        "path='/bin/evorch-core'\nresolve_timeout_secs=1",
        &format!("{command}path='/bin/evorch-core'"),
        &format!("{command}unexpected=true"),
    ] {
        assert!(load(body).is_err(), "{body:?}");
    }
    assert!(load("path='/bin/evorch-core'").is_ok());
    let settings = load(command).unwrap();
    assert_eq!(settings.timeout_secs, 300);
    assert!(matches!(
        settings.target("next").unwrap(),
        Some(config::RestartTargetConfig::Command {
            resolve_timeout_secs: 1,
            ..
        })
    ));
}

#[test]
fn restart_resolver_config_checks_exact_argument_suffix_and_budget_bounds() {
    let validate = |argv: Vec<String>, suffix: &str, seconds| {
        let mut settings = config::RestartConfig::default();
        settings.targets.insert(
            "next".into(),
            config::RestartTargetConfig::Command {
                argv,
                result_suffix: suffix.into(),
                resolve_timeout_secs: seconds,
            },
        );
        settings.validate()
    };
    let argv = || vec![program("/bin/tool")];
    let suffix = "bin/evorch-core";
    for seconds in [0, 3601] {
        assert!(validate(argv(), suffix, seconds).is_err());
    }
    for seconds in [1, 3600] {
        assert!(validate(argv(), suffix, seconds).is_ok());
    }
    for bad in [
        "",
        "/",
        "/bin/core",
        "bin/../core",
        "./core",
        "bin//core",
        "bin/",
        "bin/\tcore",
    ] {
        assert!(validate(argv(), bad, 1).is_err(), "{bad:?}");
    }
    #[cfg(windows)]
    {
        assert!(validate(argv(), r"bin\core.exe", 1).is_ok());
        for bad in [r"bin\.\core", r"bin\\core", r"bin\file:core", r"..\core"] {
            assert!(validate(argv(), bad, 1).is_err(), "{bad}");
        }
    }
    for bad in [
        vec![],
        vec!["nix".into()],
        vec![program("/nix"), "a\0b".into()],
        vec![program("/nix"), "a\u{85}b".into()],
    ] {
        assert!(validate(bad, suffix, 1).is_err());
    }
    let mut max = argv();
    max.resize(64, String::new());
    assert!(validate(max.clone(), suffix, 1).is_ok());
    max.push(String::new());
    assert!(validate(max, suffix, 1).is_err());
    let mut max = argv();
    max.push("x".repeat(16384 - max[0].len()));
    assert!(validate(max.clone(), suffix, 1).is_ok());
    max[1].push('x');
    assert!(validate(max, suffix, 1).is_err());
}

#[test]
fn retired_team_section_is_an_unknown_root_key() {
    let doc = "[team]\nenabled = true\nmax_workers = 3\n";
    assert!(toml::from_str::<config::Config>(doc).is_err());
    let root = tempfile::tempdir().unwrap();
    let user_dir = root.path().join("user");
    std::fs::create_dir(&user_dir).unwrap();
    std::fs::write(user_dir.join("config.toml"), doc).unwrap();
    let options = config::LoadOptions {
        user_config_dir: Some(user_dir),
        project_dir: Some(root.path().into()),
        read_env: false,
        ..Default::default()
    };
    assert!(config::Config::load(&options).is_ok());
    assert!(
        config::Config::load_strict(&options)
            .unwrap_err()
            .to_string()
            .contains("team")
    );
}

#[test]
fn an_update_target_is_a_third_shape_with_its_own_required_keys() {
    let dir = tempfile::tempdir().unwrap();
    let load = |body: &str| {
        std::fs::write(
            dir.path().join("config.toml"),
            target_toml(&format!("[core.restart.targets.nix]\n{body}")),
        )
        .unwrap();
        Config::load_restart_settings(dir.path())
    };
    let update = "argv=['/nix/bin/nix','build','--out-link','{out_link}']\ngui_suffix='bin/gui'\ncore_suffix='libexec/core'\nresolve_timeout_secs=3600\n";
    for body in [
        "gui_suffix='bin/gui'\ncore_suffix='libexec/core'\nresolve_timeout_secs=1",
        "argv=['/bin/tool']\ngui_suffix='bin/gui'\nresolve_timeout_secs=1",
        &format!("{update}result_suffix='bin/core'"),
        &format!("{update}path='/bin/core'"),
        &format!("{update}unexpected=true"),
        &update.replace("3600", "3601"),
        &update.replace("bin/gui", "../gui"),
        &update.replace("libexec/core", "/abs/core"),
        &update.replace("'--out-link','{out_link}'", "'{out_link}','{out_link}'"),
    ] {
        assert!(load(body).is_err(), "{body:?}");
    }
    let settings = load(update).unwrap();
    assert_eq!(settings.update_hold_secs, 300);
    assert!(matches!(
        settings.target("nix").unwrap(),
        Some(config::RestartTargetConfig::Update {
            resolve_timeout_secs: 3600,
            ..
        })
    ));
    // A placeholder is optional, and the literal text inside a longer argument is not one.
    assert!(load(&update.replace(",'--out-link','{out_link}'", "")).is_ok());
    assert!(load(&update.replace("'{out_link}'", "'--out-link={out_link}'")).is_ok());
}

#[test]
fn the_update_hold_is_bounded_and_known_to_the_strict_loader() {
    let dir = tempfile::tempdir().unwrap();
    let load = |body: &str| {
        std::fs::write(dir.path().join("config.toml"), body).unwrap();
        Config::load_restart_settings(dir.path())
    };
    assert_eq!(load("").unwrap().update_hold_secs, 300);
    assert_eq!(
        load("[core.restart]\nupdate_hold_secs = 1\n")
            .unwrap()
            .update_hold_secs,
        1
    );
    assert_eq!(
        load("[core.restart]\nupdate_hold_secs = 3600\n")
            .unwrap()
            .update_hold_secs,
        3600
    );
    for hold in [0, 3601] {
        assert!(load(&format!("[core.restart]\nupdate_hold_secs = {hold}\n")).is_err());
    }
    let opts = LoadOptions {
        user_config_dir: Some(dir.path().into()),
        project_dir: Some(dir.path().join("project")),
        read_env: false,
        ..Default::default()
    };
    std::fs::write(
        dir.path().join("config.toml"),
        target_toml("[core.restart]\nupdate_hold_secs = 42\n[core.restart.targets.nix]\nargv=['/bin/nix']\ngui_suffix='a'\ncore_suffix='b'\nresolve_timeout_secs=1\n"),
    )
    .unwrap();
    let strict = Config::load_strict(&opts).unwrap();
    assert_eq!(strict.core.restart.update_hold_secs, 42);
    assert_eq!(strict.core.restart.targets.len(), 1);
    std::fs::write(
        dir.path().join("config.toml"),
        "[core.restart]\nupdate_hold_sec = 42\n",
    )
    .unwrap();
    assert!(Config::load_strict(&opts).is_err());
}
