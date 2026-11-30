//! Reconnection is not a prompt replacement boundary.
use super::*;

fn release_recovery_claim(
    storage: &storage::Storage,
    config: &storage::StorageConfig,
    intent: &runtime::quiesce::ResumeIntent,
) {
    use storage::recovery::{RecoveryClaimRequest, RecoveryManifestRecord, RecoveryMemberRecord};
    let runtime::checkpoint::SnapshotReference::RunContext { receipt } =
        &intent.checkpoint.as_ref().unwrap().snapshot
    else {
        panic!("fixture requires a durable run-context checkpoint");
    };
    let id = intent.run_id.to_string();
    let revision = storage::Database::open(config)
        .unwrap()
        .resume_intent_revision(&id)
        .unwrap()
        .unwrap();
    let handle = storage.handle();
    // Exercise the released-claim Continue CAS, not automatic graph activation.
    handle
        .prepare_recovery_manifest(RecoveryManifestRecord {
            manifest_id: "cache-retirement".into(),
            schema_version: 2,
            committed: false,
            superseded: false,
            edges: vec![],
            members: vec![RecoveryMemberRecord {
                run_id: id.clone(),
                incarnation: intent.incarnation.clone(),
                intent_revision: revision,
                resume: true,
                snapshot: Some(receipt.clone()),
                record_json: "{}".into(),
            }],
        })
        .unwrap();
    handle
        .commit_recovery_manifest("cache-retirement".into())
        .unwrap();
    handle
        .claim_recovery_manifest(RecoveryClaimRequest {
            claim_id: "cache-claim".into(),
            manifest_id: "cache-retirement".into(),
            incarnations: vec![(id, "unpublished-incarnation".into())],
        })
        .unwrap();
    handle
        .release_recovery_claim("cache-claim".into(), "manual Continue".into())
        .unwrap();
}

#[tokio::test]
async fn safe_point_checkpoint_reuses_exact_prefix_after_reconnection() {
    assert_safe_point_cache(false).await;
}

#[tokio::test]
async fn released_inactive_compactions_reuse_exact_prefix_after_manual_recovery() {
    assert_safe_point_cache(true).await;
}

