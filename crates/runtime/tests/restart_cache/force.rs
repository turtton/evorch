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
