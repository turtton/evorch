//! Two turns through the installed CLI, resident Core and isolated shell.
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

const MODEL: &str = "mock-model";
const PROMPT: &str = "Inspect the marker file using the isolated shell.";
const ANSWER: &str = "Packaged agent finished.";
const CALL: &str = "call-marker";

fn configure(desktop: &Desktop<'_>, project: &Path, endpoint: &str) {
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
    // A reviewer can use the isolated shell. A worker route would also
    // enable independent automatic learning requests after completion.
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
[[routing.routes.reviewer]]
profile = "local"
[compaction]
context_window_tokens = 1000000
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

fn verify_wire(mock: &StreamingMockOpenAi, marker: &str, command: &str) {
    let requests: Vec<_> = mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .collect();
    assert_eq!(requests.len(), 2);
    assert_eq!(mock.remaining_scripts(), 0);
    for request in &requests {
        assert_eq!(request.path, "/v1/chat/completions");
        assert_eq!(request.body["model"], MODEL);
    }
    let first = &requests[0].body;
    let second = &requests[1].body;
    assert!(
        first["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|spec| spec["function"]["name"] == "shell")
    );
    assert!(first["messages"].to_string().contains(PROMPT));
    assert!(!first.to_string().contains(marker));
    assert_append_only(CacheProtocol::OpenAi, first, second).unwrap();
    let count = first["messages"].as_array().unwrap().len();
    let tail = &second["messages"].as_array().unwrap()[count..];
    let [assistant, result] = tail else {
        panic!("expected exactly one assistant tool call and one shell result");
    };
    assert_eq!(assistant["role"], "assistant");
    assert!(!assistant.to_string().contains(marker));
    let calls = assistant["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["id"], CALL);
    assert_eq!(calls[0]["function"]["name"], "shell");
    let args: Value =
        serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(args, json!({"command":command}));
    assert_eq!(result["role"], "tool");
    assert_eq!(result["tool_call_id"], CALL);
    let content = result["content"].as_str().unwrap();
    assert!(
        content.contains("exit_code: 0") && content.contains(marker),
        "shell result: {content}"
    );
}

fn verify_usage(config: &Path) {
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
        "reviewer fixture must not start a learning job"
    );
    let mut stmt = db.prepare(
        "SELECT run_id, input_tokens, cache_read_tokens FROM usage_requests WHERE model=?1 AND status='ok' ORDER BY at_ns, rowid"
    ).unwrap();
    let rows = stmt
        .query_map([MODEL], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u64>(1)?,
                row.get::<_, u64>(2)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    let (first, second) = (&rows[0], &rows[1]);
    assert!(!first.0.is_empty());
    assert_eq!(first.0, second.0);
    assert!(first.1 > 0);
    assert_eq!(first.2, 0);
    assert_eq!(second.2, first.1);
    eprintln!(
        "Packaged CLI agent verified isolated shell output and {} cached input tokens",
        second.2
    );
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
    let nonce = tempfile::tempdir_in(root.path()).unwrap();
    let marker = format!(
        "sentinel-{}",
        nonce.path().file_name().unwrap().to_str().unwrap()
    );
    fs::write(project.join("marker.txt"), &marker).unwrap();
    let command = if cfg!(windows) {
        "type marker.txt"
    } else {
        "cat marker.txt"
    };
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            ScriptedResponse::tool_call(
                "check",
                MODEL,
                0,
                CALL,
                "shell",
                [json!({"command":command}).to_string()],
            ),
            ScriptedResponse::text_stream("done", MODEL, [ANSWER]),
        ],
        vec![MODEL.to_owned()],
    );
    configure(&desktop, &project, &mock.base_url());
    let mut server = desktop.command("evorch-core");
    server.env("EVORCH_TEST_KEY", "offline-test-key");
    let core = desktop.start(server).await;
    let output = timeout(
        Duration::from_secs(60),
        desktop
            .command("evorch")
            .args(["run", "--project"])
            .arg(&project)
            .args(["--role", "reviewer", "--prompt", PROMPT, "--user-config"])
            .arg(&config)
            .output(),
    )
    .await;
    desktop.stop(core).await;
    let output = output.expect("packaged agent run timed out").unwrap();
    assert!(
        output.status.success(),
        "CLI: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim_end(), ANSWER);
    verify_wire(&mock, &marker, command);
    verify_usage(&config);
    assert_eq!(
        fs::read_to_string(project.join("marker.txt")).unwrap(),
        marker
    );
}
