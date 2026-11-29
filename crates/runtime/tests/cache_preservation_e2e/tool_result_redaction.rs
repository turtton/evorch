use super::*;
use event_bus::ToolEvent;

#[derive(Default)]
struct NextTool {
    entered: Notify,
    release: Notify,
}

#[async_trait::async_trait]
impl Tool for NextTool {
    fn name(&self) -> &'static str {
        "grep"
    }

    fn schema(&self) -> Value {
        json!({"type":"object", "properties":{}})
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }

    async fn execute(&self, _: Value) -> Result<ToolResult, ToolError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(ToolResult::success("safe check"))
    }
}

#[tokio::test]
async fn redacted_read_is_replayed_exactly_and_run_continues() {
    let file_dir = tempfile::tempdir().unwrap();
    let path = file_dir.path().join("fixture.txt");
    let fixture = ["gh", "p_", &"a".repeat(36)].concat();
    let file_text = format!("before\n{fixture}\nafter\n");
    std::fs::write(&path, &file_text).unwrap();
    let next_tool = Arc::new(NextTool::default());
    let mut harness = harness_with_tools(
        vec![
            ScriptedResponse::tool_call(
                "first",
                MODEL,
                0,
                "read-call",
                "read",
                [json!({"path":path}).to_string()],
            ),
            ScriptedResponse::tool_call("second", MODEL, 0, "check-call", "grep", ["{}"]),
            text_response("Done checking."),
        ],
        1_000_000,
        Arc::new(tools::Read),
        vec![next_tool.clone()],
    );
    let config = storage::StorageConfig {
        db_path: harness._directory.path().join("redaction.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    harness.runtime = harness
        .runtime
        .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    let project = RunConfig {
        project_root: Some(file_dir.path().to_owned()),
        ..RunConfig::default()
    };
    let run = harness
        .runtime
        .delegate_chat(
            "redacted-read",
            Role::Worker,
            "Read the fixture, then check.".into(),
            project.clone(),
        )
        .unwrap();
    let run_id = run.to_string();
    let mut events = Vec::new();
    loop {
        tokio::select! {
            () = next_tool.entered.notified() => break,
            event = harness.receiver.recv() => {
                let event = event.unwrap();
                if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id: id, to, reason, ..
                }) = &event.kind
                    && id == &run_id
                    && matches!(to, AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped)
                {
                    let rejected = reason.as_deref().is_some_and(|reason|
                        reason.contains("secret guard rejected resume intent"));
                    let requests = chat_requests(&harness).len();
                    let started = reason.as_deref().is_some_and(|reason| reason.contains("Cannot record tool intent"));
                    let provider = reason.as_deref().is_some_and(|reason| reason.to_lowercase().contains("provider"));
                    panic!("terminated before dispatching the second tool: {to:?} (requests: {requests}; exact replay rejected: {rejected}; tool intent: {started}; provider: {provider})");
                }
                events.push(event);
            }
        }
    }

    let db = storage::Database::open(&config).unwrap();
    let intent = db.resume_intent(&run_id).unwrap().unwrap();
    assert!(
        !intent.payload.contains(&fixture),
        "raw bytes in active replay intent"
    );
    let intent_json: Value = serde_json::from_str(&intent.payload).unwrap();
    assert_eq!(intent_json["active"], true);
    let replay_messages = intent_json
        .pointer("/provider_input/request/messages")
        .and_then(Value::as_array)
        .unwrap();
    let replay_parts = canonical_read_parts(replay_messages);
    let mut invalid = intent.clone();
    invalid.payload = intent.payload.replace("[REDACTED:github-token]", &fixture);
    assert!(matches!(
        storage
            .handle()
            .save_resume_intent(invalid, Some(intent.incarnation)),
        Err(storage::StorageError::ReplaySecretDetected { .. })
    ));
    next_tool.release.notify_one();

    events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Done).await);
    assert_eq!(
        harness.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Done
    );
    let snapshot = db.run_context(&run_id).unwrap().unwrap();
    assert!(
        !snapshot.messages_json.contains(&fixture),
        "raw bytes in run snapshot"
    );
    let snapshot_messages: Vec<Value> = serde_json::from_str(&snapshot.messages_json).unwrap();
    assert_eq!(canonical_read_parts(&snapshot_messages), replay_parts);

    let live = events
        .iter()
        .find(|event| read_output(event).is_some())
        .unwrap();
    assert!(
        read_output(live).unwrap() == file_text,
        "owner live output changed"
    );
    recorder::storage_bridge::StorageBridge::new(storage.handle(), "read-redaction")
        .handle_event(live)
        .unwrap();
    let stored = db.events_all_ordered().unwrap();
    let saved = stored
        .iter()
        .find_map(|row| read_output(&row.event))
        .unwrap();
    assert!(!saved.contains(&fixture), "raw bytes in event copy");
    assert!(saved.contains("[REDACTED:github-token]"));

    let requests = chat_requests(&harness);
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .iter()
            .all(|body| !body.to_string().contains(&fixture)),
        "raw bytes in provider request"
    );
    let second = requests[1]["messages"].as_array().unwrap();
    let third = requests[2]["messages"].as_array().unwrap();
    assert!(third.len() > second.len() && third.starts_with(second));
    assert_append_only(CacheProtocol::OpenAi, &requests[1], &requests[2]).unwrap();
    let parts = second
        .iter()
        .find(|message| message["tool_call_id"] == "read-call")
        .unwrap()["content"]
        .as_array()
        .unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["text"], "before\n[REDACTED:github-token]\nafter\n");
    let notice = parts[1]["text"].as_str().unwrap();
    assert!(notice.contains("redacted") && notice.contains("strategy"));
    for (part, canonical) in parts.iter().zip(replay_parts) {
        assert_eq!(part["text"], canonical["text"]);
    }
    verify_trace(&harness, run, &events, 0);

    harness.mock.enqueue([
        ScriptedResponse::tool_call(
            "inspect",
            MODEL,
            0,
            "read-thread",
            "thread_read",
            [json!({"thread":"redacted-read", "view":"messages", "run":run_id}).to_string()],
        ),
        ScriptedResponse::tool_call(
            "search",
            MODEL,
            0,
            "grep-thread",
            "thread_grep",
            [json!({"thread":"redacted-read", "pattern":"[REDACTED:github-token]", "kinds":["tool_result"]}).to_string()],
        ),
        text_response("Done inspecting."),
    ]);
    let audit = harness
        .runtime
        .delegate_chat(
            "redaction-audit",
            Role::Worker,
            "Inspect the saved result.".into(),
            project,
        )
        .unwrap();
    assert_eq!(harness.runtime.wait(audit).await, Ok(AgentRunPhase::Done));
    let requests = chat_requests(&harness);
    assert_eq!(requests.len(), 6);
    for (request, call_id) in [(&requests[4], "read-thread"), (&requests[5], "grep-thread")] {
        assert!(!request.to_string().contains(&fixture));
        let content = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["tool_call_id"] == call_id)
            .unwrap()["content"]
            .as_str()
            .expect("a saved redaction marker does not add a second notice");
        assert!(
            content.contains("[REDACTED:github-token]"),
            "no redacted result material in {call_id}"
        );
    }
}

