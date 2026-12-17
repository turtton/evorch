//! A planned handoff to the build that offers video reading (#1798, E6 and E11).
//!
//! The predecessor never declared the tool: its model sees the run's history as one that does
//! not offer video (`PredecessorCatalog::video`). Everything else, from the capture of the
//! restart to the activation and the requests, is the production path.
use super::*;
use storage::recovery::restart::RestartMutation;

const ASTRA: &str = "gpt-6.3-astra";
const RESTART: &str = "video-handoff";
const READ_CALL: &str = providers::message::video::READ_CALL;

fn declares_video(request: &Value) -> bool {
    request["tools"]
        .as_array()
        .is_some_and(|tools| tools.iter().any(|tool| tool["type"] == "video_read"))
}

fn bodies(h: &Harness) -> Vec<Value> {
    h.mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == h.wire.path())
        .map(|request| request.body)
        .collect()
}

fn run_config() -> RunConfig {
    RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}

/// An ordinary call of an older build under a reserved name, with the result it was given.
fn old_ordinary_call() -> Vec<providers::message::Message> {
    use providers::message::{ContentBlock, Message, Role as MessageRole, ToolResultContent};
    vec![
        Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "old-call".into(),
                name: READ_CALL.into(),
                input: json!({"video_id": "gone"}),
            }],
        },
        Message {
            role: MessageRole::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "old-call".into(),
                content: vec![ToolResultContent::Text {
                    text: "Unknown tool".into(),
                }],
                is_error: true,
            }],
        },
    ]
}

