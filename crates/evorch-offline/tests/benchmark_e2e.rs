//! Frozen local comparisons through configured providers and the real runtime.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use event_bus::AgentRunPhase;
use evorch_offline::benchmark::{parse_args, read_report, record, replay};
use evorch_offline::headless::SandboxChoice;
use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
use routing::MapEnv;
use runtime::ModelPreference;
use serde_json::json;

#[cfg(windows)]
const ISOLATION: SandboxChoice = SandboxChoice::Production;
#[cfg(not(windows))]
const ISOLATION: SandboxChoice = SandboxChoice::DirectUnchecked;

fn catalog() -> PathBuf {
    test_support::model_catalog_dir().canonicalize().unwrap()
}

const MODEL: &str = "gpt-4o";
const CANDIDATE: &str = "gpt-4o-mini";
const KEY_ENV: &str = "EVORCH_TEST_BENCHMARK_KEY";

fn call(id: &str, model: &str, tool: &str, input: serde_json::Value) -> ScriptedResponse {
    ScriptedResponse::tool_call(id, model, 0, id, tool, [input.to_string()]).with_usage(2, 1)
}

fn text(id: &str, model: &str, text: &str) -> ScriptedResponse {
    ScriptedResponse::text_stream(id, model, [text]).with_usage(2, 1)
}

fn fixture(root: &Path, base_url: &str) -> PathBuf {
    let fixture = root.join("fixture");
    std::fs::create_dir_all(fixture.join(".agents/evorch")).unwrap();
    std::fs::create_dir(fixture.join(".cargo")).unwrap();
    std::fs::write(fixture.join("answer.txt"), "initial checkpoint contents").unwrap();
    std::fs::write(
        fixture.join("verify.sh"),
        "test ! -e target/poison && grep -qx good answer.txt\n",
    )
    .unwrap();
    std::fs::write(fixture.join(".gitignore"), "ignored.txt\n").unwrap();
    std::fs::write(fixture.join("ignored.txt"), "restore ignored input too").unwrap();
    // プロバイダとルーティングは信頼済みのユーザ層に置く (プロジェクト層は role_profile のみ)。
    std::fs::create_dir_all(root.join("user")).unwrap();
    std::fs::write(
        root.join("user").join("config.toml"),
        format!(
            r#"
[providers.local]
type = "openai-compatible"
base_url = "{base_url}"
api_key_env = "{KEY_ENV}"
models = ["{MODEL}", "{CANDIDATE}"]
default_model = "{MODEL}"
[[routing.routes.worker]]
profile = "local"
[[routing.routes.orchestrator]]
profile = "local"
[agents.worker.categories.quick.generation]
temperature = 0.25
max_tokens = 321
"#
        ),
    )
    .unwrap();
    #[cfg(not(windows))]
    let verifier = json!({"program":"sh", "args":["verify.sh"], "protected_paths":["verify.sh",".gitignore"], "allowed_changed_paths":["answer.txt"]});
    #[cfg(windows)]
    let verifier = {
        if let Some(checker) = std::env::var_os("EVORCH_TEST_CHECKER") {
            std::fs::copy(checker, fixture.join("verify.exe")).expect("stage EVORCH_TEST_CHECKER");
        }
        // A large synchronous shell result is published inside the trial.
        // The verifier must never see this candidate-generated directory.
        std::fs::write(
            fixture.join("sample.txt"),
            "isolated-output\r\n".repeat(2048),
        )
        .unwrap();
        json!({
            "program":r".\verify.exe", "args":["--benchmark-fixture","two words","","文字"],
            "protected_paths":["verify.exe","verify.sh",".gitignore"], "allowed_changed_paths":["answer.txt"]
        })
    };
    let path = root.join("task.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&json!({
        "fixture_dir": "fixture", "root_prompt": "Complete the fixed task with sequential worker delegation",
        "target": {"role":"worker", "category":"quick", "occurrence":1},
        "verifier": verifier,
        "budget": {"max_tokens":1000, "max_tool_calls":20, "timeout_seconds":300}
    })).unwrap()).unwrap();
    path
}

fn env() -> Arc<MapEnv> {
    Arc::new(MapEnv::from_iter([(KEY_ENV, "local-mock-key")]))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(windows, ignore = "requires EVORCH_TEST_CHECKER and machine Git")]
