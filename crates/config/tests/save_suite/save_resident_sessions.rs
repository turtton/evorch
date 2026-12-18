//! Saving the core-wide limit on resident Claude Agent SDK sessions: only the limit key changes,
//! every profile that holds it ends up with the same value, and anything that would change more
//! (another layer, another backend, a file that does not re-output as it is) is refused unwritten.

use std::num::NonZeroU32;
use std::path::PathBuf;

use config::{AgentSdkSetup, Config, LayeredSaveContext, LoadOptions, SubscriptionBackend};

const MOCK: &str =
    "{ bundle = \"/nix/store/x\", address = \"127.0.0.1:1\", ca_file = \"/tmp/ca.pem\" }";
const LIVE: &str = "{ bundle = \"/nix/store/x\", store = \"/var/lib/evorch/claude\", expected_account = \"acct-0123456789abcdef0123456789abcdef\" }";

struct Fixture {
    _dir: tempfile::TempDir,
    dir: PathBuf,
    path: PathBuf,
    options: LoadOptions,
}

impl Fixture {
    fn new(text: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".agents/evorch");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("config.toml");
        std::fs::write(&path, text).unwrap();
        let options = LoadOptions {
            user_config_dir: Some(root.clone()),
            read_env: false,
            ..Default::default()
        };
        Self {
            dir: root,
            path,
            options,
            _dir: dir,
        }
    }

    fn with_include(text: &str, name: &str, included: &str) -> Self {
        let fixture = Self::new(&format!("include = [\"{name}\"]\n{text}"));
        std::fs::write(fixture.dir.join(name), included).unwrap();
        fixture
    }

    fn save(&self, limit: u32) -> Result<(), config::ConfigError> {
        LayeredSaveContext::new(&self.options)
            .save_resident_session_limit(&self.path, NonZeroU32::new(limit).unwrap())
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.path).unwrap()
    }

    fn config(&self) -> Config {
        Config::load(&self.options).expect("the saved file loads")
    }

    /// Saves `limit`, expects a refusal naming `needle`, and the file byte for byte unchanged.
    fn refused(&self, limit: u32, needle: &str) {
        let before = std::fs::read(&self.path).unwrap();
        let error = self
            .save(limit)
            .expect_err("the save is refused")
            .to_string();
        assert!(error.contains(needle), "{needle:?} not in {error}");
        assert_eq!(
            std::fs::read(&self.path).unwrap(),
            before,
            "nothing written"
        );
    }
}

fn sub(name: &str, backend: &str) -> String {
    format!("[providers.{name}]\ntype = \"anthropic-subscription\"\n{backend}")
}

// Given: a profile without `backend`
// When: the limit is saved
// Then: one inline backend line is added and the rest is byte for byte as it was
#[test]
fn a_profile_without_a_backend_gets_one_launchless_backend_line() {
    let initial = format!(
        "# my settings\n{}\n[providers.other]\ntype = \"openai\"\napi_key_env = \"K\" # kept\nmodels = [\"gpt-5\"]\ndefault_model = \"gpt-5\"\n",
        sub("claude", "show_quota = true # keep\n")
    );
    let fixture = Fixture::new(&initial);
    fixture.save(4).unwrap();
    let expected = initial.replace(
        "show_quota = true # keep\n",
        "show_quota = true # keep\nbackend = { type = \"agent-sdk\", max_resident_sessions = 4 }\n",
    );
    assert_eq!(fixture.text(), expected);
    let config = fixture.config();
    assert_eq!(config.resident_session_limit().unwrap(), 4);
    let claude = &config.providers["claude"];
    assert_eq!(
        claude.new_run_backend(),
        Some(SubscriptionBackend::AgentSdk)
    );
    assert!(!claude.backend_is_explicit());
}

// Given: a sub-table with launch material and a comment, and an inline backend, with the same limit
// When: another limit is saved
// Then: both are updated in place and nothing else of either changes
#[test]
fn every_holder_is_updated_in_place() {
    let initial = format!(
        "{}[providers.a.backend]\ntype = \"agent-sdk\"\nmax_resident_sessions = 3 # shared\n[providers.a.backend.offline_mock]\nbundle = \"/nix/store/x\"\naddress = \"127.0.0.1:1\"\nca_file = \"/tmp/ca.pem\"\n{}",
        sub("a", ""),
        sub(
            "b",
            "backend = { type = \"agent-sdk\", max_resident_sessions = 3, live = { bundle = \"/nix/store/x\", store = \"/var/lib/evorch/claude\", expected_account = \"acct-0123456789abcdef0123456789abcdef\" } }\n"
        )
    );
    let fixture = Fixture::new(&initial);
    fixture.save(7).unwrap();
    assert_eq!(
        fixture.text(),
        initial
            .replace("= 3 # shared", "= 7 # shared")
            .replace("sessions = 3,", "sessions = 7,")
    );
    assert_eq!(fixture.config().resident_session_limit().unwrap(), 7);
}

