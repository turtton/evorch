//! `[github]` is read from the main `config.toml` only, never reaches the typed configuration,
//! and never fails a load or a save.

use std::path::Path;

use config::{
    Config, GithubClosedReason, GithubRead, GithubSettings, GithubUnobservable, LoadOptions,
    OpenAiCompatibleProviderInput, ProviderCredentialInput, ProviderTypeConfig, parse_github_text,
    read_github, read_main_text, save_openai_compatible_provider,
};

/// Relative paths are invalid on purpose in the broken form: nothing here may load it.
const VALID: &str = r#"
[github]
comments_per_hour = 2

[github.bindings.app]
enabled = true
project_root = "/work/app"
intake_thread = "intake-app"
conversation_thread = "lead-app"
repos = ["octo/app"]
ignore = ["renovate[bot]", "@me"]
"#;

const INVALID: &str = r#"
[github]
comments_per_hour = nan
surprise = true

[github.bindings]
text = "not a table"

[github.bindings.app]
project_root = "relative"
intake_thread = 7
unknown = 1
"#;

const DISCORD: &str = r#"
[discord.bindings.main]
project_root = "/work/project"
bot_user_id = "300"
intake_thread = "thread-abc12345"
credential = { type = "keyring", service = "evorch", account = "discord-main" }

[discord.bindings.main.guilds.100.channels.200]
content_disclosure_confirmed = true
"#;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn options(dir: &Path) -> LoadOptions {
    LoadOptions {
        user_config_dir: Some(dir.to_path_buf()),
        read_env: false,
        ..Default::default()
    }
}

/// The configuration of a directory whose main file is `text`, loaded every way.
fn loads(text: &str) -> (Config, Config, Config) {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("config.toml");
    write(&main, text);
    let opts = options(dir.path());
    (
        Config::load(&opts).unwrap(),
        Config::load_strict_with_file_text(&opts, &main, text).unwrap(),
        Config::load_standalone_text(text).unwrap(),
    )
}

fn observed(text: &str) -> GithubSettings {
    match parse_github_text(text) {
        GithubRead::Observed(settings) => settings,
        other @ GithubRead::Unobservable(_) => panic!("unobservable: {other:?}"),
    }
}

fn binding(name: &str, root: &str, thread: &str, repo: &str) -> String {
    format!(
        "[github.bindings.{name}]\nproject_root = \"{root}\"\nintake_thread = \"{thread}\"\nrepos = [\"{repo}\"]\n"
    )
}

#[test]
fn existing_configs_load_unchanged() {
    let missing = tempfile::tempdir().unwrap();
    let empty = tempfile::tempdir().unwrap();
    write(&empty.path().join("config.toml"), "");
    let builtin = Config::load(&options(missing.path())).unwrap();
    assert_eq!(Config::load(&options(empty.path())).unwrap(), builtin);
    assert_eq!(
        Config::load_strict(&options(empty.path())).unwrap(),
        builtin
    );

    let cases = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/include_parity.toml");
    let cases: toml::Table = toml::from_str(&std::fs::read_to_string(cases).unwrap()).unwrap();
    for case in cases["case"].as_array().unwrap() {
        if case["error"].as_bool().unwrap() {
            continue;
        }
        let name = case["name"].as_str().unwrap();
        let dir = tempfile::tempdir().unwrap();
        for (file, text) in case["files"].as_table().unwrap() {
            let text = text
                .as_str()
                .unwrap()
                .replace("{dir}", &dir.path().display().to_string());
            write(&dir.path().join(file), &text);
        }
        let before = Config::load(&options(dir.path())).expect(name);
        let main = dir.path().join("config.toml");
        let text = std::fs::read_to_string(&main).unwrap_or_default();
        write(&main, &format!("{text}\n{INVALID}"));
        assert_eq!(
            Config::load(&options(dir.path())).expect(name),
            before,
            "{name}"
        );
    }
}