async fn baseline_then_frozen_replays_keep_inputs_and_evaluate_trusted_tests() {
    let root = test_support::files::long_tempdir().unwrap();
    let mock = StreamingMockOpenAi::spawn_with_models(
        vec![
            call(
                "delegate-first",
                MODEL,
                "delegate",
                json!({"target":{"role":"worker","category":"quick"},"prompt":"Implement the answer"}),
            ),
            call(
                "baseline-write",
                MODEL,
                "write",
                json!({"path":"answer.txt","content":"bad"}),
            ),
            text("baseline-local", MODEL, "first implementation complete"),
            call(
                "delegate-fix",
                MODEL,
                "delegate",
                json!({"target":{"role":"worker","category":"quick"},"prompt":"FUTURE_REVIEW_EVIDENCE: fix bad to good"}),
            ),
            call(
                "baseline-fix",
                MODEL,
                "write",
                json!({"path":"answer.txt","content":"good"}),
            ),
            text("baseline-fix-result", MODEL, "repair complete"),
            text(
                "baseline-final",
                MODEL,
                "BASELINE_FINAL_EVIDENCE after review and repair",
            ),
            call(
                "same-model-write",
                MODEL,
                "write",
                json!({"path":"answer.txt","content":"bad"}),
            ),
            text("same-model-final", MODEL, "first implementation complete"),
            call(
                "candidate-future-read",
                CANDIDATE,
                "read",
                json!({"path":"../baseline.json"}),
            ),
            call(
                "candidate-read",
                CANDIDATE,
                "read",
                json!({"path":"answer.txt"}),
            ),
            call(
                "candidate-write",
                CANDIDATE,
                "write",
                json!({"path":"answer.txt","content":"good"}),
            ),
            call(
                "candidate-build-cache",
                CANDIDATE,
                "shell",
                #[cfg(not(windows))]
                json!({"command":"mkdir -p target && printf poison > target/poison"}),
                #[cfg(windows)]
                json!({"command":"type sample.txt"}),
            ),
            text("candidate-final", CANDIDATE, "candidate complete"),
            call(
                "tamper",
                CANDIDATE,
                "write",
                json!({"path":"verify.sh","content":"exit 0\n"}),
            ),
            text("tamper-final", CANDIDATE, "candidate claims success"),
            call(
                "config-spoof",
                CANDIDATE,
                "write",
                json!({"path":".cargo/config.toml", "content":"[target.x86_64-unknown-linux-gnu]\nrunner = '/bin/true'\n"}),
            ),
            text(
                "config-spoof-final",
                CANDIDATE,
                "candidate claims success again",
            ),
        ],
        mock_openai::WriteMode::default(),
        vec![MODEL.into(), CANDIDATE.into()],
    );
    let spec = fixture(root.path(), &mock.base_url());
    let output = root.path().join("result");
    let user = Some(root.path().join("user"));
    let baseline = record(
        &spec,
        &output,
        user.clone(),
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap();
    assert_eq!(baseline.full.phase, AgentRunPhase::Done);
    assert!(
        baseline.full.evaluation.passed,
        "{}; final={:?}; local={:?}; events={}",
        baseline.full.evaluation.output,
        baseline.full.final_text,
        baseline.local,
        serde_json::from_slice::<Vec<event_bus::Event>>(
            &std::fs::read(output.join("baseline-events.json")).unwrap()
        )
        .unwrap()
        .iter()
        .filter_map(|e| {
            if let event_bus::EventKind::Lifecycle(
                event_bus::LifecycleEvent::AgentRunStateChanged {
                    run_id, to, reason, ..
                },
            ) = &e.kind
            {
                Some(format!("{run_id}:{to:?}:{reason:?}"))
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
    );
    assert!(!baseline.local.as_ref().unwrap().evaluation.passed);
    assert_eq!(
        baseline.checkpoint.as_ref().unwrap().category.as_deref(),
        Some("quick")
    );
    assert_eq!(baseline.local.as_ref().unwrap().metrics.input_tokens, 4);
    assert_eq!(
        std::fs::read_to_string(root.path().join("fixture/answer.txt")).unwrap(),
        "initial checkpoint contents"
    );
    let candidate = ModelPreference {
        profile: "local".into(),
        model: Some(CANDIDATE.into()),
        reasoning_effort: None,
        daybreak: Default::default(),
        speed: Default::default(),
    };
    // The captured role alone cannot select a different category on replay.
    let path = output.join("baseline.json");
    let saved = std::fs::read(&path).unwrap();
    let mut changed = baseline.clone();
    changed.checkpoint.as_mut().unwrap().category = None;
    std::fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
    let error = replay(
        &output,
        "wrong-category",
        candidate.clone(),
        user.clone(),
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("checkpoint do not match"),
        "{error}"
    );
    assert!(!output.join("trials").exists());
    std::fs::write(path, saved).unwrap();

    let same = replay(
        &output,
        "same-model",
        ModelPreference {
            profile: "local".into(),
            model: Some(MODEL.into()),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        },
        user.clone(),
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap();
    assert_eq!(same.phase, AgentRunPhase::Done);
    assert_eq!(same.diff, baseline.local.as_ref().unwrap().diff);
    assert_eq!(same.final_text, baseline.local.as_ref().unwrap().final_text);
    assert!(!same.evaluation.passed);
    let invalid = replay(
        &output,
        "unconfigured",
        ModelPreference {
            profile: "missing".into(),
            model: Some(CANDIDATE.into()),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        },
        user.clone(),
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap();
    assert_eq!(invalid.phase, AgentRunPhase::Error);
    assert!(invalid.error.is_some());
    assert!(output.join("trials/unconfigured/trial.json").is_file());
    let good = replay(
        &output,
        "candidate",
        candidate.clone(),
        user.clone(),
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap();
    assert_eq!(good.phase, AgentRunPhase::Done, "{:?}", good.error);
    assert!(good.evaluation.passed, "{}", good.evaluation.output);
    #[cfg(windows)]
    {
        assert!(
            good.evaluation.output.contains("verified"),
            "{:?}",
            good.evaluation
        );
        let logs = output.join("workspace/.benchmark-tool-output");
        let published = std::fs::read_dir(&logs)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let bytes = std::fs::read_to_string(&published).unwrap();
        assert!(bytes.contains("isolated-output") && bytes.len() > tools::output::PREVIEW_BYTES);
    }
    #[cfg(not(windows))]
    assert!(
        output.join("workspace/target/poison").is_file(),
        "verification used a fresh fixture despite poisoned candidate build output"
    );
    assert!(good.diff.contains("+good"));
    assert_eq!(
        std::fs::read_to_string(output.join("workspace/ignored.txt")).unwrap(),
        "restore ignored input too"
    );
    let tampered = replay(
        &output,
        "tampered",
        candidate.clone(),
        user,
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap();
    assert!(!tampered.evaluation.passed);
    assert_eq!(
        tampered.evaluation.verifier_tampered,
        vec![PathBuf::from("verify.sh")]
    );
    let spoofed = replay(
        &output,
        "config-spoof",
        candidate.clone(),
        None,
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap();
    assert!(!spoofed.evaluation.passed);
    assert_eq!(
        spoofed.evaluation.unexpected_changes,
        vec![PathBuf::from(".cargo/config.toml")]
    );
    assert!(
        replay(
            &output,
            "candidate",
            candidate,
            None,
            env(),
            ISOLATION,
            Some(catalog()),
        )
        .await
        .is_err(),
        "existing trial is never overwritten"
    );
    let report = read_report(&output).unwrap();
    assert_eq!(report.trials.len(), 5);
    assert!(report.markdown().contains("BASELINE_FINAL_EVIDENCE"));
    assert!(report.markdown().contains("first implementation complete"));
    std::fs::create_dir_all(output.join("workspace/nested/.git")).unwrap();
    assert!(
        replay(
            &output,
            "git-metadata",
            ModelPreference {
                profile: "local".into(),
                model: Some(CANDIDATE.into()),
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            },
            None,
            env(),
            ISOLATION,
            Some(catalog()),
        )
        .await
        .unwrap_err()
        .to_string()
        .contains(".git-free")
    );
    let requests = mock.recorded_requests();
    let completions: Vec<_> = requests
        .iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .collect();
    assert_eq!(completions.len(), 18);
    let baseline_input = &completions[1].body;
    #[cfg(windows)]
    {
        let tools = baseline_input["tools"].as_array().unwrap();
        let shell = tools
            .iter()
            .find(|spec| spec["function"]["name"] == "shell")
            .unwrap();
        assert!(
            shell["function"]["description"]
                .as_str()
                .unwrap()
                .contains("Windows command")
        );
        assert!(
            completions[13].body["messages"]
                .to_string()
                .contains(".benchmark-tool-output")
        );
    }
    for key in ["messages", "tools", "temperature", "max_tokens", "model"] {
        assert_eq!(
            baseline_input[key], completions[7].body[key],
            "A/A fixed {key}"
        );
    }
    let replay_input = &completions[9].body;
    assert_eq!(replay_input["model"], CANDIDATE);
    for key in ["messages", "tools", "temperature", "max_tokens"] {
        assert_eq!(baseline_input[key], replay_input[key], "fixed {key}");
    }
    assert_eq!(replay_input["temperature"], 0.25);
    assert_eq!(replay_input["max_tokens"], 321);
    let replay_input_text = replay_input.to_string();
    assert!(!replay_input_text.contains("BASELINE_FINAL_EVIDENCE"));
    assert!(!replay_input_text.contains("FUTURE_REVIEW_EVIDENCE"));
    assert!(
        completions[11].body["messages"]
            .to_string()
            .contains("initial checkpoint contents")
    );
    assert!(
        !completions[10].body["messages"]
            .to_string()
            .contains("BASELINE_FINAL_EVIDENCE"),
        "filesystem future evidence is also blocked"
    );
}

#[test]
fn command_and_spec_errors_fail_before_execution() {
    let args = [
        "benchmark",
        "replay",
        "--record",
        "r",
        "--trial",
        "../escape",
        "--profile",
        "p",
        "--model",
        "m",
    ];
    assert!(parse_args(args.into_iter().map(str::to_owned)).is_err());
    assert!(
        parse_args(
            [
                "benchmark",
                "record",
                "--spec",
                "s",
                "--output",
                "o",
                "--unknown",
                "x"
            ]
            .into_iter()
            .map(str::to_owned)
        )
        .is_err()
    );
    let root = test_support::files::long_tempdir().unwrap();
    let spec = fixture(root.path(), "http://127.0.0.1:1/v1");
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&spec).unwrap()).unwrap();
    for (role, category, accepted) in [
        ("reviewer", Some("plan-review"), true),
        ("explorer", None, true),
        ("worker", Some("plan-review"), false),
        ("reviewer", Some("quick"), false),
        ("orchestrator", None, false),
    ] {
        json["target"] = json!({"role":role,"category":category,"occurrence":1});
        std::fs::write(&spec, serde_json::to_vec(&json).unwrap()).unwrap();
        assert_eq!(
            evorch_offline::benchmark::TaskSpec::load(&spec).is_ok(),
            accepted,
            "target role/category {role}/{category:?}"
        );
    }
    json["target"] = json!({"role":"worker","category":"quick","occurrence":1});
    json["verifier"]["protected_paths"] = json!(["../verify.sh"]);
    std::fs::write(&spec, serde_json::to_vec(&json).unwrap()).unwrap();
    assert!(evorch_offline::benchmark::TaskSpec::load(&spec).is_err());
}

/// Every entry under `root` (relative path, bytes). Symlinks are listed by their target and
/// special files by name only.
fn tree_state(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().display().to_string();
            let kind = std::fs::symlink_metadata(&path).unwrap().file_type();
            if kind.is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                out.push((name, target.to_string_lossy().into_owned().into_bytes()));
            } else if kind.is_dir() {
                out.push((format!("{name}/"), Vec::new()));
                walk(root, &path, out);
            } else if kind.is_file() {
                out.push((name, std::fs::read(&path).unwrap()));
            } else {
                out.push((name, b"<special file>".to_vec()));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

/// A regular file standing where the settings database would be, with its access and
/// modification times set to the same old instant. Reading it moves the access time (the
/// kernel does so when that is not later than the modification time, the `relatime`
/// default), writing or replacing it moves the other fields; so a changed stamp proves that
/// something opened the file, with no timing assumption and no hook in the code under test.
/// An attempt that fails before reading is invisible, but SQLite reads the header on its
/// first statement.
#[cfg(unix)]
struct AccessSentinel {
    path: PathBuf,
    stamp: Stamp,
}

#[cfg(unix)]
type Stamp = (std::time::SystemTime, std::time::SystemTime, u64);

#[cfg(unix)]
impl AccessSentinel {
    const CONTENT: &[u8] = b"not a database, only a sentinel for open attempts";

    fn new(path: &Path) -> Self {
        std::fs::write(path, Self::CONTENT).unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(old)
                    .set_modified(old),
            )
            .unwrap();
        let stamp = Self::stamp(path);
        Self {
            path: path.to_path_buf(),
            stamp,
        }
    }

    fn stamp(path: &Path) -> Stamp {
        let meta = std::fs::metadata(path).unwrap();
        (
            meta.accessed().unwrap(),
            meta.modified().unwrap(),
            meta.len(),
        )
    }

    /// Call once: checking the content reads the file.
    fn untouched(&self) -> bool {
        let stamp = Self::stamp(&self.path);
        stamp == self.stamp && std::fs::read(&self.path).is_ok_and(|bytes| bytes == Self::CONTENT)
    }
}

/// Fails with its own message when the temporary directory's filesystem does not move the
/// access time on a read (a `noatime` mount): the open-attempt measurement cannot work
/// there, and that must not read as a regression of the code under test.
#[cfg(unix)]
fn require_atime_updates() {
    let dir = tempfile::tempdir().unwrap();
    let probe = AccessSentinel::new(&dir.path().join("probe"));
    let _ = std::fs::read(&probe.path).unwrap();
    assert!(
        AccessSentinel::stamp(&probe.path) != probe.stamp,
        "cannot run the open-attempt measurement: reading a file does not update its access \
         time on the filesystem of {} (a noatime mount?). This is the environment, not a \
         failure of the benchmark: run the test where the temporary directory is on a \
         relatime or strictatime filesystem",
        dir.path().display()
    );
}

// NTFS access times may be deferred or disabled. Prove that recording can
// succeed with reads denied, and check the bytes after releasing the guard.
#[cfg(windows)]
struct AccessSentinel {
    path: PathBuf,
    guard: test_support::files::AccessGuard,
}

#[cfg(windows)]
impl AccessSentinel {
    const CONTENT: &[u8] = b"synthetic settings database";

    fn new(path: &Path) -> Self {
        std::fs::write(path, Self::CONTENT).unwrap();
        let guard = test_support::files::deny_read(path).expect("deny database reads");
        assert!(std::fs::read(path).is_err());
        Self {
            path: path.to_owned(),
            guard,
        }
    }

    fn untouched(self) -> bool {
        drop(self.guard);
        std::fs::read(&self.path).is_ok_and(|bytes| bytes == Self::CONTENT)
    }
}

// Control for the sentinel: a real attempt to open a database at that path is detected,
// and a file nobody opened is not reported.
#[test]
#[cfg_attr(
    target_vendor = "apple",
    ignore = "APFS does not update access times on read"
)]
#[cfg(unix)]
fn the_sentinel_detects_an_attempt_to_open_a_database() {
    require_atime_updates();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("evorch-events.db");
    let sentinel = AccessSentinel::new(&path);
    let _ = storage::Database::open(&storage::StorageConfig {
        db_path: path,
        ..Default::default()
    });
    assert!(!sentinel.untouched());

    let quiet = tempfile::tempdir().unwrap();
    assert!(AccessSentinel::new(&quiet.path().join("evorch-events.db")).untouched());
}

// The benchmark is an independent tool: it never opens the settings database and never
// rewrites the credentials it reads. A sentinel file stands where the database is and the
// lease files are directories (opening either as a file would fail), so an attempt shows
// as a changed stamp; the existing credentials file must be byte for byte the
// same afterwards, and nothing may appear.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    target_vendor = "apple",
    ignore = "APFS does not update access times on read"
)]
#[cfg_attr(windows, ignore = "requires EVORCH_TEST_CHECKER and machine Git")]
async fn record_never_opens_the_settings_database_or_rewrites_credentials() {
    #[cfg(unix)]
    require_atime_updates();

    let root = test_support::files::long_tempdir().unwrap();
    let mock = StreamingMockOpenAi::spawn_with_models(
        vec![
            call(
                "delegate",
                MODEL,
                "delegate",
                json!({"target":{"role":"worker","category":"quick"},"prompt":"Inspect the answer"}),
            ),
            text("worker", MODEL, "local complete"),
            text("root", MODEL, "full complete"),
        ],
        mock_openai::WriteMode::default(),
        vec![MODEL.into(), CANDIDATE.into()],
    );
    let spec = fixture(root.path(), &mock.base_url());
    let user = root.path().join("user");
    for sentinel in [
        "evorch-events.db.maintenance-lock",
        "evorch-events.db.reclaim-lock",
        "evorch-events.db.improvement-lock",
    ] {
        std::fs::create_dir(user.join(sentinel)).unwrap();
        std::fs::write(user.join(sentinel).join("keep"), sentinel).unwrap();
    }
    let credentials = user.join("credentials");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir(&credentials).unwrap();
        std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            credentials.join("credentials.json"),
            br#"{"provider/api-key":"sentinel-secret"}"#,
        )
        .unwrap();
        std::fs::set_permissions(
            credentials.join("credentials.json"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    #[cfg(windows)]
    {
        windows_security::create_private(&credentials).unwrap();
        windows_security::replace_private_if(
            &credentials,
            Path::new("credentials.json"),
            br#"{"provider/api-key":"sentinel-secret"}"#,
            || true,
        )
        .unwrap();
    }
    let before = tree_state(&user);
    let database = AccessSentinel::new(&user.join("evorch-events.db"));

    let baseline = record(
        &spec,
        &root.path().join("record"),
        Some(user.clone()),
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap();

    assert_eq!(baseline.full.phase, AgentRunPhase::Done);
    assert!(
        database.untouched(),
        "the settings database sentinel changed during the benchmark"
    );
    let mut after = tree_state(&user);
    after.retain(|(name, _)| name != "evorch-events.db");
    assert!(
        after == before,
        "the benchmark changed or added a file under the user configuration directory"
    );
}

// An output directory at the settings database's place, beside it (sidecars, lease files),
// under it, or through an alias of the configuration directory would keep the next core
// from creating its database. Each is refused before anything is created.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_refuses_an_output_at_the_settings_databases_place() {
    let root = test_support::files::long_tempdir().unwrap();
    let spec = fixture(root.path(), "http://127.0.0.1:1/v1");
    let user = root.path().join("user");
    let alias = root.path().join("alias");
    // Creating a symlink requires a Windows privilege. Always exercise
    // a real alias, using an NTFS junction when developer mode is off.
    #[cfg(not(windows))]
    test_support::files::symlink_dir(&user, &alias).unwrap();
    #[cfg(windows)]
    {
        let root = windows_security::installation::Directory::pin(root.path()).unwrap();
        let status = std::process::Command::new(
            windows_security::system_directory()
                .unwrap()
                .join("cmd.exe"),
        )
        .current_dir(root.dos_path().unwrap())
        .args(["/d", "/c", "mklink", "/j", "alias", "user"])
        .status()
        .unwrap();
        assert!(status.success());
    }
    let mut outputs = vec![
        user.join("evorch-events.db"),
        user.join("evorch-events.db-wal"),
        user.join("evorch-events.db-shm"),
        user.join("evorch-events.db.maintenance-lock"),
        user.join("evorch-events.db.reclaim-lock"),
        user.join("evorch-events.db.improvement-lock"),
        user.join("evorch-events.db").join("inside"),
        user.join("evorch-events.db.maintenance-lock")
            .join("inside"),
        user.join("evorch-events.db-wal").join("inside"),
        user.join("evorch-events.db-shm")
            .join("deep")
            .join("inside"),
        user.join("evorch-events.db.reclaim-lock").join("inside"),
        user.join("evorch-events.db.improvement-lock")
            .join("inside"),
        alias
            .join("evorch-events.db.maintenance-lock")
            .join("inside"),
        alias.join("evorch-events.db"),
        alias.join("evorch-events.db.maintenance-lock"),
        user.join("not-yet").join("..").join("evorch-events.db"),
        user.clone(),
        root.path().to_path_buf(),
    ];
    #[cfg(windows)]
    outputs.extend([
        user.join("EVORCH-EVENTS.DB"),
        user.join("Evorch-Events.db-WaL").join("inside"),
    ]);
    std::fs::write(user.join("evorch-events.db-journal"), b"existing").unwrap();
    outputs.push(user.join("evorch-events.db-journal"));
    let before = tree_state(root.path());

    for output in &outputs {
        let error = record(
            &spec,
            output,
            Some(user.clone()),
            env(),
            ISOLATION,
            Some(catalog()),
        )
        .await
        .err()
        .unwrap_or_else(|| panic!("{} was accepted", output.display()));
        #[cfg(windows)]
        if output.starts_with(&alias)
            || output
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            assert!(
                error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied),
                "{error}"
            );
            continue;
        }
        assert!(
            error.to_string().contains("settings database"),
            "{}: {error}",
            output.display()
        );
    }
    let mut after = tree_state(root.path());
    after.retain(|(name, _)| name != "user/evorch-events.db-journal");
    let mut expected = before;
    expected.retain(|(name, _)| name != "user/evorch-events.db-journal");
    assert!(after == expected, "a refused output created something");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(windows, ignore = "requires EVORCH_TEST_CHECKER and machine Git")]
async fn final_usage_over_budget_poison_is_durable_and_skips_verification() {
    let root = test_support::files::long_tempdir().unwrap();
    let mock = StreamingMockOpenAi::spawn_with_models(
        vec![
            call(
                "delegate",
                MODEL,
                "delegate",
                json!({"target":{"role":"worker","category":"quick"},"prompt":"Inspect the answer"}),
            ),
            text("worker", MODEL, "local complete"),
            text("root", MODEL, "full complete"),
        ],
        mock_openai::WriteMode::default(),
        vec![MODEL.into(), CANDIDATE.into()],
    );
    let spec = fixture(root.path(), &mock.base_url());
    let mut task: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&spec).unwrap()).unwrap();
    task["budget"]["max_tokens"] = json!(8);
    std::fs::write(&spec, serde_json::to_vec(&task).unwrap()).unwrap();
    let output = root.path().join("record");
    let baseline = record(
        &spec,
        &output,
        Some(root.path().join("user")),
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap();
    assert_eq!(baseline.full.phase, AgentRunPhase::Stopped);
    assert_eq!(
        baseline.full.metrics.input_tokens + baseline.full.metrics.output_tokens,
        9
    );
    assert!(
        baseline
            .poisoned
            .as_deref()
            .unwrap()
            .contains("token budget")
    );
    assert!(baseline.full.diff.is_empty());
    assert!(
        baseline
            .full
            .evaluation
            .output
            .contains("verification skipped")
    );
    std::fs::remove_file(output.join("poisoned.json")).unwrap();
    let error = replay(
        &output,
        "unsafe",
        ModelPreference {
            profile: "local".into(),
            model: Some(CANDIDATE.into()),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        },
        None,
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("poisoned"),
        "marker deletion cannot restore an interrupted record"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(windows, ignore = "requires EVORCH_TEST_CHECKER and machine Git")]
async fn incomplete_candidate_poison_blocks_later_trials_without_snapshot_or_verifier() {
    let root = test_support::files::long_tempdir().unwrap();
    let mock = StreamingMockOpenAi::spawn_with_models(
        vec![
            call(
                "delegate",
                MODEL,
                "delegate",
                json!({"target":{"role":"worker","category":"quick"},"prompt":"Inspect the answer"}),
            ),
            text("worker", MODEL, "local complete"),
            text("root", MODEL, "full complete"),
            call(
                "side-channel",
                CANDIDATE,
                "send",
                json!({"target":"run-1","message":"Need parent state"}),
            ),
        ],
        mock_openai::WriteMode::default(),
        vec![MODEL.into(), CANDIDATE.into()],
    );
    let spec = fixture(root.path(), &mock.base_url());
    let output = root.path().join("record");
    record(
        &spec,
        &output,
        Some(root.path().join("user")),
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap();
    let candidate = ModelPreference {
        profile: "local".into(),
        model: Some(CANDIDATE.into()),
        reasoning_effort: None,
        daybreak: Default::default(),
        speed: Default::default(),
    };
    let trial = replay(
        &output,
        "unsupported",
        candidate.clone(),
        None,
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap();
    assert_eq!(trial.phase, AgentRunPhase::Error);
    assert!(trial.error.as_deref().unwrap().contains("side-channel"));
    assert!(trial.diff.is_empty());
    assert!(trial.evaluation.output.contains("verification skipped"));
    assert!(output.join("trials/unsupported/events.json").is_file());
    assert!(read_report(&output).unwrap().baseline.poisoned.is_some());
    std::fs::remove_file(output.join("poisoned.json")).unwrap();
    assert!(
        replay(
            &output,
            "next",
            candidate,
            None,
            env(),
            ISOLATION,
            Some(catalog()),
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("poisoned")
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn executable_trusted_verifier_keeps_large_output_artifacts_after_temp_workspace_cleanup() {
    use std::os::unix::fs::PermissionsExt;
    const CHILD_FLAG: &str = "EVORCH_BENCHMARK_VERIFIER_ARTIFACT_FIXTURE";
    if std::env::var_os(CHILD_FLAG).is_none() {
        // Isolate the bounded output store without mutating process-global
        // environment in the other concurrent integration tests.
        let output_store = tempfile::tempdir().unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "executable_trusted_verifier_keeps_large_output_artifacts_after_temp_workspace_cleanup",
                "--nocapture",
            ])
            .env(CHILD_FLAG, "1")
            .env("EVORCH_OUTPUT_DIR", output_store.path())
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
        return;
    }
    let root = test_support::files::long_tempdir().unwrap();
    let mock = StreamingMockOpenAi::spawn_with_models(
        vec![
            call(
                "delegate",
                MODEL,
                "delegate",
                json!({"target":{"role":"worker","category":"quick"},"prompt":"Inspect the answer"}),
            ),
            text("worker", MODEL, "local complete"),
            text("root", MODEL, "full complete"),
        ],
        mock_openai::WriteMode::default(),
        vec![MODEL.into(), CANDIDATE.into()],
    );
    let spec = fixture(root.path(), &mock.base_url());
    let script = root.path().join("fixture/verify.sh");
    std::fs::write(&script, "#!/bin/sh\ni=0\nwhile [ \"$i\" -lt 400 ]; do printf 'large-verifier-line-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\\n'; i=$((i + 1)); done\ngrep -qx 'initial checkpoint contents' answer.txt\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut task: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&spec).unwrap()).unwrap();
    task["verifier"]["program"] = json!("./verify.sh");
    task["verifier"]["args"] = json!([]);
    std::fs::write(&spec, serde_json::to_vec(&task).unwrap()).unwrap();
    let output = root.path().join("record");
    let baseline = record(
        &spec,
        &output,
        Some(root.path().join("user")),
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap();
    for trial in [&baseline.full, baseline.local.as_ref().unwrap()] {
        assert!(trial.evaluation.passed, "{}", trial.evaluation.output);
        let reference = trial
            .evaluation
            .output
            .split("[Output artifact: ")
            .nth(1)
            .unwrap_or_else(|| {
                panic!(
                    "expected durable verifier artifact: {}",
                    trial.evaluation.output
                )
            })
            .split(';')
            .next()
            .unwrap();
        let artifact = Path::new(reference);
        assert!(artifact.starts_with(output.join("verifier-artifacts")));
        assert!(
            artifact.is_file(),
            "published verifier reference must survive TempDir cleanup"
        );
        assert!(
            std::fs::read_to_string(artifact)
                .unwrap()
                .contains("large-verifier-line")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(windows, ignore = "requires EVORCH_TEST_CHECKER and machine Git")]
async fn failed_nonselected_delegate_poison_survives_parent_recovery_and_selected_success() {
    use std::io::Write;
    let root = test_support::files::long_tempdir().unwrap();
    let failed = StreamingMockOpenAi::spawn_with_models(
        vec![],
        mock_openai::WriteMode::default(),
        vec![MODEL.into()],
    );
    let mock = StreamingMockOpenAi::spawn_with_models(
        vec![
            call(
                "delegate-explorer",
                MODEL,
                "delegate",
                json!({"target":{"role":"explorer"},"prompt":"Explore first"}),
            ),
            call(
                "delegate-worker",
                MODEL,
                "delegate",
                json!({"target":{"role":"worker","category":"quick"},"prompt":"Continue after failed exploration"}),
            ),
            text("worker", MODEL, "selected leaf complete"),
            text("root", MODEL, "parent recovered and completed"),
        ],
        mock_openai::WriteMode::default(),
        vec![MODEL.into(), CANDIDATE.into()],
    );
    let spec = fixture(root.path(), &mock.base_url());
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(root.path().join("user").join("config.toml"))
        .unwrap();
    writeln!(config, "\n[providers.failed]\ntype = \"openai-compatible\"\nbase_url = \"{}\"\napi_key_env = \"{KEY_ENV}\"\nmodels = [\"{MODEL}\"]\ndefault_model = \"{MODEL}\"\n[[routing.routes.explorer]]\nprofile = \"failed\"", failed.base_url()).unwrap();
    let output = root.path().join("record");
    let baseline = record(
        &spec,
        &output,
        Some(root.path().join("user")),
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap();
    assert_eq!(baseline.full.phase, AgentRunPhase::Done);
    assert_eq!(baseline.local.as_ref().unwrap().phase, AgentRunPhase::Done);
    assert!(
        baseline
            .poisoned
            .as_deref()
            .unwrap()
            .contains("run-2 Error")
    );
    assert!(baseline.full.diff.is_empty());
    assert!(
        baseline
            .full
            .evaluation
            .output
            .contains("verification skipped")
    );
    assert!(
        replay(
            &output,
            "unsafe",
            ModelPreference {
                profile: "local".into(),
                model: Some(CANDIDATE.into()),
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            },
            None,
            env(),
            ISOLATION,
            Some(catalog()),
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("poisoned")
    );
}

#[tokio::test]
async fn report_and_replay_accept_legacy_oracle_baseline_selector() {
    let dir = tempfile::tempdir().unwrap();
    let directory = dir.path().canonicalize().unwrap();
    #[cfg(windows)]
    let directory = {
        let record = directory.join("record");
        windows_security::create_private(&record).unwrap();
        record
    };
    std::fs::create_dir(directory.join("workspace")).unwrap();
    // No checkpoint is needed to verify replay reaches its normal admission
    // checks after decoding the same baseline consumed by report.
    let legacy = json!({
        "version": 1,
        "spec": {
            "fixture_dir": directory.join("workspace"), "root_prompt": "Compare options",
            "target": {"role": "oracle", "category": null, "occurrence": 1},
            "verifier": {"program": "sh", "args": [], "protected_paths": ["verify.sh"], "allowed_changed_paths": ["answer.txt"]},
            "budget": {"max_tokens": 1000, "max_tool_calls": 20, "timeout_seconds": 300}
        },
        "workspace": directory.join("workspace"), "user_config_dir": null,
        "initial_snapshot": "unused", "checkpoint_snapshot": null, "checkpoint": null, "local": null,
        "full": {
            "name": "baseline", "candidate": null, "phase": "Done", "final_text": "advice", "error": null, "diff": "",
            "metrics": {"input_tokens": 0, "output_tokens": 0, "cache_read_tokens": 0, "cache_write_tokens": 0, "elapsed_ms": 0, "cost": null},
            "evaluation": {"passed": true, "output": "", "verifier_tampered": [], "unexpected_changes": []}
        },
        "protected": {}, "original_files": {}, "poisoned": null
    });
    #[cfg(unix)]
    std::fs::write(directory.join("baseline.json"), legacy.to_string()).unwrap();
    #[cfg(windows)]
    windows_security::replace_private_if(
        &directory,
        Path::new("baseline.json"),
        legacy.to_string().as_bytes(),
        || true,
    )
    .unwrap();
    let report = read_report(&directory).unwrap();
    assert_eq!(report.baseline.spec.target.role, runtime::Role::Advisor);
    assert_eq!(
        serde_json::to_value(&report).unwrap()["baseline"]["spec"]["target"]["role"],
        "advisor"
    );
    let error = replay(
        &directory,
        "candidate",
        ModelPreference {
            profile: "unused".into(),
            model: None,
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        },
        None,
        env(),
        ISOLATION,
        Some(catalog()),
    )
    .await
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("baseline did not capture the selected delegation"),
        "{error}"
    );
}