// Given: a profile whose launch comes from `sdk_live` and that has no `backend`
// When: the limit is saved
// Then: the launch is still the `sdk_live` one
#[test]
fn the_sdk_live_launch_survives_the_insert() {
    let initial = sub("claude", &format!("sdk_live = {LIVE}\n"));
    let fixture = Fixture::new(&initial);
    fixture.save(4).unwrap();
    let config = fixture.config();
    assert!(matches!(
        config.providers["claude"].sdk_setup(),
        Some(AgentSdkSetup::Live(_))
    ));
    assert_eq!(config.resident_session_limit().unwrap(), 4);
}

// Given: no holder, a native profile, a non-Claude profile and two SDK profiles
// When: the limit is saved
// Then: only the first SDK profile by name is given the key
#[test]
fn without_a_holder_the_first_eligible_profile_by_name_gets_it() {
    let initial = format!(
        "[providers.aaa]\ntype = \"openai\"\napi_key_env = \"K\"\nmodels = [\"gpt-5\"]\ndefault_model = \"gpt-5\"\n{}{}{}",
        sub("bbb", "backend = { type = \"native\" }\n"),
        sub("ccc", ""),
        sub(
            "ddd",
            &format!("backend = {{ type = \"agent-sdk\", offline_mock = {MOCK} }}\n")
        ),
    );
    let fixture = Fixture::new(&initial);
    fixture.save(5).unwrap();
    assert_eq!(
        fixture.text(),
        initial.replace(
            "[providers.ccc]\ntype = \"anthropic-subscription\"\n",
            "[providers.ccc]\ntype = \"anthropic-subscription\"\nbackend = { type = \"agent-sdk\", max_resident_sessions = 5 }\n"
        )
    );

    let none = Fixture::new(&sub("only", "backend = { type = \"native\" }\n"));
    none.refused(5, "no place for the limit");
}

// Given: an SDK holder and a native profile that carries the key, which the loader refuses (#1837)
// When: the limit is saved, and when another layer makes the holder's composed backend native
// Then: both are refused (the composed backend no longer loads) and the file is byte for byte unchanged
#[test]
fn a_key_on_a_backend_that_is_not_agent_sdk_is_never_rewritten() {
    let initial = format!(
        "{}{}",
        sub(
            "a",
            "backend = { type = \"agent-sdk\", max_resident_sessions = 4 }\n"
        ),
        sub(
            "n",
            "backend = { type = \"native\", max_resident_sessions = 5 }\n"
        )
    );
    let fixture = Fixture::new(&initial);
    fixture.refused(6, "unknown field `max_resident_sessions`");

    let layered = Fixture::with_include(
        &sub(
            "n",
            "backend = { type = \"agent-sdk\", max_resident_sessions = 4 }\n",
        ),
        "native.toml",
        "[providers.n]\nbackend = { type = \"native\" }\n",
    );
    layered.refused(6, "providers.<name>.backend");
}

// Given: a limit that an included file sets, and one that a command-line override sets
// When: the limit is saved
// Then: each is refused, naming the included file or the override layer, and nothing is written
#[test]
fn a_limit_set_by_another_layer_is_refused() {
    let included = Fixture::with_include(
        &sub("a", ""),
        "limits.toml",
        "[providers.a]\nbackend = { type = \"agent-sdk\", max_resident_sessions = 2 }\n",
    );
    included.refused(6, "limits.toml");

    let repeated = Fixture::with_include(
        &sub(
            "a",
            "backend = { type = \"agent-sdk\", max_resident_sessions = 2 }\n",
        ),
        "same.toml",
        "[providers.a]\nbackend = { type = \"agent-sdk\", max_resident_sessions = 2 }\n",
    );
    repeated.refused(6, "same.toml");

    let mut overridden = Fixture::new(&sub("a", ""));
    overridden.options.cli_overrides = Some(
        "[providers.a.backend]\ntype = \"agent-sdk\"\nmax_resident_sessions = 7\n"
            .parse::<toml::Table>()
            .map(toml::Value::Table)
            .unwrap(),
    );
    overridden.refused(6, "environment or command-line override");
}