#[test]
fn main_github_leaves_typed_config_unchanged() {
    let without = loads("version = 3\n");
    for section in [VALID, INVALID, "github = 1\n"] {
        let with = loads(&format!("version = 3\n{section}"));
        assert_eq!(with, without, "{section}");
    }
}

#[test]
fn included_github_ignored_in_lenient_and_strict_loads() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("config.toml");
    write(&main, "include = [\"extra.toml\"]\n");
    write(&dir.path().join("extra.toml"), "");
    let without = Config::load(&options(dir.path())).unwrap();
    for section in [VALID, INVALID] {
        write(&dir.path().join("extra.toml"), section);
        assert_eq!(Config::load(&options(dir.path())).unwrap(), without);
        assert_eq!(Config::load_strict(&options(dir.path())).unwrap(), without);
        assert_eq!(
            read_github(dir.path()),
            GithubRead::Observed(GithubSettings::default())
        );
    }
}

#[test]
fn project_layer_github_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user");
    let project = dir.path().join("project");
    write(&user.join("config.toml"), "");
    let mut opts = options(&user);
    opts.project_dir = Some(project.clone());
    let without = Config::load(&opts).unwrap();
    write(&project.join(".agents/evorch/config.toml"), VALID);
    assert_eq!(Config::load(&opts).unwrap(), without);
    assert_eq!(Config::load_strict(&opts).unwrap(), without);
    assert_eq!(
        read_github(&user),
        GithubRead::Observed(GithubSettings::default())
    );
}

fn provider() -> OpenAiCompatibleProviderInput {
    OpenAiCompatibleProviderInput {
        name: "local".into(),
        provider_type: ProviderTypeConfig::OpenAiCompatible,
        base_url: "https://example.com/v1".into(),
        credential: ProviderCredentialInput::Env {
            var: "API_KEY".into(),
        },
        models: vec![config::types::provider::ModelEntryConfig::enabled("a")],
        excluded_models: vec![],
        default_model: "a".into(),
    }
}

/// Saves a provider into a main file holding `before`, and returns the saved text.
fn saved_beside(before: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("config.toml");
    write(&main, before);
    save_openai_compatible_provider(&main, &provider()).unwrap();
    let saved = std::fs::read_to_string(&main).unwrap();
    assert!(saved.contains("[providers.local]"), "{saved}");
    saved
}

#[test]
fn typed_save_beside_github_keeps_section_verbatim() {
    for section in [VALID, INVALID] {
        let saved = saved_beside(&format!("version = 3\n{section}"));
        assert!(saved.contains(section.trim()), "{saved}");
    }
}

#[test]
fn v2_document_with_github_upgrades_and_keeps_section() {
    for section in [VALID, INVALID] {
        let saved = saved_beside(&format!("version = 2\n{section}"));
        assert!(saved.starts_with("version = 3\n"), "{saved}");
        assert!(saved.contains(section.trim()), "{saved}");
    }
}

#[test]
fn checked_standalone_text_accepts_github() {
    for section in [VALID, INVALID] {
        let text = format!("version = 3\n{section}");
        let document = text.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(
            config::save::checked_standalone_text("", &document).unwrap(),
            text
        );
    }
}

#[test]
fn github_section_parses_with_defaults() {
    let settings = observed(
        "[github.bindings.app]\nproject_root = \"/work/app\"\nrepos = [\"octo/app\", \"octo/lib.rs\"]\n",
    );
    assert_eq!(settings.comments_per_hour, 5);
    assert!(settings.designation_complete);
    assert!(settings.closed.is_empty());
    let app = &settings.bindings["app"];
    assert!(!app.enabled);
    assert_eq!(app.project_root, Path::new("/work/app"));
    assert_eq!(app.intake_thread, None);
    assert_eq!(app.conversation_thread, None);
    assert_eq!(app.repos, ["octo/app", "octo/lib.rs"]);
    assert_eq!(app.poll_interval_minutes, 5);
    assert_eq!(app.intake_wakes_per_hour, 6);
    assert!(app.ignore.is_empty() && app.blocked.is_empty());
    assert_eq!(settings.designated_threads().count(), 0);

    let full = observed(VALID);
    assert_eq!(full.comments_per_hour, 2);
    assert!(full.bindings["app"].enabled);
    assert_eq!(full.bindings["app"].ignore, ["renovate[bot]", "@me"]);
    assert_eq!(
        full.designated_threads().collect::<Vec<_>>(),
        ["intake-app"]
    );
}

