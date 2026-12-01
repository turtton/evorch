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
    let bus = harness.runtime.event_bus();
    let mut persistence_feed = bus.subscribe_for_storage();
    let mut writer = recorder::storage_bridge::OwnedStorageBridge::spawn(
        bus,
        storage,
        |handle| recorder::storage_bridge::StorageBridge::new(handle, "read-redaction"),
        std::time::Duration::from_secs(1),
    )
    .unwrap();
    let handle = writer.handle();
    harness.runtime = harness
        .runtime
        .with_run_store(runtime::RunStore::open(&config, handle.clone()).unwrap());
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
        handle.save_resume_intent(invalid, Some(intent.incarnation)),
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

    let completion = |event| tool_output(event, &run_id, "read", "read-call", false);
    let live = events.iter().find_map(completion).unwrap();
    assert!(live == file_text, "owner live output changed");
    let expected = "before\n[REDACTED:github-token]\nafter\n";
    let delivered = persistence_feed.drain_pending_snapshot();
    let delivered = delivered.iter().find_map(completion);
    assert!(
        delivered == Some(expected),
        "storage subscriber did not receive the safe completion copy"
    );
    writer.flush().expect("flush subscribed storage bridge");
    let stored = db.events_all_ordered().unwrap();
    let saved = stored.iter().find_map(|row| completion(&row.event));
    assert!(
        saved == Some(expected),
        "missing or incorrect read completion in SQLite"
    );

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
    assert_eq!(parts[0]["text"], expected);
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

#[tokio::test]
async fn read_continuation_preserves_redaction_and_cache_prefix() {
    const CHILD: &str = "EVORCH_TEST_RUNTIME_WINDOW_CHILD";
    const CALL: &str = "read-continuation";
    let (first, last) = ("orchard station", "rain gauge");
    let value = [first, "\n", last].concat();
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tool_result_redaction::read_continuation_preserves_redaction_and_cache_prefix",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OPENAI_API_KEY", &value)
            .status()
            .unwrap();
        assert!(status.success(), "configured subprocess failed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ordinary.txt");
    let ordinary = "ordinary continuation";
    std::fs::write(
        &path,
        ["before\n", &value, "\n", ordinary, "\n", &value, "\n"].concat(),
    )
    .unwrap();
    let gate = Arc::new(NextTool::default());
    let read = |call: &str, offset: u64, limit: u64| {
        ScriptedResponse::tool_call(
            call,
            MODEL,
            0,
            call,
            "read",
            [json!({"path":path,"offset":offset,"limit":limit}).to_string()],
        )
    };
    let mut harness = harness_with_tools(
        vec![
            read("read-first", 1, 2),
            read(CALL, 3, 300),
            ScriptedResponse::tool_call("check", MODEL, 0, "check-call", "grep", ["{}"]),
            text_response("Done checking."),
        ],
        1_000_000,
        Arc::new(tools::Read),
        vec![gate.clone()],
    );
    let config = storage::StorageConfig {
        db_path: harness._directory.path().join("read-continuation.db"),
        ..Default::default()
    };
    let bus = harness.runtime.event_bus();
    let mut writer = recorder::storage_bridge::OwnedStorageBridge::spawn(
        bus,
        storage::Storage::open(config.clone()).unwrap(),
        |handle| recorder::storage_bridge::StorageBridge::new(handle, "read-continuation"),
        std::time::Duration::from_secs(1),
    )
    .unwrap();
    harness.runtime = harness
        .runtime
        .with_run_store(runtime::RunStore::open(&config, writer.handle()).unwrap());
    let run = harness
        .runtime
        .delegate_chat(
            "read-continuation",
            Role::Worker,
            "Read two pages, then check.".into(),
            RunConfig {
                project_root: Some(dir.path().to_owned()),
                ..RunConfig::default()
            },
        )
        .unwrap();
    let run_id = run.to_string();
    let mut events = Vec::new();
    loop {
        tokio::select! {
            () = gate.entered.notified() => break,
            event = harness.receiver.recv() => {
                let event = event.unwrap();
                assert!(!matches!(
                    &event.kind,
                    EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id: id, to, .. })
                        if id == &run_id && matches!(to, AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped)
                ), "run ended before continuation was replayable");
                events.push(event);
            }
        }
    }
    let db = storage::Database::open(&config).unwrap();
    let intent = db
        .resume_intent(&run_id)
        .unwrap()
        .expect("saved active intent");
    let intent: Value = serde_json::from_str(&intent.payload).unwrap();
    assert!(intent["active"] == true, "expected an active replay intent");
    let replay_parts = canonical_tool_parts(
        intent
            .pointer("/provider_input/request/messages")
            .unwrap()
            .as_array()
            .unwrap(),
        CALL,
    );
    gate.release.notify_one();
    events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Done).await);
    assert!(
        harness.runtime.wait(run).await == Ok(AgentRunPhase::Done),
        "run did not finish"
    );

    let requests = chat_requests(&harness);
    assert!(requests.len() == 4, "unexpected request count");
    let second = requests[1]["messages"].as_array().unwrap();
    let first_page = second
        .iter()
        .find(|message| message["tool_call_id"] == "read-first")
        .expect("first read result")["content"]
        .as_array()
        .unwrap();
    assert!(
        first_page[0]["text"]
            .as_str()
            .unwrap()
            .contains("\"offset\":3"),
        "first page did not issue the replayed cursor"
    );
    let third = requests[2]["messages"].as_array().unwrap();
    let wire_parts = third
        .iter()
        .find(|message| message["tool_call_id"] == CALL)
        .expect("continuation wire result")["content"]
        .as_array()
        .unwrap();
    assert!(
        wire_parts.len() == 2 && replay_parts.len() == 2,
        "expected exactly one notice"
    );
    let body = wire_parts[0]["text"].as_str().unwrap();
    assert!(!body.contains(last), "wire continuation contains fragment");
    assert!(
        body.contains(ordinary) && body.contains("[REDACTED:"),
        "wire continuation lost body or marker"
    );
    assert!(
        wire_parts[1]["text"]
            .as_str()
            .is_some_and(|text| text.contains("redacted")),
        "missing wire redaction notice"
    );
    assert!(
        wire_parts
            .iter()
            .zip(replay_parts)
            .all(|(wire, replay)| wire["text"] == replay["text"]),
        "saved replay does not match wire"
    );

    writer.flush().expect("flush subscribed storage bridge");
    let stored = db.events_all_ordered().unwrap();
    let saved = stored
        .iter()
        .find_map(|row| tool_output(&row.event, &run_id, "read", CALL, false))
        .expect("stored continuation ToolCompleted");
    assert!(
        !saved.contains(last) && saved.contains(ordinary) && saved == body,
        "stored continuation differs"
    );
    let fourth = requests[3]["messages"].as_array().unwrap();
    assert!(
        fourth.len() > third.len() && fourth.starts_with(third),
        "wire prefix changed"
    );
    assert!(
        assert_append_only(CacheProtocol::OpenAi, &requests[2], &requests[3]).is_ok(),
        "wire contract changed"
    );
    verify_trace(&harness, run, &events, 0);
}

