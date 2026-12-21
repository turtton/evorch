//! The user layer reads `config.toml` and exactly the files its root `include` list names.

use std::path::{Path, PathBuf};

use config::{Config, ConfigError, LoadOptions};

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

fn retention(user: &Path) -> u32 {
    Config::load_strict(&options(user))
        .unwrap()
        .metrics
        .retention_days
}

fn days(value: u32) -> String {
    format!("[metrics]\nretention_days = {value}\n")
}

fn main_with(user: &Path, include: &str, rest: &str) {
    write(
        &user.join("config.toml"),
        &format!("include = {include}\n{rest}"),
    );
}

fn error_text(result: Result<Config, ConfigError>) -> String {
    result.expect_err("the load must fail").to_string()
}

#[test]
fn later_list_entries_win_and_a_glob_expands_in_path_order() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    main_with(user, r#"["b.toml", "a.toml"]"#, &days(1));
    write(&user.join("a.toml"), &days(3));
    write(&user.join("b.toml"), &days(2));
    assert_eq!(retention(user), 3, "a.toml is listed after b.toml");

    main_with(user, r#"["a.toml", "g/*.toml"]"#, &days(1));
    // Created in the opposite order of the path order.
    write(&user.join("g/20.toml"), &days(20));
    write(&user.join("g/10.toml"), &days(10));
    assert_eq!(retention(user), 20, "the glob is read as 10.toml, 20.toml");
}

#[test]
fn include_sits_between_the_main_file_and_the_project_environment_and_cli_layers() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user");
    let project = dir.path().join("project");
    main_with(
        &user,
        r#"["inc.toml"]"#,
        "[diagnostics]\nlog_level = \"warn\"\n",
    );
    write(
        &user.join("inc.toml"),
        "[diagnostics]\nlog_level = \"debug\"\n[metrics]\nretention_days = 5\n",
    );
    write(
        &project.join(".agents/evorch/config.toml"),
        "role_profile = \"p\"\n[role_profiles.p.agents.worker]\n",
    );
    let mut opts = options(&user);
    opts.project_dir = Some(project);
    let loaded = Config::load(&opts).unwrap();
    assert_eq!(loaded.diagnostics.log_level, "debug", "include beats main");
    assert_eq!(loaded.metrics.retention_days, 5);
    assert_eq!(
        loaded.role_profile.as_deref(),
        Some("p"),
        "project is above"
    );

    opts.read_env = true;
    opts.env = Some([("EVORCH_METRICS__RETENTION_DAYS".to_owned(), "6".to_owned())].into());
    assert_eq!(Config::load(&opts).unwrap().metrics.retention_days, 6);
    opts.cli_overrides = Some(toml::from_str("[metrics]\nretention_days = 7\n").unwrap());
    assert_eq!(Config::load(&opts).unwrap().metrics.retention_days, 7);
}

#[test]
fn tables_merge_recursively_and_arrays_and_scalars_are_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    main_with(
        user,
        r#"["inc.toml"]"#,
        "[metrics]\nenabled = false\nretention_days = 9\n\
         [routing.routes]\nr = [{ profile = 'p' }]\n\
         [agents.worker]\nmodels = [{ route = 'r' }, { route = 'r' }]\n",
    );
    write(
        &user.join("inc.toml"),
        "[metrics]\nretention_days = 7\n[agents.worker]\nmodels = [{ route = 'r' }]\n",
    );
    let loaded = Config::load(&options(user)).unwrap();
    assert!(
        !loaded.metrics.enabled,
        "a key only the main file has stays"
    );
    assert_eq!(loaded.metrics.retention_days, 7);
    assert_eq!(
        loaded.agents.worker.base.models.len(),
        1,
        "a list is replaced as a whole"
    );
}

