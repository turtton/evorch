//! The new explicit critical route must leave the main agent's cache untouched.
use super::*;
use event_bus::{AgentRunPhase, EventKind, ProviderEvent};
use runtime::{AgentRuntime, RunConfig};
use std::sync::Arc;

#[tokio::test]
async fn explicit_shell_review_keeps_the_wire_prefix_and_reuses_the_input_cache() {
    const CRITICAL: &str = r#"{"approve":true,"reason":"explicit user permission","risk_level":"critical","authorization_level":"high","procedure_step":"none","authorization_basis":"explicit_permission","authorization_refs":[0],"scope_match":"full"}"#;
    let command = |cwd: &str| {
        json!({"command":"pwd", "cwd":cwd, "sandbox_access":"unsandboxed", "justification":"run the requested command"}).to_string()
    };
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            ScriptedResponse::tool_call("one", MODEL, 0, "one", "shell", [command("a")]),
            ScriptedResponse::text_stream("review-one", MODEL, [CRITICAL]),
            ScriptedResponse::tool_call("two", MODEL, 0, "two", "shell", [command("b")]),
            ScriptedResponse::text_stream("review-two", MODEL, [CRITICAL]),
            ScriptedResponse::text_stream("done", MODEL, ["done"]),
        ],
        vec![MODEL.to_owned()],
    );
    let harness = harness(&mock.base_url(), false, Duration::from_secs(5));
    let bus = harness.bus.clone();
    let mut events = bus.subscribe();
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("a")).unwrap();
    std::fs::create_dir(root.path().join("b")).unwrap();
    let executor = Arc::new(tools::ToolExecutor::with_standard_tools(
        bus.clone(),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    ));
    executor.set_default_cwd(root.path().to_owned());
    let runtime = AgentRuntime::new(bus, executor.clone(), harness.model);
    runtime.set_sandbox_escalation(config::EscalationApproval::Auto, false);
    executor.set_shell_escalation(
        runtime.shell_escalation_gate(),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    );
    let run = runtime.delegate_chat("explicit-review-cache", Role::Worker,
        "I explicitly authorize running pwd with host access in subdirectories a and b of this temporary workspace.".into(), RunConfig::default()).unwrap();
    assert_eq!(runtime.wait(run).await, Ok(AgentRunPhase::Done));
    assert_eq!(mock.remaining_scripts(), 0);
    let requests: Vec<_> = mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == "/v1/chat/completions")
        .map(|r| r.body)
        .collect();
    assert_eq!(requests.len(), 5);
    let turns = [&requests[0], &requests[2], &requests[4]];
    for pair in turns.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, pair[0], pair[1]).unwrap();
        assert_eq!(pair[0]["tools"], pair[1]["tools"]);
        assert_eq!(pair[0]["messages"][0], pair[1]["messages"][0]);
    }
    let reviews = [&requests[1], &requests[3]];
    assert_eq!(reviews[0]["messages"][0], reviews[1]["messages"][0]);
    assert_eq!(reviews[0]["response_format"], reviews[1]["response_format"]);
    for (i, review) in reviews.iter().enumerate() {
        assert_schema(&review["response_format"]);
        let payload: Value =
            serde_json::from_str(review["messages"][1]["content"].as_str().unwrap()).unwrap();
        let cwd = root.path().join(if i == 0 { "a" } else { "b" });
        assert_eq!(payload["cwd"], json!(cwd));
        assert_eq!(payload["workspace_root"], json!(root.path()));
        assert_eq!(payload["access"], "host_unsandboxed");
        assert!(payload["context"]["project_rules"].is_null());
        assert!(payload["context"].get("loaded_skills").is_none());
        assert!(
            turns[i + 1]["messages"]
                .to_string()
                .contains(cwd.to_str().unwrap()),
            "the reviewed cwd is where the command actually ran"
        );
    }
    // These are derived from the real wire input, not canned cached-token fixtures.
    let mut usage = Vec::new();
    while usage.len() < 3 {
        if let EventKind::Provider(ProviderEvent::RequestCompleted {
            streaming: true,
            input_tokens,
            cache_read_tokens,
            ..
        }) = events.recv().await.unwrap().kind
        {
            usage.push((input_tokens, cache_read_tokens));
        }
    }
    for pair in usage.windows(2) {
        assert!(pair[0].0 > 0);
        assert_eq!(pair[1].1, pair[0].0);
    }
}

