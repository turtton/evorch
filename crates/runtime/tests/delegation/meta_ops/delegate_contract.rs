use super::*;

#[tokio::test]
async fn delegate_is_single_meta_op_and_delegate_background_is_unknown_tool() {
    // Given: the obsolete name, assembled to keep retired tool literals out of callers.
    let old_name = ["delegate", "background"].join("_");
    let model = Arc::new(ScriptedModel::new([
        Ok(tool_response(
            "old",
            &old_name,
            json!({"target": {"role": "worker"},"prompt": "unused"}),
        )),
        Ok(text_response("done", FinishReason::Stop)),
    ]));
    let runtime = runtime_with(Arc::clone(&model));
    // When: an orchestrator attempts the obsolete tool.
    let parent =
        runtime.delegate_background(Role::Orchestrator, "ROOT".into(), RunConfig::default());
    assert_eq!(runtime.wait(parent).await, Ok(AgentRunPhase::Done));
    // Then: the name is unregistered and cannot spawn a child.
    assert_eq!(
        runtime::META_OPS
            .iter()
            .filter(|&&name| name == "delegate")
            .count(),
        1
    );
    assert!(!runtime::META_OPS.contains(&old_name.as_str()));
    let observed = model.observed().await;
    let (content, failed) = tool_result(&observed[1], "old").expect("obsolete tool result");
    assert!(failed, "{content}");
    assert!(content.contains(&old_name), "{content}");
    assert_eq!(runtime.list_agents().len(), 1);
}

#[tokio::test]
async fn delegate_uses_explicit_worker_target() {
    // Given: a foreground delegation with an explicit worker target.
    let model = Arc::new(ScriptedModel::new([]));
    model
        .add_keyed(
            "ROOT",
            [
                Ok(tool_response(
                    "child",
                    "delegate",
                    json!({"target": {"role": "worker"},"prompt": "CHILD"}),
                )),
                Ok(text_response("done", FinishReason::Stop)),
            ],
        )
        .await;
    model
        .add_keyed(
            "CHILD",
            [Ok(text_response("child done", FinishReason::Stop))],
        )
        .await;
    let runtime = runtime_with(Arc::clone(&model));
    // When: the parent completes the awaited child.
    let parent =
        runtime.delegate_background(Role::Orchestrator, "ROOT".into(), RunConfig::default());
    assert_eq!(runtime.wait(parent).await, Ok(AgentRunPhase::Done));
    // Then: the Worker result is already in the foreground tool result.
    let children = runtime.list_agents();
    assert_eq!(children.len(), 2);
    assert_eq!(children[1].role_name, "Worker");
    let observed = model.observed().await;
    let (result, failed) = observed
        .iter()
        .find_map(|turn| tool_result(turn, "child"))
        .unwrap();
    assert!(!failed);
    let result: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(result["status"], "completed");
    assert_eq!(result["output"], "child done");
}

#[tokio::test]
async fn delegate_accepts_interactive_without_background() {
    // Given: both absent and explicitly false background flags.
    let model = Arc::new(ScriptedModel::new([]));
    model.add_keyed("ROOT", [
        Ok(tool_response("absent", "delegate", json!({"target": {"role": "worker"}, "prompt": "unused", "interactive": true}))),
        Ok(tool_response("false", "delegate", json!({"target": {"role": "worker"}, "prompt": "unused", "interactive": true, "background": false}))),
        Ok(text_response("done", FinishReason::Stop)),
    ]).await;
    model
        .add_keyed(
            "unused",
            [
                Ok(text_response("child", FinishReason::Stop)),
                Ok(text_response("child", FinishReason::Stop)),
            ],
        )
        .await;
    let runtime = runtime_with(Arc::clone(&model));
    // When: foreground interactive delegates finish their initial turns.
    let parent =
        runtime.delegate_background(Role::Orchestrator, "ROOT".into(), RunConfig::default());
    assert_eq!(runtime.wait(parent).await, Ok(AgentRunPhase::Done));
    // Then: omitted and explicitly false background both return idle-turn output.
    assert_eq!(runtime.list_agents().len(), 3);
    let observed = model.observed().await;
    for id in ["absent", "false"] {
        let (content, failed) = observed
            .iter()
            .find_map(|turn| tool_result(turn, id))
            .expect("interactive delegate result");
        assert!(!failed, "{content}");
        let result: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(result["phase"], "Waiting");
        assert_eq!(result["status"], "turn_completed");
        assert_eq!(result["output"], "child");
    }
    for child in runtime
        .list_agents()
        .into_iter()
        .filter(|run| run.run_id != parent)
    {
        runtime.cancel(child.run_id).unwrap();
        runtime.wait(child.run_id).await.unwrap();
    }
}

#[tokio::test]
async fn delegate_background_true_returns_run_id_without_waiting() {
    // Given: an interactive child cannot finish until the parent cancels it.
    let model = Arc::new(ScriptedModel::new([]));
    model.add_keyed("ROOT", [
        Ok(tool_response("child", "delegate", json!({"target": {"role": "worker"}, "prompt": "CHILD", "background": true, "interactive": true}))),
        Ok(tool_response("stop-child", "cancel", json!({"run_id": "run-2"}))),
        Ok(text_response("done", FinishReason::Stop)),
    ]).await;
    model
        .add_keyed("CHILD", [Ok(text_response("waiting", FinishReason::Stop))])
        .await;
    let runtime = runtime_with(Arc::clone(&model));
    // When: the parent receives the delegation result before child completion.
    let parent =
        runtime.delegate_background(Role::Orchestrator, "ROOT".into(), RunConfig::default());
    assert_eq!(runtime.wait(parent).await, Ok(AgentRunPhase::Done));
    // Then: a run ID (not an awaited phase) permits cancellation from the next turn.
    let observed = model.observed().await;
    assert!(
        observed
            .iter()
            .any(|turn| tool_result(turn, "child") == Some(("run-2".into(), false)))
    );
    assert!(
        observed
            .iter()
            .any(|turn| tool_result(turn, "stop-child") == Some(("cancelled".into(), false)))
    );
    assert_eq!(
        runtime.wait(runtime::RunId::new(2)).await,
        Ok(AgentRunPhase::Error)
    );
}