#[test]
fn a_file_named_twice_or_through_a_symlink_is_read_once_at_its_first_position() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    write(&user.join("a.toml"), &days(2));
    write(&user.join("b.toml"), &days(3));
    main_with(user, r#"["a.toml", "b.toml", "a.toml"]"#, "");
    assert_eq!(retention(user), 3, "the last `a.toml` does not win again");

    main_with(user, r#"["a.toml", "b.toml", "*.toml"]"#, "");
    assert_eq!(
        retention(user),
        3,
        "a glob does not repeat files already read"
    );

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(user.join("a.toml"), user.join("alias.toml")).unwrap();
        main_with(user, r#"["a.toml", "b.toml", "alias.toml"]"#, "");
        assert_eq!(
            retention(user),
            3,
            "an alias of a file read earlier is skipped"
        );
        main_with(user, r#"["alias.toml"]"#, "");
        assert_eq!(retention(user), 2, "a symlink to a regular file is a file");
    }
}

#[test]
fn the_main_file_itself_and_nested_includes_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    main_with(user, r#"["config.toml"]"#, "");
    assert!(error_text(Config::load(&options(user))).contains("main file itself"));
    main_with(user, r#"["./config.toml"]"#, "");
    assert!(error_text(Config::load(&options(user))).contains("main file itself"));

    // A glob that happens to match the main file does not read it twice.
    write(&user.join("a.toml"), &days(4));
    main_with(user, r#"["*.toml"]"#, "");
    assert_eq!(retention(user), 4);

    for nested in ["include = []\n", "include = [\"x.toml\"]\n"] {
        write(&user.join("inc.toml"), nested);
        main_with(user, r#"["inc.toml"]"#, "");
        let message = error_text(Config::load(&options(user)));
        assert!(message.contains("included file"), "{message}");
    }
}

#[test]
fn a_mutual_reference_cannot_recurse() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    write(&user.join("a.toml"), "include = [\"b.toml\"]\n");
    write(&user.join("b.toml"), "include = [\"a.toml\"]\n");
    main_with(user, r#"["a.toml"]"#, "");
    assert!(error_text(Config::load(&options(user))).contains("included file"));
}

#[test]
fn missing_files_are_skipped_and_everything_else_unreadable_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    write(&user.join("ok.toml"), &days(4));
    main_with(user, r#"["gone.toml", "none/*.toml", "ok.toml"]"#, "");
    assert_eq!(
        retention(user),
        4,
        "a missing direct file and an empty glob are fine"
    );

    std::fs::create_dir(user.join("dir.toml")).unwrap();
    main_with(user, r#"["dir.toml"]"#, "");
    assert!(error_text(Config::load(&options(user))).contains("not a regular file"));
    main_with(user, r#"["*.toml"]"#, "");
    assert!(
        Config::load(&options(user)).is_ok(),
        "a directory matched by a glob is not a file and is skipped"
    );

    write(&user.join("bad.toml"), "[invalid TOML");
    main_with(user, r#"["bad.toml"]"#, "");
    assert!(matches!(
        Config::load(&options(user)),
        Err(ConfigError::IncludedParse { path, .. }) if path == user.join("bad.toml")
    ));

    write(&user.join("future.toml"), "version = 99\n");
    main_with(user, r#"["future.toml"]"#, "");
    assert!(matches!(
        Config::load(&options(user)),
        Err(ConfigError::UnsupportedVersion { found: 99, .. })
    ));
}

#[test]
fn a_malformed_list_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    for include in [
        "\"a.toml\"",
        "[1]",
        "[\"\"]",
        "[\"  \"]",
        "[\"a/**/b.toml\"]",
        "[\"*/x.toml\"]",
        "[\"x[12].toml\"]",
        "[\"{a,b}.toml\"]",
        "[\"~bob/x.toml\"]",
        "[\"sub/\"]",
    ] {
        main_with(user, include, "");
        let message = error_text(Config::load(&options(user)));
        assert!(message.contains("include"), "{include}: {message}");
    }
}

#[test]
fn paths_are_relative_to_the_main_file_and_absolute_paths_work() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user");
    let shared = dir.path().join("shared");
    write(&shared.join("abs.toml"), &days(8));
    write(&user.join("../shared/rel.toml"), &days(9));
    main_with(
        &user,
        &format!(
            r#"["../shared/rel.toml", "{}"]"#,
            shared.join("abs.toml").display()
        ),
        "",
    );
    assert_eq!(
        retention(&user),
        8,
        "both forms resolve; the absolute one is last"
    );
    main_with(
        &user,
        &format!(
            r#"["{}", "../shared/rel.toml"]"#,
            shared.join("abs.toml").display()
        ),
        "",
    );
    assert_eq!(retention(&user), 9);
}

#[test]
fn the_list_is_not_part_of_the_effective_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    write(&user.join("a.toml"), &days(4));
    main_with(user, r#"["a.toml"]"#, "");
    let loaded = Config::load_strict(&options(user)).unwrap();
    let value = toml::Value::try_from(&loaded).unwrap();
    assert!(value.get("include").is_none());
    assert!(!serde_json::to_string(&loaded).unwrap().contains("a.toml"));
}

#[test]
fn only_the_user_main_file_has_an_include_list() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user");
    let project = dir.path().join("project");
    let planted = dir.path().join("planted.toml");
    // An unreadable target proves that the project's list is never opened.
    write(&planted, "[invalid TOML");
    write(
        &project.join(".agents/evorch/config.toml"),
        &format!(
            "include = [\"{}\"]\nrole_profile = \"p\"\n[sandbox]\ncpu_limit = 2\n",
            planted.display()
        ),
    );
    write(
        &user.join("config.toml"),
        "[role_profiles.p.agents.worker]\n",
    );
    let mut opts = options(&user);
    opts.project_dir = Some(project.clone());
    for loaded in [
        Config::load(&opts).unwrap(),
        Config::load_strict(&opts).unwrap(),
    ] {
        assert_eq!(loaded.role_profile.as_deref(), Some("p"));
    }
    assert_eq!(
        config::project_cpu_limit(&project).unwrap().unwrap().get(),
        2
    );

    // Neither the CLI nor the environment can add a file.
    let mut opts = options(&user);
    opts.cli_overrides =
        Some(toml::from_str(&format!("include = [\"{}\"]\n", planted.display())).unwrap());
    assert!(
        Config::load(&opts).is_ok(),
        "tolerant load drops the unknown key"
    );
    assert!(error_text(Config::load_strict(&opts)).contains("include"));
    opts.cli_overrides = None;
    opts.read_env = true;
    opts.env = Some(
        [(
            "EVORCH_INCLUDE".to_owned(),
            format!("[\"{}\"]", planted.display()),
        )]
        .into(),
    );
    assert!(Config::load(&opts).is_ok());
}

#[test]
fn a_config_d_that_the_list_does_not_name_is_never_read() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    write(&user.join("config.toml"), &days(1));
    write(&user.join("config.d/10-broken.toml"), "[invalid TOML");
    for load in [Config::load, Config::load_strict] {
        assert_eq!(load(&options(user)).unwrap().metrics.retention_days, 1);
    }
    // Naming the very same file reads it.
    main_with(user, r#"["config.d/*.toml"]"#, &days(1));
    assert!(matches!(
        Config::load(&options(user)),
        Err(ConfigError::IncludedParse { .. })
    ));
}

const ROUTE_USER: &str = "[agents.worker]\nmodels = [{ route = 'pool' }]\n";

#[test]
fn a_failure_that_follows_an_unread_config_d_says_how_to_read_it() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    write(&user.join("config.toml"), ROUTE_USER);
    write(
        &user.join("config.d/10-routes.toml"),
        "[routing.routes]\npool = [{ profile = 'p' }]\n",
    );
    let message = error_text(Config::load_strict(&options(user)));
    assert!(
        message.contains("pool"),
        "the original reason stays: {message}"
    );
    assert!(
        message.contains("no longer read automatically"),
        "{message}"
    );
    assert!(
        message.contains("include = [\"config.d/*.toml\"]"),
        "{message}"
    );

    // The same file, named: the load works.
    write(
        &user.join("config.toml"),
        &format!("include = [\"config.d/*.toml\"]\n{ROUTE_USER}"),
    );
    assert!(Config::load_strict(&options(user)).is_ok());

    // A failure of a configuration that names every file carries no such guidance.
    write(
        &user.join("config.d/10-routes.toml"),
        "[routing.routes]\nother = [{ profile = 'p' }]\n",
    );
    let message = error_text(Config::load_strict(&options(user)));
    assert!(!message.contains("pool"), "{message}");
    assert!(message.contains("agents.worker"), "{message}");
    assert!(!message.contains("no longer read"), "{message}");
}

#[test]
fn a_partly_named_config_d_still_reports_what_is_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    write(&user.join("config.d/a.toml"), &days(2));
    write(&user.join("config.d/b.toml"), &days(3));
    main_with(user, r#"["config.d/a.toml"]"#, "");
    let report = config::inspect_includes(&options(user), None).unwrap();
    assert_eq!(report.files, [user.join("config.d/a.toml")]);
    assert_eq!(report.legacy_unlisted, [user.join("config.d/b.toml")]);
    assert!(report.missing.is_empty());

    main_with(
        user,
        r#"["config.d/a.toml", "config.d/b.toml", "gone.toml"]"#,
        "",
    );
    let report = config::inspect_includes(&options(user), None).unwrap();
    assert!(report.legacy_unlisted.is_empty(), "everything is named");
    assert_eq!(report.missing, [user.join("gone.toml")]);
}

#[test]
fn standalone_text_checks_the_list_shape_and_opens_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let planted: PathBuf = dir.path().join("planted.toml");
    write(&planted, "[invalid TOML");
    let text = format!(
        "include = [\"{}\", \"/nonexistent/x.toml\", \"~/y.toml\"]\n[metrics]\nretention_days = 3\n",
        planted.display()
    );
    let loaded = Config::load_standalone_text(&text).unwrap();
    assert_eq!(loaded.metrics.retention_days, 3);
    assert!(Config::load_standalone_text("include = 1\n").is_err());
}

#[test]
fn a_candidate_text_resolves_its_own_list_not_the_one_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    write(&user.join("a.toml"), &days(2));
    write(&user.join("b.toml"), &days(3));
    main_with(user, r#"["a.toml"]"#, "");
    let opts = options(user);
    let candidate = "include = [\"b.toml\"]\n";
    let loaded =
        Config::load_unresolved_with_file_text(&opts, &user.join("config.toml"), candidate)
            .unwrap();
    assert_eq!(loaded.metrics.retention_days, 3);
    let strict =
        Config::load_strict_with_file_text(&opts, &user.join("config.toml"), candidate).unwrap();
    assert_eq!(strict.metrics.retention_days, 3);
    let report = config::inspect_includes(&opts, Some(candidate)).unwrap();
    assert_eq!(report.files, [user.join("b.toml")]);
}

#[test]
fn a_scratch_copy_resolves_relative_paths_against_the_real_directory() {
    let real = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    write(&real.path().join("inc.toml"), &days(6));
    write(&scratch.path().join("inc.toml"), &days(60));
    main_with(scratch.path(), r#"["inc.toml"]"#, "");
    let mut opts = options(scratch.path());
    opts.include_base_dir = Some(real.path().to_path_buf());
    assert_eq!(
        Config::load_strict(&opts).unwrap().metrics.retention_days,
        6
    );
    // The main file's identity is the real one, in the copy as well.
    main_with(scratch.path(), r#"["config.toml"]"#, "");
    assert!(error_text(Config::load(&opts)).contains("main file itself"));
}

#[test]
fn included_role_profiles_are_reported_with_their_file() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    write(
        &user.join("work.toml"),
        "[role_profiles.team.agents.worker]\n",
    );
    write(
        &user.join("other.toml"),
        "[role_profiles.solo.agents.worker]\n",
    );
    let main = "include = [\"work.toml\", \"other.toml\"]\n[role_profiles.mine.agents.worker]\n";
    let defining = |name| config::role_profile_defining_files(&options(user), main, name).unwrap();
    assert_eq!(defining("team"), [user.join("work.toml")]);
    assert_eq!(defining("solo"), [user.join("other.toml")]);
    assert!(
        defining("mine").is_empty(),
        "the main file's own profile is not included"
    );
}

// Given: two included files, one that adds a field of the binding `shared` and one that defines
//        another binding, and a main file with a binding of its own
// When: the files defining each binding are asked for
// Then: an included file is named for the binding it defines even in part, and the main
//       file's own binding names none
#[test]
fn included_discord_bindings_are_reported_with_their_file() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    write(
        &user.join("part.toml"),
        "[discord.bindings.shared]\nauto_reply = true\n",
    );
    write(
        &user.join("whole.toml"),
        "[discord.bindings.other]\nenabled = false\n",
    );
    let main = "include = [\"part.toml\", \"whole.toml\"]\n[discord.bindings.mine]\nenabled = false\n[discord.bindings.shared]\nenabled = false\n";
    let defining =
        |name| config::discord_binding_defining_files(&options(user), main, name).unwrap();
    assert_eq!(defining("shared"), [user.join("part.toml")]);
    assert_eq!(defining("other"), [user.join("whole.toml")]);
    assert!(defining("mine").is_empty());
    assert!(defining("absent").is_empty());
}

/// The cases the window's own keybind reader (`gui` `ui_settings`) also runs.
#[test]
fn the_shared_parity_cases_hold_for_the_core_loader() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/include_parity.toml");
    let cases: toml::Table = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    for case in cases["case"].as_array().unwrap() {
        if !cfg!(windows) && case.get("windows_only").and_then(toml::Value::as_bool) == Some(true) {
            continue;
        }
        let name = case["name"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let canonical = dir.path().canonicalize().unwrap();
        let literal = |base: &Path| {
            toml::Value::String(base.join("abs/a.toml").display().to_string()).to_string()
        };
        for (file, text) in case["files"].as_table().unwrap() {
            let text = text
                .as_str()
                .unwrap()
                .replace("{absolute}", &literal(dir.path()))
                .replace("{canonical}", &literal(&canonical));
            write(&dir.path().join(file), &text);
        }
        let loaded = Config::load(&options(&canonical));
        if case["error"].as_bool().unwrap() {
            assert!(
                !loaded
                    .expect_err(name)
                    .to_string()
                    .contains("private-value"),
                "{name}"
            );
        } else {
            let expected: std::collections::BTreeMap<String, String> =
                case["expect"].clone().try_into().unwrap();
            assert_eq!(loaded.expect(name).panel.keybinds, expected, "{name}");
        }
    }
}

const DUMMY: &str = "dummy-secret-value-42";

#[test]
fn a_failure_in_an_included_file_names_the_file_and_the_place_but_never_its_text() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    main_with(user, r#"["inc.toml"]"#, &days(1));
    let included = user.join("inc.toml");
    for (text, place) in [
        (
            format!("[metrics]\nretention_days = {DUMMY} oops\n"),
            "line 2",
        ),
        (format!("token = \"{DUMMY}\"\n= 1\n"), "line 2"),
        (format!("version = \"{DUMMY}\"\n"), "version key"),
        (format!("{DUMMY} = [\n"), "line 1"),
        (
            format!("[metrics]\nretention_days = \"{DUMMY}\"\n"),
            "metrics.retention_days",
        ),
    ] {
        write(&included, &text);
        let error = Config::load_strict(&options(user)).expect_err("the include is invalid");
        let shown = error.to_string();
        assert!(shown.contains(place), "{place}: {shown}");
        assert!(
            shown.contains("inc.toml") || place == "metrics.retention_days",
            "{shown}"
        );
        for rendered in [shown, format!("{error:?}")] {
            assert!(!rendered.contains(DUMMY), "{rendered}");
        }
    }
}

#[test]
fn the_guidance_adds_to_an_existing_list_and_never_asks_for_a_second_include_key() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    write(&user.join("config.d/a.toml"), &days(2));
    write(
        &user.join("config.d/b.toml"),
        "[routing.routes]\npool = [{ profile = 'p' }]\n",
    );
    write(
        &user.join("config.toml"),
        &format!("include = [\"config.d/a.toml\"]\n{ROUTE_USER}"),
    );
    let message = error_text(Config::load_strict(&options(user)));
    assert!(!message.contains("pool"), "{message}");
    assert!(message.contains("agents.worker"), "{message}");
    assert!(message.contains("existing include list"), "{message}");
    assert!(!message.contains("at the top of config.toml"), "{message}");
    assert!(message.contains("\"config.d/*.toml\""), "{message}");
    assert!(
        config::inspect_includes(&options(user), None)
            .unwrap()
            .list_defined
    );

    // Following the guidance (the glob joins the list) makes the load work.
    let fixed = std::fs::read_to_string(user.join("config.toml"))
        .unwrap()
        .replacen(
            "[\"config.d/a.toml\"]",
            "[\"config.d/a.toml\", \"config.d/*.toml\"]",
            1,
        );
    write(&user.join("config.toml"), &fixed);
    assert!(Config::load_strict(&options(user)).is_ok());

    // No list at all: a new line at the top is what is asked for.
    write(&user.join("config.toml"), ROUTE_USER);
    let message = error_text(Config::load_strict(&options(user)));
    assert!(message.contains("at the top of config.toml"), "{message}");
    assert!(
        !config::inspect_includes(&options(user), None)
            .unwrap()
            .list_defined
    );
}

#[derive(Clone, Default)]
struct LogBuffer(std::sync::Arc<std::sync::Mutex<String>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("log buffer lock")
            .push_str(&String::from_utf8_lossy(buf));
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = LogBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn capture_logs<T>(action: impl FnOnce() -> T) -> (T, String) {
    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_ansi(false)
        .without_time()
        .finish();
    let result = tracing::subscriber::with_default(subscriber, action);
    let logs = buffer.0.lock().expect("log buffer lock").clone();
    (result, logs)
}

/// Every text an error can show: its display, its debug form and each cause.
fn everything_shown(error: &ConfigError) -> String {
    let mut shown = format!("{error} {error:?}");
    let mut cause = std::error::Error::source(error);
    while let Some(inner) = cause {
        shown.push_str(&format!(" {inner} {inner:?}"));
        cause = inner.source();
    }
    shown
}

#[test]
fn a_failure_after_an_include_names_the_key_and_the_kind_never_the_value() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    main_with(user, r#"["inc.toml"]"#, &days(1));
    for (text, key) in [
        (
            format!("[metrics]\nretention_days = \"{DUMMY}\"\n"),
            "metrics.retention_days",
        ),
        (
            format!("[compaction.idle]\ndelay = \"{DUMMY}\"\n"),
            "compaction.idle",
        ),
        (
            format!("[agents.worker]\nmodels = [{{ route = \"{DUMMY}\" }}]\n"),
            "agents.worker",
        ),
        (format!("{DUMMY} = 1\n"), "(configuration root)"),
        (
            format!("[providers.{DUMMY}]\nbad_key = 1\n"),
            "providers.<name>",
        ),
        (
            format!("[tools.run_js]\nscopes = [\"{DUMMY}\"]\n"),
            "tools.run_js.scopes[0]",
        ),
    ] {
        write(&user.join("inc.toml"), &text);
        for strict in [true, false] {
            let loaded = if strict {
                Config::load_strict(&options(user))
            } else {
                Config::load(&options(user))
            };
            let Err(error) = loaded else {
                // A tolerant load may accept what the strict one refuses.
                assert!(!strict, "the strict load accepted {text}");
                continue;
            };
            let shown = everything_shown(&error);
            assert!(!shown.contains(DUMMY), "{key}: {shown}");
            assert!(shown.contains(key), "{key}: {shown}");
        }
    }
}

#[test]
fn a_warning_after_an_include_never_carries_the_value_of_the_included_file() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    main_with(user, r#"["inc.toml"]"#, &days(1));
    for (text, warning) in [
        (
            format!("{DUMMY}_key = 1\n"),
            "ignoring unknown config field",
        ),
        (
            format!("[agents.worker]\nmodels = [{{ route = \"{DUMMY}\" }}]\n"),
            "role chain is misconfigured",
        ),
        (
            format!("role_profile = \"{DUMMY}\"\n"),
            "unknown role profile",
        ),
        (
            format!("version = 2\n[agents.roles.planner]\nlogical_model = \"{DUMMY}\"\n"),
            "migrated an included file",
        ),
    ] {
        write(&user.join("inc.toml"), &text);
        let (loaded, logs) = capture_logs(|| Config::load(&options(user)));
        if let Err(error) = &loaded {
            assert!(!everything_shown(error).contains(DUMMY), "{error}");
        }
        assert!(logs.contains(warning), "{warning}: {logs}");
        assert!(!logs.contains(DUMMY), "{warning}: {logs}");
    }
}

#[test]
fn the_same_failure_without_an_include_keeps_its_ordinary_text() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    write(
        &user.join("config.toml"),
        "[metrics]\nretention_days = \"plain-value\"\n",
    );
    let shown = everything_shown(&Config::load_strict(&options(user)).unwrap_err());
    assert!(shown.contains("plain-value"), "{shown}");
}

#[test]
fn a_model_kind_problem_found_at_save_time_is_told_like_the_loader_tells_it() {
    const PROVIDER: &str = "dummy-provider-42";
    const MODEL: &str = "dummy-model-42";
    let provider = format!(
        "[providers.{PROVIDER}]\ntype = \"openai-codex\"\nmodels = [{{ id = \"{MODEL}\", enabled = true, kind = \"image_generation\" }}]\ndefault_model = \"{MODEL}\"\n"
    );
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path();
    let main = user.join("config.toml");
    main_with(user, r#"["inc.toml"]"#, "");
    write(&user.join("inc.toml"), &provider);
    let text = std::fs::read_to_string(&main).unwrap();
    let error = Config::load_checked_with_file_text(&options(user), &main, &text)
        .expect_err("the default model is an image model");
    let shown = everything_shown(&error);
    assert!(
        !shown.contains(PROVIDER) && !shown.contains(MODEL),
        "{shown}"
    );
    assert!(shown.contains("providers.<name>.default_model"), "{shown}");

    // The same provider in the main file itself: no included file, the ordinary text.
    let plain = tempfile::tempdir().unwrap();
    let main = plain.path().join("config.toml");
    write(&main, &provider);
    let error = Config::load_checked_with_file_text(&options(plain.path()), &main, &provider)
        .expect_err("the default model is an image model");
    assert!(everything_shown(&error).contains(PROVIDER));
}