fn canonical_read_parts(messages: &[Value]) -> &[Value] {
    canonical_tool_parts(messages, "read-call")
}

fn canonical_tool_parts<'a>(messages: &'a [Value], call: &str) -> &'a [Value] {
    messages
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .find(|block| block["tool_call_id"] == call)
        .unwrap()["content"]
        .as_array()
        .unwrap()
}

fn tool_output<'a>(
    event: &'a Event,
    run: &str,
    tool: &str,
    call: &str,
    error: bool,
) -> Option<&'a str> {
    match &event.kind {
        EventKind::Tool(ToolEvent::ToolCompleted {
            run_id,
            tool_name,
            call_id,
            is_error,
            output,
            ..
        }) if run_id.as_deref() == Some(run)
            && tool_name == tool
            && call_id == call
            && *is_error == error =>
        {
            output.as_deref()
        }
        _ => None,
    }
}

struct FailingRead(String);

#[async_trait::async_trait]
impl Tool for FailingRead {
    fn name(&self) -> &'static str {
        "read"
    }

    fn schema(&self) -> Value {
        json!({"type":"object", "properties":{}})
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }

    async fn execute(&self, _: Value) -> Result<ToolResult, ToolError> {
        Err(ToolError::Io {
            detail: self.0.clone(),
        })
    }
}