#[test]
fn invalid_binding_closes_only_itself_and_keeps_intake_thread() {
    let good = binding("good", "/work/good", "intake-good", "octo/good");
    let cases = [
        (
            "surprise = 1",
            GithubClosedReason::UnknownKey("surprise".into()),
        ),
        ("enabled = 1", GithubClosedReason::InvalidValue("enabled")),
        (
            "conversation_thread = \"\"",
            GithubClosedReason::InvalidValue("conversation_thread"),
        ),
        (
            "poll_interval_minutes = 61",
            GithubClosedReason::InvalidValue("poll_interval_minutes"),
        ),
        (
            "poll_interval_minutes = 0",
            GithubClosedReason::InvalidValue("poll_interval_minutes"),
        ),
        (
            "ignore = [\"a b\"]",
            GithubClosedReason::InvalidValue("ignore"),
        ),
        (
            "blocked = \"octocat\"",
            GithubClosedReason::InvalidValue("blocked"),
        ),
    ];
    for (line, reason) in cases {
        let text = format!(
            "{good}{}{line}\n",
            binding("bad", "/work/bad", "intake-bad", "octo/bad")
        );
        let settings = observed(&text);
        assert_eq!(
            settings.bindings.keys().collect::<Vec<_>>(),
            ["good"],
            "{line}"
        );
        let bad = &settings.closed["bad"];
        assert_eq!(bad.reason, reason, "{line}");
        assert_eq!(bad.intake_thread.as_deref(), Some("intake-bad"));
        assert_eq!(bad.project_root.as_deref(), Some(Path::new("/work/bad")));
        assert!(settings.designation_complete, "{line}");
        assert_eq!(
            settings.designated_threads().collect::<Vec<_>>(),
            ["intake-good", "intake-bad"]
        );
    }
    let many = (0..21)
        .map(|index| format!("\"octo/r{index}\""))
        .collect::<Vec<_>>()
        .join(", ");
    for repos in [
        "[]",
        "[\"octo\"]",
        "[\"github.com/octo/app\"]",
        &format!("[{many}]"),
    ] {
        let settings = observed(&format!(
            "[github.bindings.bad]\nproject_root = \"/work/bad\"\nrepos = {repos}\n"
        ));
        assert_eq!(
            settings.closed["bad"].reason,
            GithubClosedReason::InvalidValue("repos"),
            "{repos}"
        );
    }
    let relative = observed("[github.bindings.bad]\nproject_root = \"app\"\nrepos = [\"o/a\"]\n");
    assert_eq!(
        relative.closed["bad"].reason,
        GithubClosedReason::InvalidValue("project_root")
    );
}

#[test]
fn invalid_github_never_fails_load_nor_closes_discord() {
    let without = loads(&format!("version = 3\n{DISCORD}"));
    assert!(!without.1.discord.bindings.is_empty());
    let conflicting = format!(
        "{}{}",
        binding("a", "/work/project", "thread-abc12345", "octo/a"),
        binding("b", "/work/project", "thread-abc12345", "octo/a")
    );
    for section in [INVALID, conflicting.as_str()] {
        let with = loads(&format!("version = 3\n{DISCORD}{section}"));
        assert_eq!(with, without, "{section}");
        assert!(with.1.discord_closed.is_empty());
    }
}

