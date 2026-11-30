//! A runtime-owned tool result that quotes page text: `render_artifact` rejects an
//! HTML file whose image reference decodes to a credential after a newline. The credential
//! comes from a workspace file, never from a tool-call argument.
use super::*;
use event_bus::ToolEvent;

#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

#[async_trait::async_trait]
impl Tool for Gate {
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
async fn meta_error_quoting_page_text_is_safe_on_the_chat_wire_in_sqlite_and_in_the_active_intent()
{
    meta_error_on(Wire::ChatCompletions).await;
}

#[tokio::test]
async fn meta_error_quoting_page_text_preserves_responses_cache_affinity() {
    meta_error_on(Wire::Responses).await;
}

fn requests_of(harness: &Harness) -> Vec<Value> {
    harness
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == harness.wire.path())
        .map(|request| request.body)
        .collect()
}

async fn meta_error_on(wire: Wire) {
    let secret = ["AK", "IA", "ABCDEFGHIJKLMNOP"].concat();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace.path().join("mock.html"),
        // Character references hide the credential from the capture check. The first
        // reference is cut by the 200-character quote limit right after the head of the
        // credential; the second one shows it whole and gives the marker.
        format!(
            "<!doctype html><img src=\"{}/&#65;{}.png\"><img src=\"other/&#65;{}.png\">",
            "p".repeat(193),
            &secret[1..],
            &secret[1..]
        ),
    )
    .unwrap();
    let store_dir = tempfile::tempdir().unwrap();
    let gate = Arc::new(Gate::default());
    let cwd = workspace.path().to_path_buf();
    let mut harness = harness_with_catalog_and_executor(
        wire,
        MODEL,
        None,
        vec![
            ScriptedResponse::tool_call(
                "render",
                MODEL,
                0,
                "render-call",
                "render_artifact",
                [json!({"path": "mock.html", "title": "Mock"}).to_string()],
            ),
            ScriptedResponse::tool_call("check", MODEL, 0, "check-call", "grep", ["{}"]),
            text_response("Done checking."),
        ],
        1_000_000,
        Arc::new(tools::Read),
        vec![gate.clone()],
        None,
        0.5,
        |_| {},
        move |executor, _| executor.set_default_cwd(cwd),
    );
    let config = storage::StorageConfig {
        db_path: harness._directory.path().join("meta-redaction.db"),
        ..Default::default()
    };
    let mut writer = recorder::storage_bridge::OwnedStorageBridge::spawn(
        harness.runtime.event_bus(),
        storage::Storage::open(config.clone()).unwrap(),
        |handle| recorder::storage_bridge::StorageBridge::new(handle, "meta-redaction"),
        std::time::Duration::from_secs(1),
    )
    .unwrap();
    harness.runtime = harness
        .runtime
        .with_run_store(runtime::RunStore::open(&config, writer.handle()).unwrap())
        .with_artifact_store(Arc::new(
            runtime::artifacts::ArtifactStore::new(store_dir.path()).unwrap(),
        ));
    let run = harness
        .runtime
        .delegate_chat(
            "meta-redaction",
            Role::Worker,
            "Capture the mock, then check.".into(),
            RunConfig {
                category: Some(config::agent_categories::CategoryId::Visual.to_string()),
                ..Default::default()
            },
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

    // The saved intent of the active run holds the result with a marker, never the value.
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
        .find(|block| block["tool_call_id"] == "render-call")
        .expect("render result not found in replay intent");
    let saved = canonical.to_string();
    assert!(
        !saved.contains("AKIA"),
        "raw value or its head in replay intent"
    );
    assert!(saved.contains("[REDACTED:"), "no marker in replay intent");

    // The next request carries the same marked result and no value.
    let requests = requests_of(&harness);
    let request = requests
        .get(1)
        .expect("missing request following the render call");
    let on_wire = match wire {
        Wire::ChatCompletions => request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["tool_call_id"] == "render-call")
            .expect("render result not found on Chat wire")
            .to_string(),
        Wire::Responses => request["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == "render-call")
            .expect("render result not found on Responses wire")
            .to_string(),
        Wire::Codex => unreachable!("unexpected wire in meta result fixture"),
    };
    assert!(
        !on_wire.contains("AKIA"),
        "raw value or its head on the wire"
    );
    assert!(on_wire.contains("[REDACTED:"), "no marker on the wire");

    // The stored completion carries no value either.
    writer.flush().expect("flush subscribed storage bridge");
    let stored = db.events_all_ordered().unwrap();
    let (output, is_error) = stored
        .iter()
        .find_map(|row| match &row.event.kind {
            EventKind::Tool(ToolEvent::ToolCompleted {
                run_id: id,
                tool_name,
                call_id,
                output,
                is_error,
                ..
            }) if id.as_deref() == Some(&run_id)
                && tool_name == "render_artifact"
                && call_id == "render-call" =>
            {
                Some((output.clone(), *is_error))
            }
            _ => None,
        })
        .expect("render completion missing in SQLite");
    let output = output.expect("render completion has no output");
    assert!(is_error, "the capture was not rejected");
    assert!(!output.contains("AKIA"), "raw value or its head in SQLite");
    assert!(output.contains("[REDACTED:"), "no marker in SQLite");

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
    let requests = requests_of(&harness);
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
            "cache affinity key changed after the result"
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