#[tokio::test]
async fn tool_error_is_redacted_to_a_fixed_point_only_in_storage() {
    let first = ["AK", "IA", &"A".repeat(16)].concat();
    let second = ["gh", "o_", &"b".repeat(36)].concat();
    let detail = format!("before {first}{second} after");
    let live_expected = ToolError::Io {
        detail: detail.clone(),
    }
    .to_string();
    let harness = harness_with_read(
        vec![
            ScriptedResponse::tool_call("first", MODEL, 0, "failed-read", "read", ["{}"]),
            text_response("The read failed."),
        ],
        1_000_000,
        Arc::new(FailingRead(detail)),
    );
    let db_config = storage::StorageConfig {
        db_path: harness._directory.path().join("tool-error.db"),
        ..Default::default()
    };
    let mut writer = recorder::storage_bridge::OwnedStorageBridge::spawn(
        harness.runtime.event_bus(),
        storage::Storage::open(db_config.clone()).unwrap(),
        |handle| recorder::storage_bridge::StorageBridge::new(handle, "tool-error"),
        std::time::Duration::from_secs(1),
    )
    .unwrap();
    let run = harness
        .runtime
        .delegate_chat(
            "tool-error",
            Role::Worker,
            "Read the fixture.".into(),
            RunConfig::default(),
        )
        .unwrap();
    assert_eq!(harness.runtime.wait(run).await, Ok(AgentRunPhase::Done));
    let run_id = run.to_string();
    let completion = |event| tool_output(event, &run_id, "read", "failed-read", true);
    let mut receiver = harness.receiver;
    let live_events = receiver.drain_pending_snapshot();
    assert!(
        live_events.iter().find_map(completion) == Some(live_expected.as_str()),
        "owner live error changed"
    );

    writer.flush().expect("flush subscribed storage bridge");
    let db = storage::Database::open(&db_config).unwrap();
    let stored = db.events_all_ordered().unwrap();
    let saved = stored.iter().find_map(|row| completion(&row.event));
    let expected = ToolError::Io {
        detail: "before [REDACTED:aws-access-key-id][REDACTED:github-token] after".into(),
    }
    .to_string();
    assert!(
        saved == Some(expected.as_str()),
        "SQLite tool error was missing or not fully redacted"
    );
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

#[tokio::test]
async fn parent_run_js_return_is_safe_on_wire_in_sqlite_and_in_active_intent() {
    parent_run_js_return_on(Wire::ChatCompletions).await;
}

#[tokio::test]
async fn parent_run_js_return_preserves_responses_cache_affinity() {
    parent_run_js_return_on(Wire::Responses).await;
}

fn parent_return_requests(harness: &Harness) -> Vec<Value> {
    harness
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == harness.wire.path())
        .map(|request| request.body)
        .collect()
}

