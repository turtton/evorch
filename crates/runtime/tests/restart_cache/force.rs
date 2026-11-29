#[path = "../../shared-test-support/manual_clock.rs"]
mod manual_clock;

use super::*;
use runtime::quiesce::LifecycleInterrupt;
use std::time::Duration;

#[tokio::test]
async fn forced_non_dispatch_result_extends_the_wire_without_a_cache_boundary() {
    const SKIPPED: &str = "force-skipped-read";
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        let (gate, arrived) = mock_openai::ResponseGate::new();
        let tool_request =
            ScriptedResponse::tool_call("held", MODEL, 0, SKIPPED, "read", [r#"{"index":1}"#])
                .with_gate(gate.clone());
        let directory = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: directory.path().join("force.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let mut h = harness_with_wire(
            wire,
            vec![
                read_response(0),
                tool_request,
                text_response("first complete"),
                text_response("next complete"),
            ],
            1_000_000,
            Arc::new(BulkRead),
            Vec::new(),
            None,
            0.9,
            |_| {},
        );
        h.runtime = h
            .runtime
            .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
        let run = h.runtime.delegate_background(
            Role::Worker,
            "Keep the sent prefix when restart skips the next call".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        );
        tokio::task::spawn_blocking(move || arrived.recv())
            .await
            .unwrap()
            .unwrap();
        // Keep the actual in-flight provider request; only the incoming
        // ToolUse after it finishes is still undispatched.
        let clock = manual_clock::ManualClock::pause().await;
        let preparation = h.runtime.begin_restart_quiesce().and_then(|attempt| {
            h.runtime.begin_lifecycle_interrupt(
                &attempt,
                LifecycleInterrupt::Restart,
                tokio::time::Instant::now() + Duration::from_secs(30),
            )?;
            Ok(attempt)
        });
        gate.release();
        let attempt = preparation.unwrap();
        h.runtime.wait_quiesced().await.unwrap();
        let intent = h
            .runtime
            .resume_intents()
            .unwrap()
            .into_iter()
            .find(|intent| intent.run_id == run)
            .unwrap();
        assert!(intent.tool_intent.is_empty());
        assert_eq!(
            h.mock
                .recorded_requests()
                .into_iter()
                .filter(|request| request.path == wire.path())
                .count(),
            2
        );
        h.runtime.cancel_restart_quiesce(&attempt).unwrap();
        drop(clock);
        let mut events = through_phase(&mut h.receiver, run, AgentRunPhase::Waiting).await;
        h.runtime.send_message(run, "Continue".into()).unwrap();
        events.extend(through_phase(&mut h.receiver, run, AgentRunPhase::Waiting).await);
        assert!(!events.iter().any(|event| matches!(
            &event.kind, EventKind::Tool(event_bus::ToolEvent::ToolStarted { call_id, .. })
                if call_id == SKIPPED
        )));
        verify_trace(&h, run, &events, 0);
        let requests = h
            .mock
            .recorded_requests()
            .into_iter()
            .filter(|request| request.path == wire.path())
            .collect::<Vec<_>>();
        assert_eq!(requests.len(), 4);
        // Independent of the cache hit check, inspect the actual output
        // entries for the original call in each subsequent wire request.
        for request in &requests[2..] {
            let outputs: Vec<_> = match wire {
                Wire::ChatCompletions => request.body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|item| item["role"] == "tool" && item["tool_call_id"] == SKIPPED)
                    .collect(),
                Wire::Responses | Wire::Codex => request.body["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|item| {
                        item["type"] == "function_call_output" && item["call_id"] == SKIPPED
                    })
                    .collect(),
            };
            assert_eq!(outputs.len(), 1);
            let output = outputs[0].to_string();
            assert!(output.contains("Interrupted by restart before dispatch"));
            assert!(output.contains("earlier calls may already have had side effects"));
            assert!(
                !request
                    .body
                    .to_string()
                    .contains("ToolExecutionOutcomeUnknown")
            );
        }
        h.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
        h.runtime.wait(run).await.unwrap();
    }
}

#[tokio::test]
async fn stopped_chat_followup_preserves_lifecycle_receipt_on_recheckpoint() {
    const CALL: &str = "unstarted-read";
    let (gate, arrived) = mock_openai::ResponseGate::new();
    let directory = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: directory.path().join("restore-receipt.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let mut h = harness_with_wire(
        Wire::ChatCompletions,
        vec![
            ScriptedResponse::tool_call("held", MODEL, 0, CALL, "read", [r#"{"index":1}"#])
                .with_gate(gate.clone()),
            text_response("finished before Stop"),
            text_response("finished after Stop"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    h.runtime = h
        .runtime
        .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    let send = |text: &str| {
        h.runtime
            .delegate_chat(
                "receipt-thread",
                Role::Worker,
                text.into(),
                RunConfig {
                    interactive: true,
                    conversation: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap()
    };
    let first = send("Continue this conversation after Stop");
    tokio::task::spawn_blocking(move || arrived.recv())
        .await
        .unwrap()
        .unwrap();
    let clock = manual_clock::ManualClock::pause().await;
    let attempt = h.runtime.begin_restart_quiesce().unwrap();
    h.runtime
        .begin_lifecycle_interrupt(
            &attempt,
            LifecycleInterrupt::Restart,
            tokio::time::Instant::now() + Duration::from_secs(30),
        )
        .unwrap();
    gate.release();
    h.runtime.wait_quiesced().await.unwrap();
    h.runtime.cancel_restart_quiesce(&attempt).unwrap();
    drop(clock);
    through_phase(&mut h.receiver, first, AgentRunPhase::Waiting).await;
    h.runtime.stop(first, runtime::StopScope::SelfOnly).unwrap();
    h.runtime.wait(first).await.unwrap();
    let continued = send("Continue the stopped conversation");
    assert_ne!(first, continued);
    through_phase(&mut h.receiver, continued, AgentRunPhase::Waiting).await;
    let second = h.runtime.begin_restart_quiesce().unwrap();
    h.runtime.wait_quiesced().await.unwrap();
    let intent = h
        .runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == continued)
        .unwrap();
    assert!(
        intent.tool_intent.is_empty(),
        "the completed batch is not an unresolved effect: {:?}",
        intent.tool_intent
    );
    let persisted = storage::Database::open(&config)
        .unwrap()
        .run_context(&continued.to_string())
        .unwrap()
        .unwrap();
    let descriptor: serde_json::Value = serde_json::from_str(&persisted.config_json).unwrap();
    assert_eq!(
        descriptor["lifecycle_receipts"],
        serde_json::json!([{"call_id": CALL, "reason": "restart"}])
    );
    let wire = h.mock.recorded_requests();
    let resumed = wire
        .iter()
        .filter(|request| request.path == Wire::ChatCompletions.path())
        .last()
        .unwrap();
    let history = resumed.body["messages"].as_array().unwrap();
    assert_eq!(
        history.iter().filter(|m| m["tool_call_id"] == CALL).count(),
        1
    );
    assert!(history.iter().any(|m| {
        m.to_string()
            .contains("Interrupted by restart before dispatch")
    }));
    assert!(
        !resumed
            .body
            .to_string()
            .contains("ToolExecutionOutcomeUnknown")
    );
    h.runtime.cancel_restart_quiesce(&second).unwrap();
    h.runtime
        .stop(continued, runtime::StopScope::SelfOnly)
        .unwrap();
    h.runtime.wait(continued).await.unwrap();
}