async fn assert_safe_point_cache(retire: bool) {
    let compact_cases: &[bool] = if retire { &[true] } else { &[false, true] };
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        for &compact in compact_cases {
            eprintln!(
                "safe-point cache fixture: {}, compact={compact}, retire={retire}",
                wire.provider_type()
            );
            let mut script = if compact {
                vec![
                    text_response(&"old analysis ".repeat(100)),
                    text_response(&"continued analysis ".repeat(100)),
                    text_response("new prefix"),
                    text_response("second"),
                    text_response("third"),
                ]
            } else {
                vec![
                    text_response("first"),
                    text_response("second"),
                    text_response("third"),
                ]
            };
            if compact && matches!(wire, Wire::Codex) {
                // Codex performs official compaction on the Responses endpoint;
                // this is a real extra request, not an ordinary model turn.
                script.insert(
                    2,
                    ScriptedResponse::compaction(
                        "safe-point-compaction",
                        MODEL,
                        "safe-point-opaque-prefix",
                    ),
                );
            }
            if retire {
                script.push(text_response("fourth"));
            }
            let mut harness = harness_with_wire(
                wire,
                script,
                1_000_000,
                Arc::new(BulkRead),
                vec![],
                None,
                0.5,
                |_| {},
            );
            let config = storage::StorageConfig {
                db_path: harness._directory.path().join("safe-point.db"),
                ..Default::default()
            };
            let storage = storage::Storage::open(config.clone()).unwrap();
            harness.runtime = harness
                .runtime
                .clone()
                .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
            let run_config = RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            };
            let run = harness
                .runtime
                .delegate_chat(
                    "safe-point",
                    Role::Worker,
                    "start".into(),
                    run_config.clone(),
                )
                .unwrap();
            let mut events =
                through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await;
            if compact {
                // Send the long response once before replacing its prefix. Without
                // this turn no provider ever saw the text the compaction removes.
                harness
                    .runtime
                    .send_message(run, "expand original prefix".into())
                    .unwrap();
                events.extend(
                    through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await,
                );
                harness.runtime.compact(run).unwrap();
                harness
                    .runtime
                    .send_message(run, "warm the compacted prefix".into())
                    .unwrap();
                events.extend(
                    through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await,
                );
            }
            harness.runtime.quiesce().await.unwrap();
            if !retire {
                harness
                    .runtime
                    .send_user_input(
                        run,
                        "pending across restart".into(),
                        Some("pending-safe-point".into()),
                    )
                    .unwrap();
            }
            let intent = harness
                .runtime
                .resume_intents()
                .unwrap()
                .into_iter()
                .find(|intent| intent.run_id == run)
                .unwrap();
            assert_eq!(intent.compactions.len(), usize::from(compact));
            let checkpoint = intent.checkpoint.as_ref().unwrap();
            let record = storage::Database::open(&config)
                .unwrap()
                .run_context(&run.to_string())
                .unwrap()
                .unwrap();
            assert!(checkpoint.snapshot.available(Some(&record)));
            let saved = intent.provider_input.as_ref().unwrap();
            assert!(!saved.request.messages.is_empty());
            assert!(!saved.request.tools.is_empty());
            // Independent wire identity: the saved key is exactly the one sent,
            // including Codex's deterministic UUID, not a newly minted incarnation.
            let requests = harness.mock.recorded_requests();
            let first = requests
                .iter()
                .find(|request| request.path == wire.path())
                .unwrap();
            match wire {
                Wire::ChatCompletions => assert_eq!(saved.affinity_key, run.to_string()),
                Wire::Responses | Wire::Codex => {
                    assert_eq!(first.body["prompt_cache_key"], saved.affinity_key)
                }
            }
            let round_trip: runtime::quiesce::ResumeIntent =
                serde_json::from_str(&serde_json::to_string(&intent).unwrap()).unwrap();
            assert_eq!(round_trip, intent);
            // In the active case the old task stays parked, as at a restart.
            // In the retired case Stop must persist an inactive intent before Continue.
            let old = harness.runtime.clone();
            if retire {
                release_recovery_claim(&storage, &config, &intent);
                old.stop(run, runtime::StopScope::SelfOnly).unwrap();
                events.extend(
                    through_phase(&mut harness.receiver, run, AgentRunPhase::Stopped).await,
                );
                old.wait(run).await.unwrap();
            }
            restart_runtime(&mut harness, &config, &storage);
            if retire {
                let inactive = harness
                    .runtime
                    .resume_intents()
                    .unwrap()
                    .into_iter()
                    .find(|intent| intent.run_id == run)
                    .unwrap();
                assert!(!inactive.active);
                assert_eq!(inactive.incarnation, intent.incarnation);
                assert!(inactive.compactions.is_empty());
                let mut expected = saved.clone();
                expected.request.messages.clear();
                assert_eq!(inactive.provider_input.as_ref(), Some(&expected));
                let restored_record = storage::Database::open(&config)
                    .unwrap()
                    .run_context(&run.to_string())
                    .unwrap()
                    .unwrap();
                assert_eq!(restored_record.checkpoints_json, record.checkpoints_json);
                harness
                    .runtime
                    .continue_goal(run, "continue after retirement".into(), run_config)
                    .unwrap();
            } else {
                harness.runtime.resume_chat(run, run_config).unwrap();
            }
            events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await);
            harness
                .runtime
                .send_message(run, "next input".into())
                .unwrap();
            events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await);
            harness
                .runtime
                .send_message(run, "another input".into())
                .unwrap();
            events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await);
            // Reconnect is not permission for a ModelSwitch re-summary.
            assert!(!events.iter().any(|event| matches!(
                &event.kind,
                EventKind::Compaction(CompactionEvent::Compacted {
                    reason: CompactionReason::ModelSwitch,
                    ..
                })
            )));
            // Both verifiers retain input-derived cache accounting and independent
            // HTTP prefix checks; the official call also reports compaction usage.
            if compact && matches!(wire, Wire::Codex) {
                verify_official_compaction_trace(&harness, run, &events);
            } else {
                verify_trace(&harness, run, &events, usize::from(compact));
            }
            let resumed = harness
                .runtime
                .resume_intents()
                .unwrap()
                .into_iter()
                .find(|intent| intent.run_id == run)
                .unwrap();
            if retire {
                assert!(resumed.active);
                assert_ne!(resumed.incarnation, intent.incarnation);
                assert_eq!(resumed.compactions, intent.compactions);
            } else {
                assert!(
                    resumed
                        .inputs
                        .iter()
                        .any(|input| input.id == "pending-safe-point"
                            && input.text == "pending across restart")
                );
            }
            harness.runtime.cancel(run).unwrap();
            harness.runtime.wait(run).await.unwrap();
            if !retire {
                old.cancel(run).unwrap();
                old.wait(run).await.unwrap();
            }
        }
    }
}

