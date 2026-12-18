use super::*;
use serde_json::json;

#[tokio::test]
async fn tool_input_secret_outbound_scans_all_messages_without_sending_or_publishing() {
    let (model, requests) = fallback::fixture(vec![None, None]);
    let run = crate::RunId::new(41);
    let btw = crate::btw::BtwRegistry::default();
    let invocation = AgentInvocationContext {
        run_id: run.to_string(),
        btw: Some(btw.publisher(run, crate::idle_compaction::ManualIdleClock::new())),
        ..Default::default()
    };
    let safe = Message {
        role: MessageRole::User,
        content: vec![ContentBlock::Text {
            text: "safe input".into(),
        }],
    };
    model
        .complete(&invocation, Role::Worker, std::slice::from_ref(&safe), &[])
        .await
        .unwrap();
    let snapshot = btw.snapshot(run).unwrap();
    let checkpoint = model.checkpoint_inputs.lock().unwrap()[&run.to_string()].clone();
    for (index, native) in [(0, false), (1, false), (2, false), (1, true)] {
        let input = json!({"input": crate::tool_input_secret::test_pem()});
        let block = if native {
            ContentBlock::Anthropic {
                block: json!({"type":"tool_use", "id":"call", "name":"read", "input": input}),
                prefix_hash: None,
            }
        } else {
            ContentBlock::ToolUse {
                id: "call".into(),
                name: "read".into(),
                input,
            }
        };
        let mut messages = vec![safe.clone(); 3];
        messages[index] = Message {
            role: MessageRole::Assistant,
            content: vec![block],
        };
        let failure = if native {
            model
                .complete_streaming(
                    &invocation,
                    Role::Worker,
                    &messages,
                    &[],
                    &EventBus::new(16),
                )
                .await
        } else {
            model
                .complete(&invocation, Role::Worker, &messages, &[])
                .await
        };
        assert!(
            matches!(failure, Err(RuntimeError::ToolInputSecretDetected { reason })
            if reason.contains(&format!("Request messages[{index}].content[0]"))
                && reason.contains(r#"input["input"]"#))
        );
        assert_eq!(requests[0].lock().unwrap().len(), 1);
        assert!(requests[1].lock().unwrap().is_empty());
        assert!(Arc::ptr_eq(&snapshot, &btw.snapshot(run).unwrap()));
        assert!(checkpoint == model.checkpoint_inputs.lock().unwrap()[&run.to_string()]);
    }
}

/// A native video call becomes text for a member that cannot read video. The secret scan runs
/// on the structured input before that, so the projection never hides it.
#[tokio::test]
async fn a_secret_in_a_native_video_call_is_found_before_it_is_projected_to_text() {
    let (model, requests) = fallback::fixture(vec![None, None]);
    let invocation = AgentInvocationContext {
        run_id: crate::RunId::new(42).to_string(),
        video_history: providers::message::video::HistoryVideo::Eligible,
        ..Default::default()
    };
    let safe = Message {
        role: MessageRole::User,
        content: vec![ContentBlock::Text {
            text: "safe input".into(),
        }],
    };
    let messages = vec![
        safe.clone(),
        Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "native-call".into(),
                name: providers::message::video::METADATA_CALL.into(),
                input: json!({"video_id": crate::tool_input_secret::test_pem()}),
            }],
        },
        Message {
            role: MessageRole::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "native-call".into(),
                content: vec![providers::message::ToolResultContent::Text { text: "{}".into() }],
                is_error: false,
            }],
        },
    ];
    let failure = model
        .complete(&invocation, Role::Worker, &messages, &[])
        .await;
    assert!(
        matches!(failure, Err(RuntimeError::ToolInputSecretDetected { reason })
            if reason.contains("Request messages[1].content[0]")),
        "the scan finds the secret at its place in the history"
    );
    assert!(
        requests.iter().all(|sent| sent.lock().unwrap().is_empty()),
        "nothing was sent"
    );
}
