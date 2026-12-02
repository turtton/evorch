//! A Codex model answers `wait` and `delegate` with every optional property as `null`. The
//! saved history keeps those nulls as sent; a planned restart in the middle of the wait
//! restores it from the same bundle and the original call finishes once, with the child
//! created once, over a Codex provider and the HTTP mock.
use super::*;

const WAIT_ID: &str = "null-wait";
const DELEGATE_ID: &str = "null-delegate";

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// `{"run_id":null,"run_ids":null,"mode":null}` with a live direct child.
    AllNullWait,
    /// An awaited delegate whose optional properties are all `null`.
    NullDelegate,
}

fn parent_call(kind: Kind) -> (ScriptedResponse, Value, &'static str) {
    match kind {
        Kind::AllNullWait => {
            let input = json!({"run_id": null, "run_ids": null, "mode": null});
            (call(WAIT_ID, "wait", input.clone()), input, WAIT_ID)
        }
        Kind::NullDelegate => {
            let input = json!({
                "target": {"role": "worker", "category": null},
                "prompt": "Wait for the signal",
                "review_of": null,
                "background": null,
                "interactive": null,
                "name": null,
                "load_skills": null,
                "output_attachments": null,
                "plan_task_id": null,
                "task": null,
            });
            (
                call(DELEGATE_ID, "delegate", input.clone()),
                input,
                DELEGATE_ID,
            )
        }
    }
}

fn function_calls<'a>(request: &'a Value, id: &str) -> Vec<&'a Value> {
    request["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call" && item["call_id"] == id)
        .collect()
}

fn outputs<'a>(request: &'a Value, id: &str) -> Vec<&'a Value> {
    request["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call_output" && item["call_id"] == id)
        .collect()
}