fn canonical_read_parts(messages: &[Value]) -> &[Value] {
    messages
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .find(|block| block["tool_call_id"] == "read-call")
        .unwrap()["content"]
        .as_array()
        .unwrap()
}

fn read_output(event: &Event) -> Option<&str> {
    match &event.kind {
        EventKind::Tool(ToolEvent::ToolCompleted {
            call_id, output, ..
        }) if call_id == "read-call" => output.as_deref(),
        _ => None,
    }
}

#[tokio::test]
async fn run_js_notifies_even_when_the_program_discards_the_child_value() {
    use tools::tools::run_js::WorkerLauncher;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("child.txt");
    let fixture = ["gh", "p_", &"a".repeat(36)].concat();
    std::fs::write(&path, &fixture).unwrap();
    let call = json!({"type":"tool_call","id":1,"name":"read","args":{"path":path}});
    let program = format!(
        r#"read -r run
printf '%s\n' '{call}'
IFS= read -r child
case "$child" in
  *'{fixture}'*) printf '%s\n' '{{"type":"done","value":"child contained raw data"}}';;
  *'[REDACTED:github-token]'*) printf '%s\n' '{{"type":"done","value":"discarded"}}';;
  *) printf '%s\n' '{{"type":"done","value":"child was not protected"}}';;
esac"#
    );
    let launcher = WorkerLauncher::injected(
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
        "sh".into(),
        vec!["-c".into(), program],
    );
    let mut harness = harness_with_config(
        vec![
            ScriptedResponse::tool_call(
                "js",
                MODEL,
                0,
                "js-call",
                "run_js",
                [json!({"code":"/* mock worker */"}).to_string()],
            ),
            text_response("done"),
        ],
        1_000_000,
        Arc::new(tools::Read),
        vec![Arc::new(tools::RunJs::with_launcher(launcher))],
        None,
        0.5,
        |config| {
            config.tools.run_js.enabled = true;
            config.tools.run_js.scopes.push("worker".into());
        },
    );
    let run = harness.runtime.delegate_background(
        Role::Worker,
        "Run the program.".into(),
        RunConfig::default(),
    );
    through_phase(&mut harness.receiver, run, AgentRunPhase::Done).await;
    let requests = chat_requests(&harness);
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| !request.to_string().contains(&fixture))
    );
    let parts = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["tool_call_id"] == "js-call")
        .unwrap()["content"]
        .as_array()
        .unwrap();
    assert_eq!(parts.len(), 2);
    let body = parts[0]["text"].as_str().unwrap();
    assert!(body.contains("discarded"));
    assert!(!body.contains("[REDACTED:"));
    assert!(
        parts[1]["text"]
            .as_str()
            .unwrap()
            .contains("not the original values")
    );
    assert_append_only(CacheProtocol::OpenAi, &requests[0], &requests[1]).unwrap();
}