/// The planned handoff of one astra run. `seeded` gives the run an older ordinary call under a
/// reserved name before the capture, which means video reading is never offered to it.
async fn handoff(seeded: bool) {
    let mut script = vec![text_response("completed")];
    if seeded {
        script.extend([text_response("resumed"), text_response("seeded")]);
    }
    script.extend([text_response("followup"), text_response("reuse")]);
    let h = harness_with_model(
        Wire::Responses,
        ASTRA,
        script,
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let current = settings(&h);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("video-handoff.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        video: true,
        ..Default::default()
    });
    let (old, _model, mut events) = process_with_tools_and_catalog(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        Vec::new(),
        Some(predecessor),
    );
    let mut raw = old.restart_builtin_tool_catalog(&[]);
    assert!(raw.iter().any(providers::message::video::is_declaration));
    raw.retain(|tool| !providers::message::video::is_declaration(tool));
    old.set_restart_builtin_catalog_for_fixture(raw).unwrap();
    let run = old
        .delegate_chat(
            "video-thread",
            Role::Worker,
            "Keep original task".into(),
            run_config(),
        )
        .unwrap();
    let mut all_events = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
    if seeded {
        old.stop(run, runtime::StopScope::SelfOnly).unwrap();
        all_events.extend(through_phase(&mut events, run, AgentRunPhase::Stopped).await);
        old.wait(run).await.unwrap();
        let mut record = storage::Database::open(&config)
            .unwrap()
            .run_context(&run.to_string())
            .unwrap()
            .unwrap();
        let mut saved: Vec<Value> = serde_json::from_str(&record.messages_json).unwrap();
        saved.extend(
            old_ordinary_call()
                .iter()
                .map(|message| serde_json::to_value(message).unwrap()),
        );
        record.messages_json = serde_json::to_string(&saved).unwrap();
        storage.handle().upsert_run_context(&record).unwrap();
        old.resume_chat(run, run_config()).unwrap();
        all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
        old.send_message(run, "After the older call".into())
            .unwrap();
        all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    }

    let recipes = BTreeMap::from([(
        run,
        RecoveryRecipe {
            settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy: ResumePolicy::CoreOwned,
            goal_id: None,
            lane: None,
            descriptor: None,
        },
    )]);
    old.begin_planned_restart_quiesce(&recipes).unwrap();
    old.wait_quiesced().await.unwrap();
    let fence = old.fence_dispatch_restart().await.unwrap();
    let gate = runtime::quiesce::HostRestartGate::default();
    assert!(gate.transition(1, runtime::quiesce::HostRestartPhase::Sealing));
    let sealed = gate.sealed(&old, 1, fence).await.unwrap();
    let old_input = old
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .unwrap()
        .provider_input
        .unwrap();
    assert!(
        !old_input
            .request
            .tools
            .iter()
            .any(|tool| tool.name == providers::message::video::declaration().name),
        "the predecessor did not declare the tool"
    );
    let mut metadata = support::fixture_restart_metadata(RESTART);
    metadata.old_builtin_tool_names = old.restart_builtin_tool_names();
    metadata.planned_target_mut().unwrap().successor_build = "different-fixture-build".into();
    let tx = storage
        .handle()
        .mutate_restart(
            RESTART.into(),
            None,
            RestartMutation::Create(Box::new(metadata)),
        )
        .unwrap();
    let mut session = sealed.begin_capture(&old, &tx, recipes).unwrap();
    old.persist_restart_capture_expected(&mut session).unwrap();
    old.persist_restart_tool_snapshots(&mut session).unwrap();
    let committed = old.commit_restart_capture(&mut session).unwrap();
    storage
        .handle()
        .mutate_restart(
            RESTART.into(),
            Some(committed.revision),
            RestartMutation::Arm {
                nonce_hash: "fixture-nonce".into(),
            },
        )
        .unwrap();
    let before = bodies(&h);

    let (restarted, _model, mut events) =
        process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
    let db = storage::Database::open(&config).unwrap();
    let proof = support::inherited_fixture_proof(&db, &storage.handle())
        .unwrap()
        .unwrap();
    restarted.adopt_restart_handoff(proof).unwrap();
    let adopted = db.restart_transaction(RESTART).unwrap().unwrap();
    storage
        .handle()
        .mutate_restart(
            RESTART.into(),
            Some(adopted.revision),
            RestartMutation::Ready { at_ms: 123 },
        )
        .unwrap();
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
        members: BTreeMap::from([(run, run_config())]),
    };
    restarted.bind_thread_root("video-thread", run).unwrap();
    let models = restarted.pin_recovery_models(&authority);
    restarted
        .prepare_planned_component_tool_evidence(&paused, &authority, &models)
        .unwrap();
    let tx = db.restart_transaction(RESTART).unwrap().unwrap();
    let member = tx
        .expected
        .iter()
        .find(|member| member.run_id == run.to_string())
        .unwrap();
    let (evidence, consumed) = db
        .restart_tools_evidence(RESTART, &member.run_id, &member.incarnation)
        .unwrap()
        .unwrap();
    assert_eq!(
        evidence.boundary, !seeded,
        "a run that is offered video has the declaration as its one boundary: {evidence:?}"
    );
    assert!(consumed || !evidence.boundary);
    let reservation = restarted
        .reserve_automatic_activation(&paused.claim().manifest_id)
        .unwrap();
    let (activated, publication) = restarted
        .activate_component(paused, authority, reservation)
        .unwrap();
    assert_eq!(activated, [run]);
    publication.release();
    all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    restarted
        .send_message(run, "Actual followup".into())
        .unwrap();
    all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    restarted
        .send_message(run, "Reuse the new prefix".into())
        .unwrap();
    all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    restarted.cancel(run).unwrap();
    restarted.wait(run).await.unwrap();

    let requests = bodies(&h);
    let first_new = before.len();
    assert_eq!(requests.len(), first_new + 2);
    let sent_before = &requests[first_new - 1];
    let boundary = &requests[first_new];
    let reuse = &requests[first_new + 1];
    let usage = completed_requests(&all_events, run);
    assert_eq!(usage.len(), requests.len());
    let diagnoses = support::agent_diagnoses(&all_events);
    support::assert_no_unexpected_input(&all_events);
    // Independent of the runtime: what the predecessor sent is a prefix of what comes after, the
    // affinity and the instructions did not change, and only the tools may.
    assert_eq!(
        boundary["prompt_cache_key"],
        sent_before["prompt_cache_key"]
    );
    assert_eq!(boundary["model"], sent_before["model"]);
    assert_eq!(boundary["instructions"], sent_before["instructions"]);
    assert_eq!(
        boundary["input"].as_array().unwrap()[..sent_before["input"].as_array().unwrap().len()],
        sent_before["input"].as_array().unwrap()[..],
        "the history the predecessor sent is unchanged"
    );
    assert_append_only(Wire::Responses.protocol(), boundary, reuse).unwrap();
    assert_eq!(reuse["tools"], boundary["tools"]);
    assert!(
        usage[first_new + 1].1 >= usage[first_new].0,
        "the request after the boundary reuses its prefix"
    );
    if seeded {
        assert!(
            requests.iter().all(|request| !declares_video(request)),
            "video reading is never offered to this run"
        );
        assert_eq!(boundary["tools"], sent_before["tools"]);
        assert_append_only(Wire::Responses.protocol(), sent_before, boundary).unwrap();
        assert!(
            usage[first_new].1 >= usage[first_new - 1].0,
            "no boundary: the cache covers what the predecessor sent"
        );
        assert!(diagnoses[first_new].as_ref().unwrap().boundaries.is_empty());
        let sent = boundary["input"].to_string();
        assert!(sent.contains(READ_CALL) && sent.contains("old-call"));
    } else {
        assert!(!declares_video(sent_before));
        assert!(declares_video(boundary), "the successor declares the tool");
        let plain = |request: &Value| -> Vec<Value> {
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|tool| tool["type"] != "video_read")
                .cloned()
                .collect()
        };
        assert_eq!(
            plain(boundary),
            sent_before["tools"].as_array().unwrap().clone(),
            "the declaration is the only change in the tools"
        );
        assert_eq!(
            boundary["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|tool| tool["type"] == "video_read")
                .count(),
            1
        );
        assert!(
            usage[first_new].1 < usage[first_new - 1].0,
            "a changed catalog is actually cold"
        );
        assert_eq!(
            diagnoses[first_new].as_ref().unwrap().boundaries,
            [event_bus::CacheBoundary::HandoffTools]
        );
        assert_eq!(
            diagnoses[first_new].as_ref().unwrap().changed,
            [event_bus::CacheInputComponent::Tools]
        );
        assert!(
            diagnoses[first_new + 1]
                .as_ref()
                .unwrap()
                .boundaries
                .is_empty()
        );
    }
}