#[test]
fn conflicting_bindings_all_closed() {
    let other = binding("other", "/work/other", "intake-other", "octo/other");
    let first = binding("first", "/work/one", "intake-one", "octo/One");
    let cases = [
        (
            binding("second", "/work/one/", "intake-two", "octo/two"),
            GithubClosedReason::SharedProjectRoot,
        ),
        (
            binding("second", "/work/two", "intake-one", "octo/two"),
            GithubClosedReason::SharedIntakeThread,
        ),
        (
            binding("second", "/work/two", "intake-two", "OCTO/one"),
            GithubClosedReason::SharedRepository,
        ),
        (
            format!(
                "{}conversation_thread = \"intake-one\"\n",
                binding("second", "/work/two", "intake-two", "octo/two")
            ),
            GithubClosedReason::IntakeIsConversation,
        ),
    ];
    for (second, reason) in cases {
        let settings = observed(&format!("{other}{first}{second}"));
        assert_eq!(
            settings.bindings.keys().collect::<Vec<_>>(),
            ["other"],
            "{second}"
        );
        for name in ["first", "second"] {
            assert_eq!(settings.closed[name].reason, reason, "{name}: {second}");
            assert!(settings.closed[name].intake_thread.is_some());
        }
        assert!(settings.designation_complete);
    }
    let own = observed(&format!(
        "{other}{first}conversation_thread = \"intake-one\"\n"
    ));
    assert_eq!(
        own.closed["first"].reason,
        GithubClosedReason::IntakeIsConversation
    );
    assert_eq!(own.bindings.keys().collect::<Vec<_>>(), ["other"]);
}

#[test]
fn absent_comments_per_hour_reads_five() {
    for text in [
        String::new(),
        "[github]\n".to_owned(),
        format!(
            "[github]\n{}",
            binding("a", "/work/a", "intake-a", "octo/a")
        ),
    ] {
        assert_eq!(observed(&text).comments_per_hour, 5, "{text:?}");
    }
}

#[test]
fn comments_per_hour_invalid_reads_zero() {
    for value in ["6", "-1", "\"2\"", "nan", "2.0"] {
        let settings = observed(&format!(
            "[github]\ncomments_per_hour = {value}\n{}",
            binding("a", "/work/a", "intake-a", "octo/a")
        ));
        assert_eq!(settings.comments_per_hour, 0, "{value}");
        assert!(settings.bindings.contains_key("a"), "{value}");
    }
    assert_eq!(
        observed("[github]\ncomments_per_hour = 0\n").comments_per_hour,
        0
    );
}

#[test]
fn wakes_over_six_closes_binding() {
    let base = binding("a", "/work/a", "intake-a", "octo/a");
    for value in [1, 6] {
        let settings = observed(&format!("{base}intake_wakes_per_hour = {value}\n"));
        assert_eq!(settings.bindings["a"].intake_wakes_per_hour, value);
    }
    for value in [0, 7, 100] {
        let settings = observed(&format!("{base}intake_wakes_per_hour = {value}\n"));
        assert_eq!(
            settings.closed["a"].reason,
            GithubClosedReason::InvalidValue("intake_wakes_per_hour"),
            "{value}"
        );
    }
}

#[test]
fn read_missing_main_file_is_unobservable() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        read_github(dir.path()),
        GithubRead::Unobservable(GithubUnobservable::MainFileMissing)
    );
}

#[test]
fn read_directory_at_main_path_is_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("config.toml")).unwrap();
    assert_eq!(
        read_github(dir.path()),
        GithubRead::Unobservable(GithubUnobservable::Unreadable)
    );
    std::fs::remove_dir(dir.path().join("config.toml")).unwrap();
    std::fs::write(dir.path().join("config.toml"), [0xff, 0xfe]).unwrap();
    assert_eq!(
        read_github(dir.path()),
        GithubRead::Unobservable(GithubUnobservable::Unreadable)
    );
}

#[test]
fn read_not_toml_is_unobservable() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("config.toml"), "[github\n");
    assert_eq!(
        read_github(dir.path()),
        GithubRead::Unobservable(GithubUnobservable::NotToml)
    );
}