#[tokio::test]
async fn tools_applied_checkpoint_reuses_exact_prefix_after_reconnection() {
    restore_after_tools(false).await;
}

#[tokio::test]
async fn stop_pending_continue_reuses_exact_prefix_after_terminal_restore() {
    restore_after_tools(true).await;
}

async fn restore_after_tools(pending_continue: bool) {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        let tool = Arc::new(GatedRead {
            started: Notify::new(),
            release: Notify::new(),
            child_started: Notify::new(),
        });
        let mut harness = harness_with_wire(
            wire,
            vec![
                read_response(0),
                text_response("after tools"),
                text_response("second"),
                text_response("third"),
            ],
            1_000_000,
            tool.clone(),
            vec![],
            None,
            0.5,
            |_| {},
        );
        let config = storage::StorageConfig {
            db_path: harness._directory.path().join("tools-applied.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        harness.runtime = harness
            .runtime
            .clone()
            .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
        let run_config = RunConfig {
            conversation: true,
            interactive: true,
            keep_alive: true,
            ..Default::default()
        };
        let run = harness
            .runtime
            .delegate_chat(
                "tools-applied",
                Role::Worker,
                "start".into(),
                run_config.clone(),
            )
            .unwrap();
        tool.started.notified().await;
        if pending_continue {
            // Hold the tool, so Continue is certainly accepted before terminal
            // publication; no timing-based guess about the Stop boundary.
            harness
                .runtime
                .stop(run, runtime::StopScope::SelfOnly)
                .unwrap();
            harness
                .runtime
                .resume_chat(run, run_config.clone())
                .unwrap();
            assert!(
                harness
                    .runtime
                    .resume_intents()
                    .unwrap()
                    .iter()
                    .any(|i| i.run_id == run && i.resume_requested)
            );
            tool.release.notify_one();
        } else {
            harness.runtime.request_quiesce();
            tool.release.notify_one();
            harness.runtime.wait_quiesced().await.unwrap();
            let intent = harness
                .runtime
                .resume_intents()
                .unwrap()
                .into_iter()
                .find(|intent| intent.run_id == run)
                .unwrap();
            assert_eq!(
                intent.checkpoint.as_ref().unwrap().boundary,
                runtime::checkpoint::CheckpointBoundary::ToolsApplied
            );
            assert!(intent.tool_intent.is_empty());
        }
        // The tool-start signal guarantees that the first provider request has
        // completed. Collect its actual input-derived cache event, not a fixture.
        let mut events = Vec::new();
        loop {
            let event = harness.receiver.recv().await.unwrap();
            let completed = matches!(&event.kind, EventKind::Provider(ProviderEvent::RequestCompleted { run_id: Some(id), .. }) if id == &run.to_string());
            events.push(event);
            if completed {
                break;
            }
        }
        if pending_continue {
            // Both incarnations share the logical run ID. Consume the old
            // Stop terminal event before awaiting the resumed Waiting phase.
            events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Stopped).await);
        }
        let old = if pending_continue {
            None
        } else {
            let old = harness.runtime.clone();
            restart_runtime(&mut harness, &config, &storage);
            harness.runtime.resume_chat(run, run_config).unwrap();
            Some(old)
        };
        events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await);
        for input in ["next input", "another input"] {
            harness.runtime.send_message(run, input.into()).unwrap();
            events.extend(through_phase(&mut harness.receiver, run, AgentRunPhase::Waiting).await);
        }
        verify_trace(&harness, run, &events, 0);
        assert_eq!(
            harness
                .mock
                .recorded_requests()
                .iter()
                .filter(|request| request.path == wire.path())
                .count(),
            4
        );
        harness.runtime.cancel(run).unwrap();
        harness.runtime.wait(run).await.unwrap();
        if let Some(old) = old {
            old.cancel(run).unwrap();
            old.wait(run).await.unwrap();
        }
    }
}
