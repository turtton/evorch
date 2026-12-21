//! Tool loops through the installed CLI, resident Core and real project tools.
//! The mock cannot know the marker. Verify its actual second input and
//! the Core's cache accounting independently of the final CLI answer.
use super::*;
use mock_openai::{
    ScriptedResponse, StreamingMockOpenAi,
    cache_contract::{CacheProtocol, assert_append_only},
};
use serde_json::{Value, json};
use std::{fs, time::SystemTime};
use workspace_state::{ProjectId, SidebarState, TrustState};

#[path = "agent/replay.rs"]
mod replay;

const MODEL: &str = "mock-model";
const ANSWER: &str = "Packaged agent finished.";
const FILE: &str = "src/example.rs";
const OLD: &str = "const SIZE: usize = 7;";
const NEW: &str = "const SIZE: usize = 9;";

struct Call {
    id: &'static str,
    name: &'static str,
    args: Value,
}

fn configure(desktop: &Desktop<'_>, project: &Path, endpoint: &str, role: &str) {
    let mut sidebar = SidebarState::default();
    let id = ProjectId::new("example");
    sidebar.add_project(id.clone(), "Example", project).unwrap();
    sidebar
        .set_project_trust(&id, TrustState::Approved)
        .unwrap();
    fs::write(
        desktop.config.join("sidebar.json"),
        serde_json::to_vec(&sidebar).unwrap(),
    )
    .unwrap();
    // Exercise only the foreground agent. The Worker quick route would
    // otherwise start an independent lesson request after completion.
    let settings = if role == "worker" {
        r#"
[self_improvement]
enabled = true
collect_lessons = false
collect_diagnostics = false
auto_on_boundaries = false
"#
    } else {
        ""
    };
    fs::write(
        desktop.config.join("config.toml"),
        format!(
            r#"
[providers.local]
type = "openai-compatible"
base_url = "{endpoint}"
api_key_env = "EVORCH_TEST_KEY"
models = ["{MODEL}"]
default_model = "{MODEL}"
[[routing.routes.{role}]]
profile = "local"
[compaction]
context_window_tokens = 1000000
{settings}
"#
        ),
    )
    .unwrap();

    // Keep both startup model selection and the resident catalog service
    // offline. Only the local mock has a provider route.
    let fetched = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    for path in [
        desktop.config.join("catalog"),
        desktop.root.join("cache/evorch"),
    ] {
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("models-dev.json"), json!({
            "fetched_at": fetched,
            "api":{"openai":{"models":{(MODEL):{"id":MODEL,"limit":{"context":1000000,"output":8192}}}}}
        }).to_string()).unwrap();
    }
}

fn verify_wire(
    mock: &StreamingMockOpenAi,
    marker: &str,
    prompt: &str,
    expected: &[Call],
) -> Vec<String> {
    let requests: Vec<_> = mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .collect();
    assert_eq!(mock.remaining_scripts(), 0);
    verify_loop(&requests, marker, prompt, expected)
}

fn verify_loop(
    requests: &[mock_openai::RecordedRequest],
    marker: &str,
    prompt: &str,
    expected: &[Call],
) -> Vec<String> {
    assert_eq!(requests.len(), expected.len() + 1);
    for request in requests {
        assert_eq!(request.path, "/v1/chat/completions");
        assert_eq!(request.body["model"], MODEL);
    }
    let first = &requests[0].body;
    assert!(first["messages"].to_string().contains(prompt));
    assert!(!first.to_string().contains(marker));
    let tools = first["tools"].as_array().unwrap();
    #[cfg(windows)]
    if expected.iter().any(|call| call.name == "shell") {
        let shell = tools
            .iter()
            .find(|spec| spec["function"]["name"] == "shell")
            .unwrap();
        let description = shell["function"]["description"].as_str().unwrap();
        assert!(
            description.contains("fd -e rs | rg tests -"),
            "{description}"
        );
    }
    let mut results = Vec::new();
    for (pair, call) in requests.windows(2).zip(expected) {
        assert!(
            tools
                .iter()
                .any(|spec| spec["function"]["name"] == call.name),
            "missing {}",
            call.name
        );
        let (before, after) = (&pair[0].body, &pair[1].body);
        assert_append_only(CacheProtocol::OpenAi, before, after).unwrap();
        let count = before["messages"].as_array().unwrap().len();
        let tail = &after["messages"].as_array().unwrap()[count..];
        let [assistant, result] = tail else {
            panic!("expected exactly one assistant tool call and one tool result");
        };
        assert_eq!(assistant["role"], "assistant");
        assert!(!assistant.to_string().contains(marker));
        let calls = assistant["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["id"], call.id);
        assert_eq!(calls[0]["function"]["name"], call.name);
        let args: Value =
            serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args, call.args);
        assert_eq!(result["role"], "tool");
        assert_eq!(result["tool_call_id"], call.id);
        results.push(result["content"].as_str().unwrap().to_owned());
    }
    results
}