async fn parent_run_js_return_on(wire: Wire) {
    use tools::tools::run_js::WorkerLauncher;

    let sample = ["gh", "p_", &"a".repeat(36)].concat();
    let worker = r#"IFS= read -r run
sample=$(printf '%s%s%036d' gh p_ 0 | tr 0 a)
printf '{"type":"done","value":{"nested":[{"\\t%s":"\\n%s"}]}%*s}\n' "$sample" "$sample" "$1" ''"#;
    // Pad the Responses Done frame beyond run_js's 1 MiB inline finish
    // threshold without changing the value or pushing its result into an artifact.
    let padding = if matches!(wire, Wire::Responses) {
        (1024 * 1024 + 1).to_string()
    } else {
        "0".to_owned()
    };
    let launcher = WorkerLauncher::injected(
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
        "sh".into(),
        vec!["-c".into(), worker.into(), "worker".into(), padding],
    );
    let gate = Arc::new(NextTool::default());
    let mut harness = harness_with_wire(
        wire,
        vec![
            ScriptedResponse::tool_call(
                "js",
                MODEL,
                0,
                "parent-js",
                "run_js",
                [json!({"code":"/* injected worker */"}).to_string()],
            ),
            ScriptedResponse::tool_call("check", MODEL, 0, "check-call", "grep", ["{}"]),
            text_response("Done checking."),
        ],
        1_000_000,
        Arc::new(tools::Read),
        vec![
            Arc::new(tools::RunJs::with_launcher(launcher)),
            gate.clone(),
        ],
        None,
        0.5,
        |config| {
            config.tools.run_js.enabled = true;
            config.tools.run_js.scopes.push("worker".into());
        },
    );
    let config = storage::StorageConfig {
        db_path: harness._directory.path().join("parent-js-redaction.db"),
        ..Default::default()
    };
    let mut writer = recorder::storage_bridge::OwnedStorageBridge::spawn(
        harness.runtime.event_bus(),
        storage::Storage::open(config.clone()).unwrap(),
        |handle| recorder::storage_bridge::StorageBridge::new(handle, "parent-js-redaction"),
        std::time::Duration::from_secs(1),
    )
    .unwrap();
    harness.runtime = harness
        .runtime
        .with_run_store(runtime::RunStore::open(&config, writer.handle()).unwrap());
    let run = harness
        .runtime
        .delegate_chat(
            "parent-js-redaction",
            Role::Worker,
            "Run the program, then check.".into(),
            RunConfig::default(),
        )
        .unwrap();
    let run_id = run.to_string();
    let mut events = Vec::new();
    let mut record = |event: Event| {
        let terminal = match &event.kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id: id, to, ..
            }) if id == &run_id
                && matches!(
                    to,
                    AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                ) =>
            {
                Some(*to)
            }
            _ => None,
        };
        events.push(event);
        terminal
    };
    loop {
        tokio::select! {
            () = gate.entered.notified() => break,
            event = harness.receiver.recv() => {
                assert!(record(event.unwrap()).is_none(), "run terminated before check tool");
            }
        }
    }
    let db = storage::Database::open(&config).unwrap();
    let intent = db
        .resume_intent(&run_id)
        .ok()
        .flatten()
        .expect("active replay intent was not saved");
    let intent_json: Value =
        serde_json::from_str(&intent.payload).unwrap_or_else(|_| panic!("invalid replay JSON"));
    assert!(intent_json["active"] == true, "replay intent is not active");
    let canonical = intent_json
        .pointer("/provider_input/request/messages")
        .and_then(Value::as_array)
        .expect("missing replay messages")
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .find(|block| block["tool_call_id"] == "parent-js")
        .expect("parent tool result not found in replay intent");

    assert!(
        !canonical.to_string().contains(&sample),
        "raw parent result in replay intent"
    );
    let parts = canonical["content"]
        .as_array()
        .expect("missing replay parts");
    assert!(parts.len() == 2, "expected exactly two replay parts");
    let body = parts[0]["text"]
        .as_str()
        .expect("missing parent result text");
    assert!(
        body.matches("[REDACTED:github-token]").count() == 2,
        "expected a marker in both key and value"
    );
    let notice = parts[1]["text"].as_str().expect("missing notice text");
    assert!(
        notice.matches("not the original values").count() == 1,
        "expected one redaction notice"
    );
    let requests = parent_return_requests(&harness);
    let request = requests
        .get(1)
        .expect("missing request following the parent run_js call");
    match wire {
        Wire::ChatCompletions => {
            let result = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|message| message["tool_call_id"] == "parent-js")
                .expect("parent tool result not found on Chat wire");
            let wire_parts = result["content"]
                .as_array()
                .expect("missing redaction notice part");
            assert!(
                !result.to_string().contains(&sample),
                "raw parent result on Chat wire"
            );
            assert!(
                wire_parts.len() == 2
                    && wire_parts
                        .iter()
                        .zip(parts)
                        .all(|(wire, replay)| wire["text"] == replay["text"]),
                "saved result and Chat wire differ"
            );
        }
        Wire::Responses => {
            let result = request["input"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| {
                    item["type"] == "function_call_output" && item["call_id"] == "parent-js"
                })
                .expect("parent tool result not found on Responses wire");
            let output = result["output"]
                .as_str()
                .expect("missing Responses tool output");
            assert!(
                !output.contains(&sample),
                "raw parent result on Responses wire"
            );
            assert!(
                output == format!("{body}\n{notice}"),
                "saved result and Responses wire differ"
            );
        }
        Wire::Codex => unreachable!("unexpected wire in parent return fixture"),
    }

    writer.flush().expect("flush subscribed storage bridge");
    let stored = db.events_all_ordered().unwrap();
    let (output, detail) = stored
        .iter()
        .find_map(|row| match &row.event.kind {
            EventKind::Tool(ToolEvent::ToolCompleted {
                run_id: id,
                tool_name,
                call_id,
                output,
                detail,
                ..
            }) if id.as_deref() == Some(&run_id)
                && tool_name == "run_js"
                && call_id == "parent-js" =>
            {
                Some((output, detail))
            }
            _ => None,
        })
        .expect("parent completion missing in SQLite");
    assert!(
        output.as_deref() == Some(body),
        "SQLite output and wire differ"
    );
    assert!(
        detail.is_some() && !serde_json::to_string(detail).unwrap().contains(&sample),
        "unsafe or missing SQLite detail"
    );

    gate.release.notify_one();
    loop {
        if let Some(terminal) = record(harness.receiver.recv().await.unwrap()) {
            assert!(
                terminal == AgentRunPhase::Done,
                "run did not complete successfully"
            );
            break;
        }
    }
    assert!(
        harness.runtime.wait(run).await == Ok(AgentRunPhase::Done),
        "run did not remain Done"
    );
    let requests = parent_return_requests(&harness);
    assert!(requests.len() == 3, "unexpected request count");
    if matches!(wire, Wire::Responses) {
        let first = requests[0]["prompt_cache_key"].as_str();
        assert!(
            first == Some(run_id.as_str()),
            "initial request did not carry the run ID as its cache affinity key"
        );
        assert!(
            requests[1..]
                .iter()
                .all(|request| request["prompt_cache_key"].as_str() == first),
            "cache affinity key changed after the parent result"
        );
    }
    for pair in requests.windows(2) {
        assert!(
            assert_append_only(wire.protocol(), &pair[0], &pair[1]).is_ok(),
            "wire prefix or settings changed"
        );
    }
    verify_trace(&harness, run, &events, 0);
}
