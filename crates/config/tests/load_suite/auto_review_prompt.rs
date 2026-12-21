//! `sandbox.auto_review_prompt` is read from the main user file only, and the load records which
//! file the text came from.

use std::path::Path;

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

fn prompt(config: &Config) -> Option<&str> {
    config.sandbox.auto_review_prompt.as_deref()
}

#[test]
fn main_file_value_is_read_by_strict_and_tolerant_loads() {
    let user = tempfile::tempdir().unwrap();
    write(
        &user.path().join("config.toml"),
        "[sandbox]\nauto_review_prompt = \"Be careful.\"\n",
    );
    let strict = Config::load_strict(&options(user.path())).unwrap();
    let tolerant = Config::load(&options(user.path())).unwrap();
    assert_eq!(prompt(&strict), Some("Be careful."));
    assert_eq!(prompt(&tolerant), Some("Be careful."));
}

#[test]
fn an_included_file_cannot_set_or_override_the_value() {
    let user = tempfile::tempdir().unwrap();
    write(
        &user.path().join("extra.toml"),
        "[sandbox]\nauto_review_prompt = \"from include\"\n",
    );
    write(
        &user.path().join("config.toml"),
        "include = [\"extra.toml\"]\n",
    );
    let only_include = Config::load_strict(&options(user.path())).unwrap();
    assert_eq!(prompt(&only_include), None);
    assert!(only_include.auto_review_prompt_source.is_none());

    write(
        &user.path().join("config.toml"),
        "include = [\"extra.toml\"]\n[sandbox]\nauto_review_prompt = \"from main\"\n",
    );
    let both = Config::load_strict(&options(user.path())).unwrap();
    assert_eq!(prompt(&both), Some("from main"));
}

#[test]
fn environment_values_are_ignored() {
    let user = tempfile::tempdir().unwrap();
    write(&user.path().join("config.toml"), "version = 3\n");
    let opts = LoadOptions {
        read_env: true,
        env: Some(
            [(
                "EVORCH_SANDBOX__AUTO_REVIEW_PROMPT".to_owned(),
                "from env".to_owned(),
            )]
            .into(),
        ),
        ..options(user.path())
    };
    assert_eq!(prompt(&Config::load_strict(&opts).unwrap()), None);

    write(
        &user.path().join("config.toml"),
        "[sandbox]\nauto_review_prompt = \"from main\"\n",
    );
    assert_eq!(
        prompt(&Config::load_strict(&opts).unwrap()),
        Some("from main")
    );
}

#[test]
fn command_line_values_are_ignored() {
    let user = tempfile::tempdir().unwrap();
    write(
        &user.path().join("config.toml"),
        "[sandbox]\nauto_review_prompt = \"from main\"\n",
    );
    let opts = LoadOptions {
        cli_overrides: Some(
            toml::from_str("[sandbox]\nauto_review_prompt = \"from cli\"\n").unwrap(),
        ),
        ..options(user.path())
    };
    assert_eq!(
        prompt(&Config::load_strict(&opts).unwrap()),
        Some("from main")
    );

    write(&user.path().join("config.toml"), "version = 3\n");
    assert_eq!(prompt(&Config::load_strict(&opts).unwrap()), None);
}

#[test]
fn project_values_are_ignored() {
    let user = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    write(&user.path().join("config.toml"), "version = 3\n");
    write(
        &project
            .path()
            .join(config::PROJECT_CONFIG_DIR)
            .join("config.toml"),
        "[sandbox]\nauto_review_prompt = \"from project\"\n",
    );
    let opts = LoadOptions {
        project_dir: Some(project.path().to_path_buf()),
        ..options(user.path())
    };
    let loaded = Config::load(&opts).unwrap();
    assert_eq!(prompt(&loaded), None);
    assert!(loaded.auto_review_prompt_source.is_none());
}

#[test]
fn a_value_that_is_not_text_is_an_error() {
    let user = tempfile::tempdir().unwrap();
    write(
        &user.path().join("config.toml"),
        "[sandbox]\nauto_review_prompt = 7\n",
    );
    assert!(Config::load_strict(&options(user.path())).is_err());
}

#[test]
fn saving_sandbox_settings_keeps_the_destination_value() {
    let user = tempfile::tempdir().unwrap();
    let path = user.path().join("config.toml");
    write(&path, "[sandbox]\nauto_review_prompt = \"keep me\"\n");
    save_sandbox(
        &path,
        config::SandboxConfig {
            web_tools_enabled: false,
            ..Default::default()
        },
    )
    .unwrap();
    let loaded = Config::load_strict(&options(user.path())).unwrap();
    assert_eq!(prompt(&loaded), Some("keep me"));
    assert!(!loaded.sandbox.web_tools_enabled);
}