fn verify_usage(config: &Path, requests: usize) {
    let db = rusqlite::Connection::open_with_flags(
        config.join("evorch-events.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let background: u64 = db
        .query_row("SELECT COUNT(*) FROM learning_jobs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        background, 0,
        "packaged fixture must not start a learning job"
    );
    let rows = usage(&db);
    assert_eq!(rows[0].2, 0);
    assert_reuse(&rows, requests);
}

fn usage(db: &rusqlite::Connection) -> Vec<(String, u64, u64)> {
    let mut stmt = db.prepare(
        "SELECT run_id, input_tokens, cache_read_tokens FROM usage_requests WHERE model=?1 AND status='ok' ORDER BY at_ns, rowid"
    ).unwrap();
    stmt.query_map([MODEL], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, u64>(1)?,
            row.get::<_, u64>(2)?,
        ))
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

fn assert_reuse(rows: &[(String, u64, u64)], requests: usize) {
    assert_eq!(rows.len(), requests, "{rows:?}");
    assert!(!rows[0].0.is_empty());
    assert!(rows[0].1 > rows[0].2);
    for pair in rows.windows(2) {
        assert_eq!(pair[0].0, pair[1].0);
        assert!(pair[1].1 > pair[0].1);
        assert_eq!(pair[1].2, pair[0].1);
    }
    eprintln!("Packaged CLI agent verified {requests} requests with cache usage: {rows:?}");
}

async fn run_agent(
    desktop: &Desktop<'_>,
    project: &Path,
    role: &str,
    prompt: &str,
    marker: &str,
    calls: &[Call],
) -> Vec<String> {
    let responses = agent_turn(calls);
    let mock =
        StreamingMockOpenAi::spawn_with_prompt_cache_models(responses, vec![MODEL.to_owned()]);
    configure(desktop, project, &mock.base_url(), role);
    let mut server = desktop.command("evorch-core");
    server.env("EVORCH_TEST_KEY", "offline-test-key");
    let core = desktop.start(server).await;
    let output = record(desktop, project, role, prompt).await;
    desktop.stop(core).await;
    assert_eq!(output, ANSWER);
    let results = verify_wire(&mock, marker, prompt, calls);
    verify_usage(desktop.config, calls.len() + 1);
    results
}

fn agent_turn(calls: &[Call]) -> Vec<ScriptedResponse> {
    let mut responses: Vec<_> = calls
        .iter()
        .map(|call| {
            ScriptedResponse::tool_call(
                call.name,
                MODEL,
                0,
                call.id,
                call.name,
                [call.args.to_string()],
            )
        })
        .collect();
    responses.push(ScriptedResponse::text_stream("done", MODEL, [ANSWER]));
    responses
}

async fn record(desktop: &Desktop<'_>, project: &Path, role: &str, prompt: &str) -> String {
    let output = timeout(
        Duration::from_secs(60),
        desktop
            .command("evorch")
            .args(["run", "--project"])
            .arg(project)
            .args(["--role", role, "--prompt", prompt, "--user-config"])
            .arg(desktop.config)
            .output(),
    )
    .await;
    let output = output.expect("packaged agent run timed out").unwrap();
    assert!(
        output.status.success(),
        "CLI: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

fn sentinel(root: &Path) -> String {
    let nonce = tempfile::tempdir_in(root).unwrap();
    format!(
        "sentinel-{}",
        nonce.path().file_name().unwrap().to_str().unwrap()
    )
}

#[tokio::test]
#[ignore = "requires a packaged CLI and Core in EVORCH_TEST_DESKTOP"]
async fn packaged_agent_reads_the_project_and_reuses_the_prompt_prefix() {
    let (bin, root, config) = install();
    let desktop = Desktop {
        bin: &bin,
        root: root.path(),
        config: &config,
    };
    let project = desktop.root.join("project").canonicalize().unwrap();
    let marker = sentinel(root.path());
    fs::write(project.join("marker.txt"), &marker).unwrap();
    let command = if cfg!(windows) {
        "type marker.txt"
    } else {
        "cat marker.txt"
    };
    let results = run_agent(
        &desktop,
        &project,
        "reviewer",
        "Inspect the marker file using the isolated shell.",
        &marker,
        &[
            Call {
                id: "call-marker",
                name: "shell",
                args: json!({"command":command}),
            },
            #[cfg(windows)]
            Call {
                id: "call-search",
                name: "shell",
                args: json!({"command":"rg -n sentinel- marker.txt"}),
            },
        ],
    )
    .await;
    #[cfg(windows)]
    assert!(
        results[1].contains("exit_code: 0") && results[1].contains(&format!("1:{marker}")),
        "search result: {}",
        results[1]
    );
    let content = &results[0];
    assert!(
        content.contains("exit_code: 0") && content.contains(&marker),
        "shell result: {content}"
    );
    assert_eq!(
        fs::read_to_string(project.join("marker.txt")).unwrap(),
        marker
    );
}

// Only synthetic input reaches host Git, before the Core starts. The
// packaged agent has neither this PATH nor the fixture's Git environment.
async fn track_source(project: &Path, commit: bool) {
    #[cfg(windows)]
    let git = {
        let exe = PathBuf::from(std::env::var_os("ProgramFiles").unwrap()).join(r"Git\cmd\git.exe");
        windows_security::validate_installation(&exe).unwrap();
        exe
    };
    #[cfg(unix)]
    let git = PathBuf::from("/usr/bin/git");
    let mut setup = vec![
        &["init", "--template="][..],
        &["config", "core.autocrlf", "false"],
        &["config", "core.filemode", "false"],
        &["add", "--", FILE],
    ];
    if commit {
        setup.push(&[
            "-c",
            "user.name=Workspace",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "initial",
        ]);
    }
    for args in setup {
        let mut command = Command::new(&git);
        command.env_clear();
        #[cfg(windows)]
        for key in ["SystemRoot", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let output = timeout(
            Duration::from_secs(15),
            command
                .current_dir(project)
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .env("HOME", project)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_ATTR_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", project.join("empty"))
                .args(args)
                .output(),
        )
        .await
        .expect("fixture Git timeout")
        .unwrap();
        assert!(
            output.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[tokio::test]
#[ignore = "requires a packaged CLI, Core and Git backend in EVORCH_TEST_DESKTOP"]
async fn packaged_worker_edits_source_and_verifies_the_git_patch() {
    let (bin, root, config) = install();
    let desktop = Desktop {
        bin: &bin,
        root: root.path(),
        config: &config,
    };
    let project = desktop.root.join("project").canonicalize().unwrap();
    let marker = sentinel(root.path());
    fs::create_dir(project.join("src")).unwrap();
    fs::write(project.join(FILE), format!("// {marker}\n{OLD}\n")).unwrap();
    track_source(&project, false).await;
    let index = project.join(".git/index");
    let before = fs::read(&index).unwrap();
    let results = run_agent(
        &desktop,
        &project,
        "worker",
        "Read src/example.rs, set SIZE to 9 and inspect the Git diff.",
        &marker,
        &[
            Call {
                id: "call-read",
                name: "read",
                args: json!({"path":FILE}),
            },
            Call {
                id: "call-edit",
                name: "edit",
                args: json!({"path":FILE,"old_string":OLD,"new_string":NEW}),
            },
            Call {
                id: "call-diff",
                name: "git_diff",
                args: json!({"path":FILE}),
            },
            #[cfg(windows)]
            Call {
                id: "call-shell-diff",
                name: "shell",
                args: json!({"command":"git diff"}),
            },
            #[cfg(windows)]
            Call {
                id: "call-shell-files",
                name: "shell",
                args: json!({"command":"git ls-files","cwd":"src"}),
            },
            #[cfg(windows)]
            Call {
                id: "call-shell-index",
                name: "shell",
                args: json!({"command":"git diff --cached","cwd":"src"}),
            },
            #[cfg(windows)]
            Call {
                id: "call-shell-file",
                name: "shell",
                args: json!({"command":"git diff -- example.rs","cwd":"src"}),
            },
            #[cfg(windows)]
            Call {
                id: "call-shell-staged-file",
                name: "shell",
                args: json!({"command":"git diff --staged --no-renames -- src/example.rs"}),
            },
            #[cfg(windows)]
            Call {
                id: "call-shell-empty",
                name: "shell",
                args: json!({"command":"git diff --cached -- missing"}),
            },
        ],
    )
    .await;
    let read = &results[0];
    assert!(read.contains(&marker) && read.contains(OLD), "read: {read}");
    #[cfg(windows)]
    {
        assert!(
            results[3].contains("exit_code: 0") && results[3].contains(&format!("-{OLD}\n+{NEW}")),
            "{}",
            results[3]
        );
        assert!(
            results[4].contains("exit_code: 0")
                && results[4].contains("example.rs")
                && !results[4].contains(FILE),
            "{}",
            results[4]
        );
        assert!(
            results[5].contains("exit_code: 0")
                && results[5].contains(&format!("+{OLD}"))
                && !results[5].contains(NEW),
            "{}",
            results[5]
        );
        for (index, fragment) in [(6, format!("-{OLD}\n+{NEW}")), (7, format!("+{OLD}"))] {
            let selected = &results[index];
            assert!(
                selected.contains("exit_code: 0")
                    && selected.contains(&format!("diff --git a/{FILE} b/{FILE}"))
                    && selected.contains(&fragment),
                "{selected}"
            );
        }
        assert!(
            results[8].contains("exit_code: 0") && !results[8].contains("diff --git"),
            "{}",
            results[8]
        );
    }
    for diff in &results[1..3] {
        assert!(diff.contains(&format!("-{OLD}\n+{NEW}")), "change: {diff}");
    }
    let patch = &results[2];
    assert!(
        patch.contains(&format!("diff --git a/{FILE} b/{FILE}"))
            && patch.contains(&format!(" // {marker}")),
        "Git patch: {patch}"
    );
    assert_eq!(
        fs::read_to_string(project.join(FILE)).unwrap(),
        format!("// {marker}\n{NEW}\n")
    );
    assert_eq!(fs::read(index).unwrap(), before);
    assert!(!project.join(".git/index.lock").exists());
}