async fn restore_and_finish(kind: Kind) {
    let wire = Wire::Codex;
    let (parent_response, raw_input, call_id) = parent_call(kind);
    let h = harness_with_wire(
        wire,
        vec![text_response("parent ready")],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let current = settings(&h);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("null-wait.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let (old, _model, mut events) =
        process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
    let parent = old
        .delegate_chat(
            "wire-recovery-thread",
            Role::Orchestrator,
            "Original task".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    through_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    let child_wait = call("child-wait", "wait", json!({"run_id": parent.to_string()}));
    let child = match kind {
        Kind::AllNullWait => {
            // The live direct child waits for its parent, so the parent's wait has a source.
            h.mock.enqueue(vec![child_wait, parent_response]);
            let child = old
                .delegate_background_as_child(
                    parent,
                    Role::Worker,
                    "child",
                    RunConfig {
                        interactive: true,
                        keep_alive: true,
                        ..Default::default()
                    },
                )
                .unwrap();
            through_phase(&mut events, child, AgentRunPhase::Waiting).await;
            old.send_message(parent, "wait for the child".into())
                .unwrap();
            through_phase(&mut events, parent, AgentRunPhase::Waiting).await;
            child
        }
        Kind::NullDelegate => {
            h.mock.enqueue(vec![parent_response, child_wait]);
            old.send_message(parent, "delegate and wait".into())
                .unwrap();
            let child = loop {
                if let Some(agent) = old
                    .list_agents()
                    .into_iter()
                    .find(|agent| agent.parent_run_id == Some(parent))
                {
                    break agent.run_id;
                }
                let event = events.recv().await.unwrap();
                drop(event);
            };
            through_phase(&mut events, child, AgentRunPhase::Waiting).await;
            child
        }
    };
    assert_eq!(
        old.list_agents()
            .into_iter()
            .filter(|agent| agent.parent_run_id == Some(parent))
            .count(),
        1,
        "one child exists before the restart"
    );

    use storage::recovery::restart::RestartMutation;
    let recipes: BTreeMap<_, _> = [parent, child]
        .into_iter()
        .map(|run| {
            (
                run,
                RecoveryRecipe {
                    settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                    policy: ResumePolicy::CoreOwned,
                    goal_id: None,
                    team: None,
                    lane: None,
                    descriptor: None,
                },
            )
        })
        .collect();
    old.begin_planned_restart_quiesce(&recipes).unwrap();
    old.wait_quiesced().await.unwrap();
    let fence = old.fence_dispatch_restart().await.unwrap();
    let gate = runtime::quiesce::HostRestartGate::default();
    assert!(gate.transition(1, runtime::quiesce::HostRestartPhase::Sealing));
    let sealed = gate.sealed(&old, 1, fence).await.unwrap();
    let tx = storage
        .handle()
        .mutate_restart(
            "routed-wire".into(),
            None,
            RestartMutation::Create(Box::new(support::fixture_restart_metadata("routed-wire"))),
        )
        .unwrap();
    let mut session = sealed.begin_capture(&old, &tx, recipes).unwrap();
    old.persist_restart_capture_expected(&mut session).unwrap();
    let records = old.read_restart_capture_records(&session).unwrap();
    let committed = old.commit_restart_capture(&mut session).unwrap();

    // The snapshot the restart leaves exists, in the database, with the call as it was sent.
    let record = records
        .iter()
        .find(|record| record.run_id == parent)
        .unwrap();
    assert_eq!(record.waits.len(), 1, "one saved wait on the parent");
    assert_eq!(record.waits[0].tool_call_id, call_id);
    let payload = record.waits[0].continuation.payload.as_ref().unwrap();
    assert_eq!(
        payload.input, raw_input,
        "the payload keeps the received arguments"
    );
    let saved = storage::Database::open(&config)
        .unwrap()
        .run_context(&parent.to_string())
        .unwrap()
        .expect("the parent's snapshot is in the database");
    let messages: Vec<providers::Message> = serde_json::from_str(&saved.messages_json).unwrap();
    let saved_input = messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            providers::ContentBlock::ToolUse { id, input, .. } if id == call_id => {
                Some(input.clone())
            }
            _ => None,
        })
        .expect("the saved history holds the call");
    assert_eq!(saved_input, raw_input, "the saved history keeps the nulls");
    assert_eq!(
        payload.input, saved_input,
        "payload and history agree exactly"
    );
    storage
        .handle()
        .mutate_restart(
            "routed-wire".into(),
            Some(committed.revision),
            RestartMutation::Arm {
                nonce_hash: "fixture-nonce".into(),
            },
        )
        .unwrap();
    let requests_before = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == wire.path())
        .count();

    let (restarted, _model, mut events) =
        successor_process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
    let fixture_db = storage::Database::open(&config).unwrap();
    let proof = support::inherited_fixture_proof(&fixture_db, &storage.handle())
        .unwrap()
        .unwrap();
    restarted.adopt_restart_handoff(proof).unwrap();
    let ownership = h._directory.path().join("ownership");
    let leases =
        storage::shared_with_wait(&config.db_path, &ownership, std::time::Duration::ZERO).unwrap();
    let startup = leases
        .recovery_startup_complete(&config.db_path, &ownership)
        .unwrap();
    let plan = restarted.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1, "{plan:?}");
    let mut paused = restarted
        .prepare_component(&plan.components[0], startup, &ownership)
        .unwrap();
    restarted
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let authority = CurrentRecoveryAuthority {
        members: BTreeMap::from([
            (
                parent,
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            ),
            (
                child,
                match kind {
                    Kind::AllNullWait => RunConfig {
                        interactive: true,
                        keep_alive: true,
                        ..Default::default()
                    },
                    Kind::NullDelegate => RunConfig::default(),
                },
            ),
        ]),
    };
    let (activated, publication) = {
        let reservation = restarted
            .reserve_automatic_activation(&paused.claim().manifest_id)
            .unwrap();
        restarted
            .activate_component(paused, authority, reservation)
            .unwrap()
    };
    assert_eq!(activated.len(), 2);
    publication.release();
    // Both runs are parked in their restored waits; nothing was sent while they were.
    through_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    through_phase(&mut events, child, AgentRunPhase::Waiting).await;
    assert_eq!(
        h.mock
            .recorded_requests()
            .into_iter()
            .filter(|request| request.path == wire.path())
            .count(),
        requests_before,
        "restoring a wait sends no request"
    );
    assert_eq!(
        restarted
            .list_agents()
            .into_iter()
            .filter(|agent| agent.parent_run_id == Some(parent))
            .count(),
        1,
        "the restored delegate is bound to its original child, not spawned again"
    );

    // The wait ends: the parent's by a message to it, the delegate by its child finishing.
    match kind {
        Kind::AllNullWait => {
            h.mock
                .enqueue(vec![text_response("parent observed the wait")]);
            restarted
                .send_message(parent, "wake the parent".into())
                .unwrap();
        }
        Kind::NullDelegate => {
            h.mock.enqueue(vec![
                text_response("child finished"),
                text_response("parent observed the child"),
            ]);
            restarted.send_message(child, "signal".into()).unwrap();
        }
    }
    through_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    let sent: Vec<Value> = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == wire.path())
        .map(|request| request.body)
        .collect();
    let last = sent.last().unwrap();
    // The parent's next wire still holds the original call, with the arguments as received,
    // and exactly one result for it, which is not an error.
    let calls = function_calls(last, call_id);
    assert_eq!(calls.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(calls[0]["arguments"].as_str().unwrap()).unwrap(),
        raw_input
    );
    let results = outputs(last, call_id);
    assert_eq!(results.len(), 1, "the original call finishes once");
    assert!(
        !results[0]["output"].as_str().unwrap().contains("エラー")
            && !results[0]["output"].as_str().unwrap().contains("rror"),
        "{results:?}"
    );
    assert_eq!(
        restarted
            .list_agents()
            .into_iter()
            .filter(|agent| agent.parent_run_id == Some(parent))
            .count(),
        1,
        "still one child"
    );
    assert_eq!(h.mock.remaining_scripts(), 0);
    restarted.cancel(parent).unwrap();
    let _ = restarted.cancel(child);
    restarted.wait(parent).await.unwrap();
    let _ = restarted.wait(child).await;
}

// Given: a Codex model answers `wait` with every optional property null while a direct child
// is alive, and the process restarts planned in the middle of that wait
// When: the run is restored from the saved snapshot
// Then: the saved call and payload hold the nulls, the wait is restored without a request, and
// a message ends it once with the original call ID
#[tokio::test]
async fn an_all_null_wait_is_restored_and_finishes_once_after_a_planned_restart() {
    restore_and_finish(Kind::AllNullWait).await;
}

// Given: a Codex model answers an awaited `delegate` with every optional property null and the
// worker is still running when the process restarts planned
// When: the run is restored from the saved snapshot
// Then: the parent is bound to the original child, no second child is created, and the
// original call finishes once when that child does
#[tokio::test]
async fn a_null_delegate_wait_is_restored_without_a_second_child_after_a_planned_restart() {
    restore_and_finish(Kind::NullDelegate).await;
}