// Given: a profile that only an included file defines
// When: the limit is saved with no holder
// Then: that profile is never a target, so with no other SDK profile the save is refused
#[test]
fn a_profile_only_an_include_defines_is_never_a_target() {
    let fixture = Fixture::with_include(
        "",
        "profiles.toml",
        "[providers.claude]\ntype = \"anthropic-subscription\"\n",
    );
    fixture.refused(6, "no place for the limit");
}

// Given: a file without `version`, and a `version = 2` file with other sections
// When: the limit is saved
// Then: only the limit line is added: no `version` appears and nothing else is migrated
#[test]
fn the_version_and_other_sections_are_not_normalized() {
    let bare = sub("claude", "");
    let fixture = Fixture::new(&bare);
    fixture.save(4).unwrap();
    assert_eq!(
        fixture.text(),
        format!("{bare}backend = {{ type = \"agent-sdk\", max_resident_sessions = 4 }}\n")
    );
    assert!(!fixture.text().contains("version"));

    let old = format!(
        "version = 2\n\n# routes\n[routing.routes]\nadvisor = [{{ profile = \"claude\", reasoning_effort = \"high\" }}]\n\n{}",
        sub("claude", "")
    );
    let fixture = Fixture::new(&old);
    fixture.save(4).unwrap();
    assert_eq!(
        fixture.text(),
        format!("{old}backend = {{ type = \"agent-sdk\", max_resident_sessions = 4 }}\n")
    );
}

// Given: the key in the main file and the `type` of that backend in an included file
// When: the limit is saved
// Then: refused (the file alone fails the check every save makes), and nothing is written
#[test]
fn a_backend_whose_type_comes_from_another_layer_is_refused() {
    let fixture = Fixture::with_include(
        &sub("a", "backend = { max_resident_sessions = 3 }\n"),
        "type.toml",
        "[providers.a]\nbackend = { type = \"agent-sdk\" }\n",
    );
    fixture.refused(6, "does not pass the check");
}

// Given: another layer repeats the same limit for the same or another profile
// When: the limit is saved
// Then: refused, naming the included file
#[test]
fn a_duplicate_of_the_value_in_an_include_is_refused() {
    let fixture = Fixture::with_include(
        &format!(
            "{}{}",
            sub(
                "a",
                "backend = { type = \"agent-sdk\", max_resident_sessions = 3 }\n"
            ),
            sub("b", "")
        ),
        "dup.toml",
        "[providers.b]\nbackend = { type = \"agent-sdk\", max_resident_sessions = 3 }\n",
    );
    fixture.refused(6, "dup.toml");
}

// Given: the main file defines the profile without `backend` and an include gives it a live launch
// When: the limit is saved
// Then: the inserted backend merges with the include and the launch stays `live`
#[test]
fn an_inserted_backend_merges_with_the_launch_an_include_gives() {
    let fixture = Fixture::with_include(
        &sub("claude", ""),
        "launch.toml",
        &format!("[providers.claude]\nbackend = {{ type = \"agent-sdk\", live = {LIVE} }}\n"),
    );
    fixture.save(4).unwrap();
    let config = fixture.config();
    assert_eq!(config.resident_session_limit().unwrap(), 4);
    assert!(matches!(
        config.providers["claude"].sdk_setup(),
        Some(AgentSdkSetup::Live(_))
    ));
}

// Given: a valid file whose unedited re-output differs: unrelated dotted keys interleaved, or CRLF
// When: the limit is saved
// Then: refused with the re-output reason, and the file is byte for byte unchanged
#[test]
fn a_file_that_does_not_re_output_as_it_is_is_refused() {
    let interleaved = "providers.a.type = \"anthropic-subscription\"\n\
                       providers.b.type = \"anthropic-subscription\"\n\
                       providers.a.show_quota = true\n";
    let reoutput = interleaved.parse::<toml_edit::DocumentMut>().unwrap();
    assert_ne!(
        reoutput.to_string(),
        interleaved,
        "the fixture must not round-trip"
    );
    Fixture::new(interleaved).refused(4, "without rewriting parts other than the limit");

    let crlf = sub("claude", "").replace('\n', "\r\n");
    let reoutput = crlf.parse::<toml_edit::DocumentMut>().unwrap();
    assert_ne!(
        reoutput.to_string(),
        crlf,
        "the fixture must not round-trip"
    );
    Fixture::new(&crlf).refused(4, "without rewriting parts other than the limit");
}
