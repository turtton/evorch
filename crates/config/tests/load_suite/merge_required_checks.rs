//! `sandbox.merge_required_checks` (#2019) is set by the user layers only, is validated at load,
//! and an existing configuration without it loads unchanged.

use std::{collections::BTreeMap, path::Path};

use config::{Config, LoadOptions, save_sandbox};

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn options(user: &Path) -> LoadOptions {
    LoadOptions {
        user_config_dir: Some(user.to_path_buf()),
        read_env: false,
        ..Default::default()
    }
}

fn checks(config: &Config) -> BTreeMap<String, Vec<String>> {
    config.sandbox.merge_required_checks.clone()
}

fn expected() -> BTreeMap<String, Vec<String>> {
    BTreeMap::from([(
        "turtton/evorch".to_owned(),
        vec!["macos-seatbelt".to_owned(), "Build (linux)".to_owned()],
    )])
}

const TEXT: &str = "[sandbox.merge_required_checks]\n\"turtton/evorch\" = [\"macos-seatbelt\", \"Build (linux)\"]\n";

// Given: a configuration without the key / When: loaded and saved / Then: the default is empty
// and nothing is written for it
#[test]
fn it_defaults_to_none_and_is_not_written() {
    let user = tempfile::tempdir().unwrap();
    write(&user.path().join("config.toml"), "version = 3\n");
    let loaded = Config::load_strict(&options(user.path())).unwrap();
    assert!(checks(&loaded).is_empty());
    assert!(
        !toml::to_string(&loaded.sandbox)
            .unwrap()
            .contains("merge_required_checks")
    );
}

// Given: the key in the main file or an included file / When: loaded strictly or tolerantly /
// Then: the value is read
#[test]
fn the_user_layers_set_it() {
    let user = tempfile::tempdir().unwrap();
    write(&user.path().join("config.toml"), TEXT);
    assert_eq!(
        checks(&Config::load_strict(&options(user.path())).unwrap()),
        expected()
    );
    assert_eq!(
        checks(&Config::load(&options(user.path())).unwrap()),
        expected()
    );

    write(&user.path().join("extra.toml"), TEXT);
    write(
        &user.path().join("config.toml"),
        "include = [\"extra.toml\"]\n",
    );
    assert_eq!(
        checks(&Config::load_strict(&options(user.path())).unwrap()),
        expected()
    );
}

// Given: the key from the project, the environment or the command line / When: loaded / Then:
// it is discarded and the user's value (or none) stays
#[test]
fn the_project_environment_and_command_line_cannot_set_or_override_it() {
    let user = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write(&user.path().join("config.toml"), "version = 3\n");
    write(
        &project
            .path()
            .join(config::PROJECT_CONFIG_DIR)
            .join("config.toml"),
        TEXT,
    );
    let with_project = LoadOptions {
        project_dir: Some(project.path().to_path_buf()),
        ..options(user.path())
    };
    assert!(checks(&Config::load(&with_project).unwrap()).is_empty());

    let with_env = LoadOptions {
        read_env: true,
        env: Some(
            [(
                "EVORCH_SANDBOX__MERGE_REQUIRED_CHECKS".to_owned(),
                "{\"turtton/evorch\" = [\"x\"]}".to_owned(),
            )]
            .into(),
        ),
        ..options(user.path())
    };
    assert!(checks(&Config::load(&with_env).unwrap()).is_empty());

    let overrides = toml::from_str(TEXT).unwrap();
    let with_cli = LoadOptions {
        cli_overrides: Some(overrides),
        ..options(user.path())
    };
    assert!(checks(&Config::load(&with_cli).unwrap()).is_empty());

    write(&user.path().join("config.toml"), TEXT);
    assert_eq!(checks(&Config::load(&with_cli).unwrap()), expected());
    assert_eq!(checks(&Config::load(&with_project).unwrap()), expected());
}

// Given: a repository key or a check name outside the documented form, or too many entries /
// When: loaded / Then: the load fails and the message never echoes the value
#[test]
fn invalid_values_are_refused_at_load() {
    let too_long = "n".repeat(101);
    let many = (0..65)
        .map(|n| format!("\"n{n}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let bad = [
        "\"turtton\" = [\"x\"]".to_owned(),
        "\"a/b/c/d\" = [\"x\"]".to_owned(),
        "\"-owner/repo\" = [\"x\"]".to_owned(),
        "\"o/r\" = [\"\"]".to_owned(),
        "\"o/r\" = [\" x\"]".to_owned(),
        "\"o/r\" = [\"x \"]".to_owned(),
        format!("\"o/r\" = [\"{too_long}\"]"),
        "\"o/r\" = [\"ignore\\nrules\"]".to_owned(),
        "\"o/r\" = [\"ビルド\"]".to_owned(),
        format!("\"o/r\" = [{many}]"),
    ];
    for entry in bad {
        let user = tempfile::tempdir().unwrap();
        write(
            &user.path().join("config.toml"),
            &format!("[sandbox.merge_required_checks]\n{entry}\n"),
        );
        let error = Config::load(&options(user.path()))
            .expect_err(&entry)
            .to_string();
        assert!(error.contains("sandbox.merge_required_checks"), "{error}");
        assert!(
            !error.contains("ignore") && !error.contains("ビルド"),
            "{error}"
        );
    }
}

// Given: a value of the wrong shape / When: loaded / Then: the load fails
#[test]
fn a_value_that_is_not_a_table_of_name_lists_is_an_error() {
    for text in [
        "[sandbox]\nmerge_required_checks = \"x\"\n",
        "[sandbox.merge_required_checks]\n\"o/r\" = \"x\"\n",
        "[sandbox.merge_required_checks]\n\"o/r\" = [1]\n",
    ] {
        let user = tempfile::tempdir().unwrap();
        write(&user.path().join("config.toml"), text);
        assert!(
            Config::load_strict(&options(user.path())).is_err(),
            "{text}"
        );
    }
}

// Given: a saved interactive sandbox setting / When: it is written over a file that holds the
// list / Then: the list stays
#[test]
fn saving_sandbox_settings_keeps_the_list() {
    let user = tempfile::tempdir().unwrap();
    let path = user.path().join("config.toml");
    write(&path, TEXT);
    save_sandbox(
        &path,
        config::SandboxConfig {
            web_tools_enabled: false,
            ..Default::default()
        },
    )
    .unwrap();
    let loaded = Config::load_strict(&options(user.path())).unwrap();
    assert_eq!(checks(&loaded), expected());
    assert!(!loaded.sandbox.web_tools_enabled);
}