#[test]
fn read_non_table_section_is_unobservable() {
    let dir = tempfile::tempdir().unwrap();
    for text in ["github = 1\n", "[[github]]\n", "github = \"off\"\n"] {
        write(&dir.path().join("config.toml"), text);
        assert_eq!(
            read_github(dir.path()),
            GithubRead::Unobservable(GithubUnobservable::SectionNotTable),
            "{text}"
        );
    }
}

#[test]
fn empty_main_file_or_absent_section_is_observed_empty() {
    let dir = tempfile::tempdir().unwrap();
    for text in ["", "version = 3\n", "[github]\n"] {
        write(&dir.path().join("config.toml"), text);
        assert_eq!(
            read_github(dir.path()),
            GithubRead::Observed(GithubSettings::default()),
            "{text:?}"
        );
    }
}

#[test]
fn hidden_intake_thread_marks_designation_incomplete_and_closes_only_that_binding() {
    let good = binding("good", "/work/good", "intake-good", "octo/good");
    let long = "x".repeat(129);
    for hidden in ["7", "\"\"", "\"a\\nb\"", &format!("\"{long}\"")] {
        let settings = observed(&format!(
            "{good}[github.bindings.bad]\nproject_root = \"/work/bad\"\nrepos = [\"o/bad\"]\nintake_thread = {hidden}\n"
        ));
        assert!(!settings.designation_complete, "{hidden}");
        assert_eq!(settings.bindings.keys().collect::<Vec<_>>(), ["good"]);
        assert_eq!(
            settings.closed["bad"].reason,
            GithubClosedReason::InvalidValue("intake_thread")
        );
    }
    let entry = observed("[github.bindings]\nbad = 1\n");
    assert!(!entry.designation_complete);
    assert_eq!(entry.closed["bad"].reason, GithubClosedReason::NotATable);
    let bindings = observed("[github]\nbindings = []\n");
    assert!(!bindings.designation_complete);
    assert!(bindings.closed.is_empty() && bindings.bindings.is_empty());
    let longest = "x".repeat(128);
    assert!(observed(&binding("a", "/work/a", &longest, "o/a")).designation_complete);
}

// Given: a main file that is missing, unreadable, not TOML, holding a non-table section or
//        readable
// When: its text is read and then judged
// Then: the outcome is the one of reading the section directly
#[test]
fn read_main_text_classifies_like_read_github() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("config.toml");
    let both = || {
        (
            read_main_text(dir.path())
                .map_or_else(GithubRead::Unobservable, |text| parse_github_text(&text)),
            read_github(dir.path()),
        )
    };
    assert_eq!(
        read_main_text(dir.path()),
        Err(GithubUnobservable::MainFileMissing)
    );
    std::fs::create_dir(&main).unwrap();
    assert_eq!(
        read_main_text(dir.path()),
        Err(GithubUnobservable::Unreadable)
    );
    std::fs::remove_dir(&main).unwrap();
    std::fs::write(&main, [0xff, 0xfe]).unwrap();
    assert_eq!(
        read_main_text(dir.path()),
        Err(GithubUnobservable::Unreadable)
    );
    for text in ["[github", "github = 1\n", VALID] {
        write(&main, text);
        assert_eq!(read_main_text(dir.path()).as_deref(), Ok(text));
        let (split, direct) = both();
        assert_eq!(split, direct, "{text}");
    }
}

// Given: sections whose binding names can or cannot be listed
// When: they are read
// Then: listing depends on the shape of `bindings` alone, not on whether each entry is usable
#[test]
fn bindings_enumerable_independent_of_entry_validity() {
    for (text, enumerable, complete) in [
        ("version = 3\n", true, true),
        ("[github]\ncomments_per_hour = 1\n", true, true),
        (VALID, true, true),
        (INVALID, true, false),
        ("[github.bindings.app]\nintake_thread = 1\n", true, false),
        ("[github]\nbindings = 5\n", false, false),
    ] {
        let settings = observed(text);
        assert_eq!(settings.bindings_enumerable, enumerable, "{text}");
        assert_eq!(settings.designation_complete, complete, "{text}");
    }
}