#[tokio::test]
async fn switching_auto_to_yolo_keeps_the_next_turns_wire_prefix_and_input_cache() {
    use config::EscalationApproval::{Auto, Yolo};
    use event_bus::{LifecycleEvent, ToolEvent};

    const FIRST: &str = "https://100.64.0.1/first";
    const SECOND: &str = "https://100.64.0.2/second";
    let tool = |id: &str, url: &str| {
        ScriptedResponse::tool_call(
            id,
            MODEL,
            0,
            id,
            "web_fetch",
            [json!({"url":url}).to_string()],
        )
    };
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            tool("first", FIRST),
            ScriptedResponse::text_stream("review", MODEL, [APPROVE]),
            ScriptedResponse::text_stream("first-done", MODEL, ["first done"]),
            tool("second", SECOND),
            ScriptedResponse::text_stream("second-done", MODEL, ["second done"]),
        ],
        vec![MODEL.to_owned()],
    );
    let harness = harness(&mock.base_url(), false, Duration::from_secs(5));
    let mut events = harness.bus.subscribe();
    let executor = Arc::new(
        tools::ToolExecutor::new(harness.bus.clone())
            .with_web_tools()
            .unwrap(),
    );
    let dir = tempfile::tempdir().unwrap();
    let storage_config = storage::StorageConfig {
        db_path: dir.path().join("events.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(storage_config.clone()).unwrap();
    let runtime = AgentRuntime::new(harness.bus, executor, harness.model)
        .with_run_store(runtime::RunStore::open(&storage_config, storage.handle()).unwrap());
    runtime.set_sandbox_escalation(Auto, false);
    let config = RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..RunConfig::default()
    };
    let run = runtime
        .delegate_chat(
            "mode-switch",
            Role::WebResearcher,
            format!("Fetch {FIRST}."),
            config.clone(),
        )
        .unwrap();
    let mut usage = Vec::new();
    for turn in 0..2 {
        loop {
            match events.recv().await.unwrap().kind {
                EventKind::Provider(ProviderEvent::RequestCompleted {
                    streaming: true,
                    input_tokens,
                    cache_read_tokens,
                    ..
                }) => usage.push((input_tokens, cache_read_tokens)),
                EventKind::Tool(ToolEvent::ApprovalRequested { .. }) => {
                    panic!("unexpected user approval")
                }
                EventKind::Lifecycle(LifecycleEvent::TurnCompleted { run_id, .. })
                    if run_id == run.to_string() =>
                {
                    break;
                }
                _ => {}
            }
        }
        if turn == 0 {
            runtime.set_sandbox_escalation(Yolo, false);
            runtime
                .continue_goal(run, format!("Now fetch {SECOND}."), config.clone())
                .unwrap();
        }
    }
    runtime.stop(run, runtime::StopScope::Subtree).unwrap();
    runtime.wait(run).await.unwrap();
    let requests: Vec<_> = mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == "/v1/chat/completions")
        .map(|r| r.body)
        .collect();
    assert_eq!(requests.len(), 5, "no review request in yolo");
    assert_review_schema(&requests[1]["response_format"], false);
    let main = [&requests[0], &requests[2], &requests[3], &requests[4]];
    for pair in main.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, pair[0], pair[1]).unwrap();
    }
    for (request, id, marker) in [
        (main[1], "first", "100.64.0.1"),
        (main[3], "second", "100.64.0.2"),
    ] {
        let result = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["tool_call_id"] == id)
            .unwrap();
        let content = result["content"].as_str().unwrap();
        assert!(
            content.contains("遮断対象 IP") && content.contains(marker),
            "{content}"
        );
    }
    assert_eq!(usage.len(), main.len());
    assert_eq!(usage[0].1, 0);
    for pair in usage.windows(2) {
        assert!(pair[0].0 > 0);
        assert_eq!(pair[1].1, pair[0].0);
    }
}