/// E6: the run read no video and the history is eligible; the successor declares the tool at
/// one tools-only boundary and the next turn reuses the new prefix (P).
#[tokio::test]
async fn a_planned_handoff_adds_the_video_declaration_at_one_tools_only_boundary() {
    handoff(false).await;
}

/// E11 (handoff): an older ordinary call under a reserved name keeps the run without video
/// reading: the update is not a boundary at all.
#[tokio::test]
async fn a_planned_handoff_of_a_run_that_is_not_offered_video_has_no_boundary() {
    handoff(true).await;
}

fn conversation() -> RunConfig {
    RunConfig {
        conversation: true,
        ..run_config()
    }
}

/// E7 (and E11 for a restart): the build is updated without a handoff. The run is restored from
/// its saved history and the first request carries the declaration when, and only when, the run
/// is offered video.
async fn cold_restart(seeded: bool) {
    let mut script = vec![text_response("completed")];
    if seeded {
        script.extend([text_response("resumed"), text_response("seeded")]);
    }
    script.extend([text_response("restored"), text_response("reuse")]);
    let h = harness_with_model(
        Wire::Responses,
        ASTRA,
        script,
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let current = settings(&h);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("video-cold.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(config.clone()).unwrap();
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        video: true,
        ..Default::default()
    });
    let (old, _model, mut events) = process_with_tools_and_catalog(
        &h,
        &current,
        &db,
        &config,
        Arc::new(BulkRead),
        Vec::new(),
        Some(predecessor),
    );
    let run = old
        .delegate_chat(
            "video-thread",
            Role::Worker,
            "Original task".into(),
            conversation(),
        )
        .unwrap();
    let mut all_events = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
    old.stop(run, runtime::StopScope::SelfOnly).unwrap();
    all_events.extend(through_phase(&mut events, run, AgentRunPhase::Stopped).await);
    old.wait(run).await.unwrap();
    if seeded {
        let mut record = storage::Database::open(&config)
            .unwrap()
            .run_context(&run.to_string())
            .unwrap()
            .unwrap();
        let mut saved: Vec<Value> = serde_json::from_str(&record.messages_json).unwrap();
        saved.extend(
            old_ordinary_call()
                .iter()
                .map(|message| serde_json::to_value(message).unwrap()),
        );
        record.messages_json = serde_json::to_string(&saved).unwrap();
        db.handle().upsert_run_context(&record).unwrap();
        old.resume_chat(run, conversation()).unwrap();
        all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
        old.send_message(run, "After the older call".into())
            .unwrap();
        all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
        old.stop(run, runtime::StopScope::SelfOnly).unwrap();
        all_events.extend(through_phase(&mut events, run, AgentRunPhase::Stopped).await);
        old.wait(run).await.unwrap();
    }
    let before = bodies(&h);

    let (new, _model, mut events) =
        process_with_read(&h, &current, &db, &config, Arc::new(BulkRead));
    new.resume_chat(run, conversation()).unwrap();
    all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Resume with the current build".into())
        .unwrap();
    all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Reuse the new prefix".into())
        .unwrap();
    all_events.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();

    let requests = bodies(&h);
    let first_new = before.len();
    assert_eq!(requests.len(), first_new + 2);
    let sent_before = &requests[first_new - 1];
    let boundary = &requests[first_new];
    let reuse = &requests[first_new + 1];
    let usage = completed_requests(&all_events, run);
    let diagnoses = support::agent_diagnoses(&all_events);
    assert_eq!(
        boundary["prompt_cache_key"],
        sent_before["prompt_cache_key"]
    );
    assert_eq!(boundary["instructions"], sent_before["instructions"]);
    assert_eq!(
        boundary["input"].as_array().unwrap()[..sent_before["input"].as_array().unwrap().len()],
        sent_before["input"].as_array().unwrap()[..],
        "the history the predecessor sent is unchanged"
    );
    assert_append_only(Wire::Responses.protocol(), boundary, reuse).unwrap();
    assert_eq!(reuse["tools"], boundary["tools"]);
    assert!(
        usage[first_new + 1].1 >= usage[first_new].0,
        "the new prefix is reused"
    );
    if seeded {
        assert!(requests.iter().all(|request| !declares_video(request)));
        assert_eq!(boundary["tools"], sent_before["tools"]);
        assert!(usage[first_new].1 >= usage[first_new - 1].0, "no boundary");
        assert!(diagnoses[first_new].as_ref().unwrap().boundaries.is_empty());
    } else {
        assert!(!declares_video(sent_before) && declares_video(boundary));
        let without: Vec<Value> = boundary["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| tool["type"] != "video_read")
            .cloned()
            .collect();
        assert_eq!(without, sent_before["tools"].as_array().unwrap().clone());
        assert!(
            usage[first_new].1 < usage[first_new - 1].0,
            "the changed catalog is cold"
        );
        assert_eq!(
            diagnoses[first_new].as_ref().unwrap().changed,
            [event_bus::CacheInputComponent::Tools]
        );
        assert!(
            diagnoses[first_new + 1]
                .as_ref()
                .unwrap()
                .boundaries
                .is_empty()
        );
    }
}

/// E7: a restart after an update declares the tool at one tools-only boundary.
#[tokio::test]
async fn a_restart_after_an_update_adds_the_video_declaration_at_one_tools_only_boundary() {
    cold_restart(false).await;
}

/// E11 (restart): a run that is not offered video has no boundary at the update.
#[tokio::test]
async fn a_restart_after_an_update_of_a_run_that_is_not_offered_video_has_no_boundary() {
    cold_restart(true).await;
}