#[cfg(any(unix, windows))]
mod source {
    use super::*;

    const TEXT: &str = "[sandbox]\nauto_review_prompt = \"guidance\"\n";

    #[cfg(windows)]
    #[test]
    fn windows_tracks_the_actual_file_and_releases_it_for_settings_saves() {
        let user = tempfile::tempdir().unwrap();
        let root = user.path().canonicalize().unwrap();
        let path = root.join("config.toml");
        write(&path, TEXT);
        let load = || Config::load_strict(&options(&root)).unwrap();
        let identity = load().auto_review_prompt_source.expect("recorded");
        assert!(identity.still_holds());
        assert_eq!(identity.real, path.canonicalize().unwrap());
        write(&path, &format!("{TEXT}# edit\n"));
        assert!(!identity.still_holds());
        let before = load().auto_review_prompt_source.unwrap();
        save_sandbox(
            &path,
            config::SandboxConfig {
                web_tools_enabled: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!before.still_holds());
        let loaded = load();
        assert_eq!(prompt(&loaded), Some("guidance"));
        assert!(!loaded.sandbox.web_tools_enabled);
        let current = loaded.auto_review_prompt_source.unwrap();
        assert!(current.still_holds());
        std::fs::rename(&path, path.with_extension("old")).unwrap();
        write(&path, TEXT);
        assert!(!current.still_holds());
    }

    #[cfg(windows)]
    #[test]
    fn windows_loads_settings_but_cannot_bind_an_ambiguous_or_writable_file() {
        let user = tempfile::tempdir().unwrap();
        let root = user.path().canonicalize().unwrap();
        let path = root.join("config.toml");
        write(&path, TEXT);
        let load = || Config::load_strict(&options(&root)).unwrap();
        let initial = load().auto_review_prompt_source.unwrap();
        let alias = root.join("second.toml");
        std::fs::hard_link(&path, &alias).unwrap();
        assert!(!initial.still_holds());
        let linked = load();
        assert_eq!(prompt(&linked), Some("guidance"));
        assert!(linked.auto_review_prompt_source.is_none());

        std::fs::remove_file(alias).unwrap();
        assert!(load().auto_review_prompt_source.is_some());
        let writer = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let busy = load();
        assert_eq!(prompt(&busy), Some("guidance"));
        assert!(busy.auto_review_prompt_source.is_none());
        drop(writer);
        assert!(load().auto_review_prompt_source.is_some());
        write(&root.join("config.toml:alternate"), "stream");
        assert!(load().auto_review_prompt_source.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_disk_read_records_the_real_path() {
        let user = tempfile::tempdir().unwrap();
        let real = user.path().join("real.toml");
        write(&real, TEXT);
        let link = user.path().join("config.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let loaded = Config::load_strict(&options(user.path())).unwrap();
        let identity = loaded.auto_review_prompt_source.expect("recorded");
        assert_eq!(identity.path, link);
        assert_eq!(identity.real, real.canonicalize().unwrap());
        assert!(identity.still_holds());
    }

    #[test]
    fn no_value_means_no_record() {
        let user = tempfile::tempdir().unwrap();
        write(&user.path().join("config.toml"), "version = 3\n");
        let loaded = Config::load_strict(&options(user.path())).unwrap();
        assert!(loaded.auto_review_prompt_source.is_none());
    }

    #[test]
    fn overrides_replacements_and_standalone_text_record_nothing() {
        let user = tempfile::tempdir().unwrap();
        let path = user.path().join("config.toml");
        write(&path, "version = 3\n");

        let mut opts = options(user.path());
        opts.file_overrides
            .insert(path.clone(), toml::from_str(TEXT).unwrap());
        let overridden = Config::load_strict(&opts).unwrap();
        assert_eq!(prompt(&overridden), Some("guidance"));
        assert!(overridden.auto_review_prompt_source.is_none());

        let replaced =
            Config::load_strict_with_file_text(&options(user.path()), &path, TEXT).unwrap();
        assert_eq!(prompt(&replaced), Some("guidance"));
        assert!(replaced.auto_review_prompt_source.is_none());

        let standalone = Config::load_standalone_text(TEXT).unwrap();
        assert_eq!(prompt(&standalone), Some("guidance"));
        assert!(standalone.auto_review_prompt_source.is_none());
    }
}
