use super::fixture::Fixture;
use super::*;
use crate::{Role, RunConfig};
use std::{collections::BTreeMap, sync::atomic::Ordering};

fn intent_for_retirement(f: &Fixture) -> (RunId, String) {
    let run = f.runtime.reserve_run_id();
    let incarnation = f.runtime.reserve_run_id().to_string();
    f.runtime
        .admit_intent(
            run,
            incarnation.clone(),
            None,
            Role::Worker,
            "retire",
            &RunConfig::default(),
            false,
            false,
        )
        .unwrap();
    (run, incarnation)
}

fn replace_intent(f: &Fixture, run: RunId, incarnation: &str) -> ResumeIntent {
    let mut successor = f.intent(run);
    successor.incarnation = f.runtime.reserve_run_id().to_string();
    f._storage
        .handle()
        .save_resume_intent(
            storage::resume_intent::ResumeIntentRecord {
                run_id: run.to_string(),
                incarnation: successor.incarnation.clone(),
                payload: serde_json::to_string(&successor).unwrap(),
            },
            Some(incarnation.into()),
        )
        .unwrap();
    successor
}

#[tokio::test]
async fn superseded_retirement_is_local_but_generic_cas_failure_still_blocks_shutdown() {
    for retirement in [false, true] {
        let f = Fixture::new(0);
        let (run, incarnation) = intent_for_retirement(&f);
        let successor = replace_intent(&f, run, &incarnation);
        if retirement {
            f.runtime
                .end_intent(run, &incarnation, StopReason::Terminal);
            assert_eq!(f.runtime.quiesce_state(), QuiesceState::Running);
        } else {
            assert!(
                f.runtime
                    .shared
                    .quiesce
                    .update(
                        run,
                        &incarnation,
                        f.runtime.shared.run_store.get(),
                        |intent| intent.active = false
                    )
                    .is_err()
            );
            assert!(matches!(
                f.runtime.quiesce_state(),
                QuiesceState::Failed { .. }
            ));
        }
        assert_eq!(f.intent(run), successor);
        let fence = f
            .runtime
            .fence_dispatch_shutdown(|| async { Ok::<_, crate::RuntimeError>(()) })
            .await
            .unwrap();
        assert_eq!(
            f.runtime.drain_dispatch_tails(&fence).await.is_ok(),
            retirement
        );
        assert_eq!(f.intent(run), successor);
    }
}

#[tokio::test]
async fn only_unregistered_stops_discard_replaced_local_intents() {
    for reason in [StopReason::Cancelled, StopReason::OperatorStopped] {
        for registered in [false, true] {
            let f = Fixture::new(0);
            let (run, incarnation) = intent_for_retirement(&f);
            let successor = replace_intent(&f, run, &incarnation);
            f.runtime
                .note_fenced_intent_stop(run, &incarnation, reason, registered);
            assert_eq!(
                matches!(f.runtime.quiesce_state(), QuiesceState::Failed { .. }),
                registered
            );
            assert_eq!(
                f.runtime.shared.quiesce.lock().intents.contains_key(&run),
                registered
            );
            assert_eq!(f.intent(run), successor);
            let fence = f
                .runtime
                .fence_dispatch_shutdown(|| async { Ok::<_, crate::RuntimeError>(()) })
                .await
                .unwrap();
            assert_eq!(
                f.runtime.drain_dispatch_tails(&fence).await.is_ok(),
                !registered
            );
            assert_eq!(f.intent(run), successor);
        }
        let f = Fixture::new(0);
        let (run, incarnation) = intent_for_retirement(&f);
        let mut expected = f.intent(run);
        expected.stop_reason = Some(reason);
        expected.resume_requested = false;
        f.runtime
            .note_fenced_intent_stop(run, &incarnation, reason, false);
        assert_eq!(
            f.intent(run),
            expected,
            "a current pending admission stays active until joined"
        );
        assert!(expected.active);
        let revision = || {
            f.runtime
                .shared
                .run_store
                .get()
                .unwrap()
                .with_database(|db| db.resume_intent_revision(&run.to_string()))
                .unwrap()
        };
        let saved_revision = revision();
        f.runtime
            .note_fenced_intent_stop(run, &incarnation, reason, false);
        assert_eq!(
            revision(),
            saved_revision,
            "a repeated Stop must not advance revision"
        );
    }
}

#[tokio::test]
async fn obsolete_intent_writes_still_fail_shutdown_on_save_error() {
    for completed in [false, true] {
        let f = Fixture::new(0);
        let (run, incarnation) = intent_for_retirement(&f);
        *f.runtime.shared.quiesce.fault.lock().unwrap() = Some(StorageStep::Save);
        if completed {
            f.runtime
                .end_intent(run, &incarnation, StopReason::Terminal);
        } else {
            f.runtime
                .note_fenced_intent_stop(run, &incarnation, StopReason::Cancelled, false);
        }
        assert!(matches!(
            f.runtime.quiesce_state(),
            QuiesceState::Failed { .. }
        ));
        assert_eq!(
            f.runtime
                .shared
                .quiesce
                .lock()
                .pending_retirements
                .contains_key(&run),
            completed
        );
        let fence = f
            .runtime
            .fence_dispatch_shutdown(|| async { Ok::<_, crate::RuntimeError>(()) })
            .await
            .unwrap();
        assert!(f.runtime.drain_dispatch_tails(&fence).await.is_err());
    }
}

#[test]
fn terminal_retirement_retry_uses_current_local_intent_without_clearing_failure() {
    let f = Fixture::new(0);
    let (run, incarnation) = intent_for_retirement(&f);
    let quiesce = &f.runtime.shared.quiesce;
    let store = f.runtime.shared.run_store.get().unwrap();
    *quiesce.fault.lock().unwrap() = Some(StorageStep::Save);
    f.runtime
        .end_intent(run, &incarnation, StopReason::Cancelled);
    let failure = f.runtime.quiesce_state();
    quiesce
        .update(run, &incarnation, Some(store), |intent| {
            intent.resume_requested = true;
            intent.stop_reason = Some(StopReason::OperatorStopped);
            intent.inputs.push(DurableInput {
                id: "pending-input".into(),
                text: "not yet consumed".into(),
                trusted_user: true,
                model_preference_update: crate::ModelPreferenceUpdate::Keep,
            });
        })
        .unwrap();
    let mut expected = f.intent(run);
    assert!(expected.active);
    expected.active = false;
    expected.resume_requested = false;
    expected.stop_reason = Some(StopReason::Cancelled);

    quiesce
        .retry_terminal_retirement(run, &incarnation, store)
        .unwrap();
    assert_eq!(f.intent(run), expected);
    assert!(!quiesce.lock().pending_retirements.contains_key(&run));
    assert_eq!(f.runtime.quiesce_state(), failure);
}

#[test]
fn terminal_retirement_retry_never_updates_a_replacement() {
    for adopted in [false, true] {
        let f = Fixture::new(0);
        let (run, incarnation) = intent_for_retirement(&f);
        let quiesce = &f.runtime.shared.quiesce;
        let store = f.runtime.shared.run_store.get().unwrap();
        *quiesce.fault.lock().unwrap() = Some(StorageStep::Save);
        f.runtime
            .end_intent(run, &incarnation, StopReason::Terminal);
        let successor = replace_intent(&f, run, &incarnation);
        let revision = || {
            store
                .with_database(|db| db.resume_intent_revision(&run.to_string()))
                .unwrap()
        };
        let saved_revision = revision();
        if adopted {
            quiesce.adopt([successor.clone()], true);
        }

        let result = quiesce.retry_terminal_retirement(run, &incarnation, store);
        if adopted {
            assert!(result.is_ok());
            assert_eq!(quiesce.lock().intents.get(&run), Some(&successor));
        } else {
            assert!(
                matches!(result, Err(AdmissionError::Invalid(reason)) if reason == "stale resume intent incarnation")
            );
            assert!(!quiesce.lock().intents.contains_key(&run));
            assert!(!quiesce.lock().persisted.contains(&run));
        }
        assert!(!quiesce.lock().pending_retirements.contains_key(&run));
        assert_eq!(f.intent(run), successor);
        assert_eq!(revision(), saved_revision);
    }
}

/// For every stored manifest, and for an ID with none, the single-manifest plan is
/// the component the full plan lists.
pub(super) fn assert_component_matches_plan(runtime: &crate::AgentRuntime) {
    let plan = runtime.recovery_plan().unwrap();
    let loads = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .with_database(|db| db.recovery_manifests())
        .unwrap();
    let mut ids: Vec<_> = loads.into_iter().map(|load| load.manifest_id).collect();
    ids.push("no-such-manifest".into());
    for id in ids {
        assert_eq!(
            runtime.recovery_plan_component(&id).unwrap(),
            plan.components
                .iter()
                .find(|c| c.manifest_id == id)
                .cloned(),
            "{id}"
        );
    }
}

fn recipe(policy: ResumePolicy) -> RecoveryRecipe {
    RecoveryRecipe {
        settings_reference: crate::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
        policy,
        goal_id: Some("goal".into()),
        lane: None,
        descriptor: None,
    }
}
async fn capture(f: &Fixture, recipes: &BTreeMap<RunId, RecoveryRecipe>) -> Vec<RunRecoveryRecord> {
    let fence = f.runtime.fence_dispatch_restart().await.unwrap();
    f.runtime.drain_dispatch_tails(&fence).await.unwrap();
    f.runtime
        .capture_recovery_records(&f.runtime.fence_dispatch_restart().await.unwrap(), recipes)
        .unwrap()
}

#[tokio::test]
async fn core_owned_roundtrip_keeps_provider_prefix_without_activating() {
    let mut f = Fixture::new(1);
    let run = f.start();
    f.model.entered.notified().await;
    let wire = serde_json::to_value(f.model.input.lock().unwrap().as_ref().unwrap()).unwrap();
    f.runtime.request_quiesce();
    f.model.release.add_permits(1);
    f.entered.recv().await.unwrap();
    f.release[0].add_permits(1);
    f.completed.recv().await.unwrap();
    let records = capture(
        &f,
        &BTreeMap::from([(run, recipe(ResumePolicy::CoreOwned))]),
    )
    .await;
    let count = f.model.calls.load(Ordering::SeqCst);
    let ids = f
        .runtime
        .save_recovery_graph("roundtrip", &records)
        .unwrap();
    assert_eq!(ids.len(), 1);
    let plan = f.runtime.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1);
    assert_eq!(plan.components[0].runs, vec![run]);
    assert!(plan.report.recovered.is_empty());
    assert_eq!(
        serde_json::to_value(f.intent(run).provider_input.unwrap()).unwrap(),
        wire
    );
    assert_eq!(f.model.calls.load(Ordering::SeqCst), count);
    let loads = storage::Database::open(&f.config)
        .unwrap()
        .recovery_manifests()
        .unwrap();
    assert!(
        !loads[0].record.as_ref().unwrap().members[0]
            .record_json
            .contains("provider_input")
    );
    assert!(!serde_json::to_string(&plan).unwrap().contains("request"));
    f.cleanup(run).await;
}

#[tokio::test]
async fn root_policy_is_inherited_and_unfinished_wait_is_blocked_in_06a() {
    let f = Fixture::new(0);
    let root = f.runtime.delegate_background(
        Role::Orchestrator,
        "root".into(),
        RunConfig {
            keep_alive: true,
            ..Default::default()
        },
    );
    let child = f
        .runtime
        .delegate_background_as_child(
            root,
            Role::Worker,
            "child",
            RunConfig {
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut records = capture(
        &f,
        &BTreeMap::from([(root, recipe(ResumePolicy::CoreOwned))]),
    )
    .await;
    assert!(
        records
            .iter()
            .all(|r| r.recipe.policy == ResumePolicy::CoreOwned)
    );
    records
        .iter_mut()
        .find(|r| r.run_id == root)
        .unwrap()
        .waits
        .push(DurableWait {
            requester: root,
            targets: vec![child],
            mode: DurableWaitMode::All,
            tool_call_id: "original-wait".into(),
            completions: vec![],
            questions: vec![ObservedGeneration {
                id: "question".into(),
                generation: 2,
            }],
            answers: vec![],
            continuation: WaitContinuation {
                tool_name: "wait".into(),
                legacy_result: false,
                consume_mailbox: true,
                payload: None,
            },
        });
    // The 06a reason now means an invalid ToolsWaiting proof, not a blanket
    // rejection of waits: this forged ID has no unfinished tool-use or boundary.
    let snapshot = f
        .runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(root)
        .unwrap()
        .unwrap();
    assert!(
        crate::restore::validate_recovery_waits(
            &snapshot,
            &records.iter().find(|r| r.run_id == root).unwrap().waits,
        )
        .is_err()
    );
    assert_eq!(
        f.runtime
            .save_recovery_graph("wait", &records)
            .unwrap()
            .len(),
        1
    );
    let plan = f.runtime.recovery_plan().unwrap();
    assert!(plan.components.is_empty());
    assert!(
        plan.report
            .blocked
            .iter()
            .any(|b| b.reason == RecoveryReason::UnfinishedWaitUnsupportedIn06a)
    );
    assert_component_matches_plan(&f.runtime);
    f.cleanup(root).await;
    f.cleanup(child).await;
}

#[tokio::test]
async fn unknown_ownership_cli_and_orphan_intents_never_become_candidates() {
    for policy in [
        ResumePolicy::Unsupported,
        ResumePolicy::CliInvocation {
            invocation_id: "invocation".into(),
            planned_handoff: Some("handoff-id".into()),
        },
    ] {
        let f = Fixture::new(0);
        let run = f.start();
        let records = capture(&f, &BTreeMap::from([(run, recipe(policy.clone()))])).await;
        let before = f.runtime.recovery_plan().unwrap();
        assert!(before.components.is_empty());
        assert!(
            before
                .report
                .skipped
                .iter()
                .any(|s| s.reason == RecoveryReason::NoCommittedManifest)
        );
        f.runtime.save_recovery_graph("policy", &records).unwrap();
        let plan = f.runtime.recovery_plan().unwrap();
        assert!(plan.components.is_empty());
        let expected = if policy == ResumePolicy::Unsupported {
            RecoveryReason::UnknownOwnership
        } else {
            RecoveryReason::CliContinuityRequired
        };
        assert!(plan.report.blocked.iter().any(|b| b.reason == expected));
        assert_component_matches_plan(&f.runtime);
        f.cleanup(run).await;
    }
}

#[tokio::test]
async fn prepared_claim_after_reopen_is_not_misdecoded_as_a_new_incarnation() {
    let f = Fixture::new(0);
    let run = f.start();
    let records = capture(
        &f,
        &BTreeMap::from([(run, recipe(ResumePolicy::CoreOwned))]),
    )
    .await;
    let ids = f.runtime.save_recovery_graph("claim", &records).unwrap();
    let before = f.intent(run);
    f._storage
        .handle()
        .claim_recovery_manifest(storage::recovery::RecoveryClaimRequest {
            claim_id: "prepared".into(),
            manifest_id: ids[0].clone(),
            incarnations: vec![(run.to_string(), "next-incarnation".into())],
        })
        .unwrap();
    assert_eq!(f.intent(run), before);
    f._storage.close();
    assert_component_matches_plan(&f.runtime);
    let plan = f.runtime.recovery_plan().unwrap();
    assert!(plan.components.is_empty());
    assert!(
        plan.report
            .blocked
            .iter()
            .any(|b| b.reason == RecoveryReason::PendingClaim)
    );
}

#[tokio::test]
async fn file_backed_reopen_isolates_bad_member_payload_attributes_edges_and_intent() {
    for damage in ["member", "attribute", "edge", "intent", "claim"] {
        let f = Fixture::new(0);
        let bad = f.start();
        let healthy = f.start();
        let records = capture(
            &f,
            &BTreeMap::from([
                (bad, recipe(ResumePolicy::CoreOwned)),
                (healthy, recipe(ResumePolicy::CoreOwned)),
            ]),
        )
        .await;
        f.runtime
            .save_recovery_graph("corruption", &records)
            .unwrap();
        if damage == "claim" {
            let manifests = storage::Database::open(&f.config)
                .unwrap()
                .recovery_manifests()
                .unwrap();
            let manifest_id = manifests
                .iter()
                .find(|m| {
                    m.record
                        .as_ref()
                        .unwrap()
                        .members
                        .iter()
                        .any(|r| r.run_id == bad.to_string())
                })
                .unwrap()
                .manifest_id
                .clone();
            f._storage
                .handle()
                .claim_recovery_manifest(storage::recovery::RecoveryClaimRequest {
                    claim_id: "damaged-claim".into(),
                    manifest_id,
                    incarnations: vec![(bad.to_string(), "new".into())],
                })
                .unwrap();
        }
        f._storage.close();
        let sql = rusqlite::Connection::open(&f.config.db_path).unwrap();
        match damage {
            "claim" => {
                sql.execute(
                    "UPDATE recovery_claim_members SET reserved_revision='broken' WHERE run_id=?1",
                    [bad.to_string()],
                )
                .unwrap();
            }
            "member" => {
                sql.execute(
                    "UPDATE recovery_members SET record_json='broken' WHERE run_id=?1",
                    [bad.to_string()],
                )
                .unwrap();
            }
            "attribute" => {
                sql.execute(
                    "UPDATE recovery_members SET intent_revision='broken' WHERE run_id=?1",
                    [bad.to_string()],
                )
                .unwrap();
            }
            "edge" => {
                sql.execute("UPDATE recovery_manifests SET edge_count=1 WHERE manifest_id IN(SELECT manifest_id FROM recovery_members WHERE run_id=?1)", [bad.to_string()]).unwrap();
            }
            _ => {
                sql.execute(
                    "UPDATE resume_intents SET payload='broken' WHERE run_id=?1",
                    [bad.to_string()],
                )
                .unwrap();
            }
        }
        drop(sql);
        let plan = f.runtime.recovery_plan().unwrap();
        assert_eq!(plan.components.len(), 1, "{damage}: {plan:?}");
        assert_eq!(plan.components[0].runs, vec![healthy]);
        assert!(!plan.report.blocked.is_empty());
        assert_component_matches_plan(&f.runtime);
        if damage == "intent" {
            let captured = f
                .runtime
                .capture_recovery_records(
                    &f.runtime.fence_dispatch_restart().await.unwrap(),
                    &BTreeMap::new(),
                )
                .unwrap();
            assert!(captured.iter().any(|r| r.run_id == healthy));
            assert!(!captured.iter().any(|r| r.run_id == bad));
        }
    }
}

#[tokio::test]
async fn capture_keeps_mailbox_consumed_receipts_and_user_reset_budget() {
    let f = Fixture::new(0);
    let root = f.runtime.delegate_background(
        Role::Orchestrator,
        "root".into(),
        RunConfig {
            keep_alive: true,
            ..Default::default()
        },
    );
    let child = f
        .runtime
        .delegate_background_as_child(
            root,
            Role::Worker,
            "child",
            RunConfig {
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    let consumed = f
        .runtime
        .send_agent_message(
            root,
            child,
            event_bus::AgentMessageKind::Send,
            "consumed",
            None,
        )
        .unwrap();
    f.runtime.take_inbox(child).unwrap();
    let held_id = f
        .runtime
        .send_agent_message(root, child, event_bus::AgentMessageKind::Send, "held", None)
        .unwrap();
    let held = f.runtime.take_inbox(child).unwrap().pop().unwrap();
    let queued = f
        .runtime
        .send_agent_message(
            root,
            child,
            event_bus::AgentMessageKind::Send,
            "queued",
            None,
        )
        .unwrap();
    f.runtime.reset_auto_wakes(root);
    let fence = f.runtime.fence_dispatch_restart().await.unwrap();
    f.runtime.drain_dispatch_tails(&fence).await.unwrap();
    // Seed the held delivery only after the reset's question recovery has
    // finished: that retry moves held deliveries to a live child's mailbox.
    f.runtime
        .shared
        .held_messages
        .lock()
        .unwrap()
        .insert(child, vec![crate::mailbox::QueuedMessage::explicit(held)]);
    let records = f
        .runtime
        .capture_recovery_records(
            &fence,
            &BTreeMap::from([(root, recipe(ResumePolicy::CoreOwned))]),
        )
        .unwrap();
    let child_record = records.iter().find(|r| r.run_id == child).unwrap();
    assert!(
        child_record
            .deliveries
            .iter()
            .any(|d| d.message_id == consumed
                && d.state == DurableDeliveryState::Consumed
                && d.consumed_receipt.is_some())
    );
    assert!(
        child_record
            .deliveries
            .iter()
            .any(|d| d.message_id == queued && d.state == DurableDeliveryState::Mailbox)
    );
    assert!(
        records
            .iter()
            .all(|r| r.user_reset_generation == 1 && r.auto_wakes == 0)
    );
    assert!(
        child_record
            .deliveries
            .iter()
            .any(|d| d.message_id == held_id && d.state == DurableDeliveryState::Held)
    );
    assert_eq!(
        f.runtime
            .shared
            .held_messages
            .lock()
            .unwrap()
            .get(&child)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(f.runtime.take_inbox(child).unwrap().len(), 1);
    f.cleanup(root).await;
    f.cleanup(child).await;
}

#[tokio::test]
async fn saving_a_bad_component_does_not_prevent_a_later_healthy_component_commit() {
    for missing_endpoint in [false, true] {
        let f = Fixture::new(0);
        let mut ids = [f.start(), f.start()];
        ids.sort();
        let [bad, healthy] = ids;
        let recipes = BTreeMap::from([
            (bad, recipe(ResumePolicy::CoreOwned)),
            (healthy, recipe(ResumePolicy::CoreOwned)),
        ]);
        let mut records = capture(&f, &recipes).await;
        let broken = records.iter_mut().find(|r| r.run_id == bad).unwrap();
        if missing_endpoint {
            broken.parent = Some(RunId::new(0));
        } else {
            broken.old_incarnation = "wrong".into();
        }
        assert!(
            f.runtime
                .save_recovery_graph("independent", &records)
                .is_err()
        );
        let plan = f.runtime.recovery_plan().unwrap();
        assert_eq!(plan.components.len(), 1);
        assert_eq!(plan.components[0].runs, vec![healthy]);
        assert!(
            plan.report
                .skipped
                .iter()
                .any(|s| s.runs == [bad] && s.reason == RecoveryReason::NoCommittedManifest)
        );
        f.cleanup(bad).await;
        f.cleanup(healthy).await;
    }
}

#[tokio::test]
async fn a_corrupt_snapshot_descriptor_does_not_abort_other_components_capture() {
    let f = Fixture::new(0);
    let bad = f.start();
    let healthy = f.start();
    let recipes = BTreeMap::from([
        (bad, recipe(ResumePolicy::CoreOwned)),
        (healthy, recipe(ResumePolicy::CoreOwned)),
    ]);
    capture(&f, &recipes).await;
    f._storage
        .handle()
        .upsert_run_context(&storage::RunContextRecord {
            run_id: bad.to_string(),
            role: "worker".into(),
            name: "damaged descriptor".into(),
            parent_run_id: None,
            // Storage accepts JSON; typed descriptor validation belongs to runtime.
            config_json: "{}".into(),
            messages_json: "[]".into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Stopped".into(),
            restorable: true,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        })
        .unwrap();
    let captured = f
        .runtime
        .capture_recovery_records(&f.runtime.fence_dispatch_restart().await.unwrap(), &recipes)
        .unwrap();
    assert_eq!(
        captured.iter().map(|r| r.run_id).collect::<Vec<_>>(),
        vec![healthy]
    );
    f.runtime
        .save_recovery_graph("descriptor-isolation", &captured)
        .unwrap();
    let plan = f.runtime.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1);
    assert_eq!(plan.components[0].runs, vec![healthy]);
    f.cleanup(bad).await;
    f.cleanup(healthy).await;
}

#[tokio::test]
async fn stopped_child_with_interrupted_tool_does_not_block_its_report_recipient() {
    let mut f = Fixture::new(1);
    let parent = f.runtime.delegate_background(
        Role::Orchestrator,
        "parent".into(),
        RunConfig {
            keep_alive: true,
            ..Default::default()
        },
    );
    let child = f
        .runtime
        .delegate_background_as_child(
            parent,
            Role::Worker,
            "child",
            RunConfig {
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    // Both loops are inside a tool; stopping the child must leave evidence of
    // its interrupted call, while the parent's call completes before capture.
    f.model.release.add_permits(2);
    f.entered.recv().await.unwrap();
    f.entered.recv().await.unwrap();
    f.runtime.stop(child, crate::StopScope::SelfOnly).unwrap();
    assert_eq!(
        f.runtime.wait(child).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    assert!(!f.intent(child).tool_intent.is_empty());
    f.runtime.request_quiesce();
    f.release[0].add_permits(1);
    f.completed.recv().await.unwrap();
    f.runtime.wait_quiesced().await.unwrap();
    let records = capture(
        &f,
        &BTreeMap::from([(parent, recipe(ResumePolicy::CoreOwned))]),
    )
    .await;
    let recipient = records.iter().find(|r| r.run_id == parent).unwrap();
    assert!(recipient.deliveries.iter().any(
        |d| matches!(d.notice, DurableNotice::Completion { child: sender, .. } if sender == child)
    ));
    assert_eq!(
        f.runtime
            .save_recovery_graph("stopped-report", &records)
            .unwrap()
            .len(),
        1
    );
    let plan = f.runtime.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1, "{plan:?}");
    assert_eq!(plan.components[0].runs, vec![parent]);
    assert!(
        plan.report
            .skipped
            .iter()
            .any(|s| s.runs == [child] && s.reason == RecoveryReason::OperatorStopped)
    );
    assert_component_matches_plan(&f.runtime);
    // A separate runtime prepares; a second reopen must still adopt the parent
    // while preserving the stopped endpoint and its interrupted-tool evidence.
    let first = super::recovery_06b_tests::new_process(&f);
    let paused = super::recovery_06b_tests::prepare(&f, &first);
    let claim = paused.claim().clone();
    drop(paused);
    drop(first);
    let bus = std::sync::Arc::new(event_bus::EventBus::new(256));
    let restored = crate::AgentRuntime::new(
        bus,
        f.runtime.shared.executor.lock().unwrap().clone(),
        f.model.clone(),
    )
    .with_run_store(crate::RunStore::open(&f.config, f._storage.handle()).unwrap());
    restored.install_planned_recovery_fixture().unwrap();
    let root = f._dir.path().join("ownership");
    let leases =
        storage::shared_with_wait(&f.config.db_path, &root, std::time::Duration::ZERO).unwrap();
    let startup = leases
        .recovery_startup_complete(&f.config.db_path, &root)
        .unwrap();
    let proof = f
        ._storage
        .handle()
        .validate_prepared_claim(claim.claim_id.clone(), &startup, &root)
        .unwrap();
    let authority = crate::CurrentRecoveryAuthority {
        members: BTreeMap::from([(
            parent,
            RunConfig {
                keep_alive: true,
                ..Default::default()
            },
        )]),
    };
    let db = storage::Database::open(&f.config).unwrap();
    let before = db.recovery_claim_snapshot(&claim.claim_id).unwrap();
    let calls = f.model.calls.load(Ordering::SeqCst);
    let mut adopted = restored
        .adopt_prepared_claim(proof, startup, &root, &authority)
        .unwrap();
    assert_eq!(adopted.claim(), &claim);
    restored
        .restore_relations_and_continuations(&mut adopted)
        .unwrap();
    assert_eq!(db.recovery_claim_snapshot(&claim.claim_id).unwrap(), before);
    let terminal =
        ResumeIntent::decode(db.resume_intent(&child.to_string()).unwrap().unwrap()).unwrap();
    assert!(!terminal.tool_intent.is_empty());
    assert_eq!(terminal.stop_reason, Some(StopReason::OperatorStopped));
    assert!(restored.list_agents().is_empty());
    assert_eq!(f.model.calls.load(Ordering::SeqCst), calls);
    let terminal_before = db.resume_intent(&child.to_string()).unwrap();
    assert_eq!(
        ({
            let reservation = restored
                .reserve_automatic_activation(&(adopted).claim().manifest_id)
                .unwrap();
            restored.activate_component(adopted, authority, reservation)
        })
        .unwrap()
        .0,
        [parent]
    );
    // Drive the one resumed parent turn through a real tool and back to a safe
    // point. The stopped child must not create a model request or replay its call.
    f.model.release.add_permits(1);
    assert_eq!(f.entered.recv().await, Some(0));
    restored.request_quiesce();
    f.release[0].add_permits(1);
    assert_eq!(f.completed.recv().await, Some(0));
    restored.wait_quiesced().await.unwrap();
    assert_eq!(f.model.calls.load(Ordering::SeqCst), calls + 1);
    assert_eq!(
        f.model.input.lock().unwrap().as_ref().unwrap().affinity_key,
        parent.to_string()
    );
    assert!(f.entered.try_recv().is_err());
    assert_eq!(
        db.resume_intent(&child.to_string()).unwrap(),
        terminal_before
    );
    restored.cancel(parent).unwrap();
    restored.wait(parent).await.unwrap();
    f.cleanup(parent).await;
}

#[tokio::test]
async fn historical_deliveries_keep_receipts_without_requiring_missing_or_tombstoned_senders() {
    for damage in ["missing", "tombstoned"] {
        let f = Fixture::new(0);
        let recipient = f.start();
        let sender = f
            .runtime
            .delegate_background_as_child(
                recipient,
                Role::Worker,
                "historical sender",
                RunConfig {
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let consumed = f
            .runtime
            .send_agent_message(
                sender,
                recipient,
                event_bus::AgentMessageKind::Send,
                "consumed",
                None,
            )
            .unwrap();
        f.runtime.take_inbox(recipient).unwrap();
        let held_id = f
            .runtime
            .send_agent_message(
                sender,
                recipient,
                event_bus::AgentMessageKind::Send,
                "held",
                None,
            )
            .unwrap();
        let held = f.runtime.take_inbox(recipient).unwrap().pop().unwrap();
        let mailbox = f
            .runtime
            .send_agent_message(
                sender,
                recipient,
                event_bus::AgentMessageKind::Send,
                "queued",
                None,
            )
            .unwrap();
        let fence = f.runtime.fence_dispatch_restart().await.unwrap();
        f.runtime.drain_dispatch_tails(&fence).await.unwrap();
        f.runtime.shared.held_messages.lock().unwrap().insert(
            recipient,
            vec![crate::mailbox::QueuedMessage::explicit(held)],
        );
        let sql = rusqlite::Connection::open(&f.config.db_path).unwrap();
        if damage == "missing" {
            sql.execute(
                "DELETE FROM resume_intents WHERE run_id=?1",
                [sender.to_string()],
            )
            .unwrap();
        } else {
            sql.execute("INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES(?1,'thread','family')", [sender.to_string()]).unwrap();
        }
        drop(sql);
        let records = f
            .runtime
            .capture_recovery_records(
                &f.runtime.fence_dispatch_restart().await.unwrap(),
                &BTreeMap::from([(recipient, recipe(ResumePolicy::CoreOwned))]),
            )
            .unwrap();
        assert_eq!(records.len(), 1);
        let deliveries = &records[0].deliveries;
        assert!(deliveries.iter().any(|d| d.message_id == consumed
            && d.state == DurableDeliveryState::Consumed
            && d.consumed_receipt.is_some()));
        assert!(
            deliveries
                .iter()
                .any(|d| d.message_id == held_id && d.state == DurableDeliveryState::Held)
        );
        assert!(
            deliveries
                .iter()
                .any(|d| d.message_id == mailbox && d.state == DurableDeliveryState::Mailbox)
        );
        let ids = f
            .runtime
            .save_recovery_graph("historical", &records)
            .unwrap();
        assert_eq!(ids.len(), 1);
        let db = storage::Database::open(&f.config).unwrap();
        assert!(
            db.recovery_manifests().unwrap()[0]
                .record
                .as_ref()
                .unwrap()
                .edges
                .is_empty()
        );
        let plan = f.runtime.recovery_plan().unwrap();
        assert_eq!(plan.components.len(), 1, "{damage}: {plan:?}");
        assert_eq!(plan.components[0].runs, vec![recipient]);
        f.cleanup(recipient).await;
        // Sender evidence was deliberately removed; do not expect a durable
        // stopped intent for it, but still join its in-memory loop.
        let _ = f.runtime.cancel(sender);
        let _ = f.runtime.wait(sender).await;
    }
}

#[tokio::test]
async fn a_consumed_receipt_does_not_merge_independent_live_components() {
    let f = Fixture::new(0);
    let sender = f.start();
    let recipient = f.start();
    let mut records = capture(
        &f,
        &BTreeMap::from([
            (sender, recipe(ResumePolicy::CoreOwned)),
            (recipient, recipe(ResumePolicy::CoreOwned)),
        ]),
    )
    .await;
    // Historical sent receipts can outlive the relationship that originally
    // authorized the delivery; they are evidence, not a resumption dependency.
    records
        .iter_mut()
        .find(|r| r.run_id == recipient)
        .unwrap()
        .deliveries
        .push(DurableDelivery {
            message_id: "historical-receipt".into(),
            sender,
            recipient,
            sequence: 0,
            state: DurableDeliveryState::Consumed,
            consumed_receipt: Some("historical-receipt".into()),
            notice: DurableNotice::Explicit,
            message: None,
        });
    assert_eq!(
        f.runtime
            .save_recovery_graph("independent-receipt", &records)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(f.runtime.recovery_plan().unwrap().components.len(), 2);
    assert_component_matches_plan(&f.runtime);
    f.cleanup(sender).await;
    f.cleanup(recipient).await;
}

#[tokio::test]
async fn blocked_component_reports_all_members_without_orphan_double_accounting() {
    for corrupt_payload in [false, true] {
        let f = Fixture::new(0);
        let root = f.runtime.delegate_background(
            Role::Orchestrator,
            "parent".into(),
            RunConfig {
                keep_alive: true,
                ..Default::default()
            },
        );
        let child = f
            .runtime
            .delegate_background_as_child(
                root,
                Role::Worker,
                "child",
                RunConfig {
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let records = capture(
            &f,
            &BTreeMap::from([(root, recipe(ResumePolicy::Unsupported))]),
        )
        .await;
        f.runtime
            .save_recovery_graph("blocked-members", &records)
            .unwrap();
        if corrupt_payload {
            let sql = rusqlite::Connection::open(&f.config.db_path).unwrap();
            sql.execute(
                "UPDATE recovery_members SET record_json='broken' WHERE run_id=?1",
                [child.to_string()],
            )
            .unwrap();
        }
        let plan = f.runtime.recovery_plan().unwrap();
        assert!(plan.components.is_empty());
        let mut expected = vec![root, child];
        expected.sort();
        assert_eq!(plan.report.blocked.len(), 1, "{plan:?}");
        assert_eq!(plan.report.blocked[0].runs, expected);
        assert!(
            !plan
                .report
                .skipped
                .iter()
                .any(|s| s.reason == RecoveryReason::NoCommittedManifest),
            "{plan:?}"
        );
        assert_component_matches_plan(&f.runtime);
        f.cleanup(root).await;
        f.cleanup(child).await;
    }
}

#[tokio::test]
async fn unknown_settings_selector_is_held_without_execution_or_claim() {
    for selector in ["", "current-host-profile", "evorch/core/current/v2"] {
        let f = Fixture::new(0);
        let run = f.start();
        let mut current = recipe(ResumePolicy::CoreOwned);
        current.settings_reference = selector.into();
        let records = capture(&f, &BTreeMap::from([(run, current)])).await;
        f.runtime
            .save_recovery_graph("unknown-settings", &records)
            .unwrap();
        let plan = f.runtime.recovery_plan().unwrap();
        assert!(plan.components.is_empty());
        assert!(
            plan.report
                .blocked
                .iter()
                .any(|entry| entry.reason == RecoveryReason::CurrentSettingsRequired)
        );
        assert!(
            storage::Database::open(&f.config)
                .unwrap()
                .recovery_claims()
                .unwrap()
                .is_empty()
        );
        assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
        assert_component_matches_plan(&f.runtime);
        f.cleanup(run).await;
    }
}

#[tokio::test(start_paused = true)]
async fn tool_approval_pending_is_not_a_restart_safe_point_or_a_durable_continuation() {
    let mut f = Fixture::with_approval(1, false, true);
    let bus = f.runtime.event_bus();
    let mut events = bus.subscribe();
    let run = f.start();
    f.model.release.add_permits(1);
    loop {
        if matches!(
            events.recv().await.unwrap().kind,
            event_bus::EventKind::Tool(event_bus::ToolEvent::ApprovalRequested { .. })
        ) {
            break;
        }
    }
    let registry = sandbox::approval::ApprovalRegistry::for_bus(&bus);
    let pending = registry.list_pending(None, 10);
    assert_eq!(pending.len(), 1);
    let waiter = f.runtime.fence_dispatch_restart();
    tokio::pin!(waiter);
    assert!(futures_util::poll!(&mut waiter).is_pending());
    let approval_blocker = |runtime: &crate::AgentRuntime| {
        runtime
            .restart_blockers()
            .iter()
            .any(|b| b.run == run && b.kind == crate::quiesce::RestartBlockerKind::ApprovalPending)
    };
    assert!(
        approval_blocker(&f.runtime),
        "{:?}",
        f.runtime.restart_blockers()
    );
    assert_eq!(f.runtime.pending_approvals().len(), 1);
    assert!(!f.intent(run).tool_intent.is_empty());
    assert!(f.intent(run).checkpoint.is_none());
    assert!(
        f.entered.is_empty(),
        "the tool must not execute before approval"
    );
    registry
        .resolve(
            &pending[0].id,
            pending[0].revision,
            sandbox::approval::ApprovalDecision::Approve,
            sandbox::approval::ApprovalProvenance {
                actor: sandbox::approval::ApprovalActor::Human,
                surface: sandbox::approval::ApprovalSurface::Cli,
            },
        )
        .unwrap();
    assert!(!approval_blocker(&f.runtime));
    assert_eq!(f.entered.recv().await, Some(0));
    assert!(
        futures_util::poll!(&mut waiter).is_pending(),
        "approval alone does not complete the tool"
    );
    f.release[0].add_permits(1);
    assert_eq!(f.completed.recv().await, Some(0));
    let fence = waiter.await.unwrap();
    f.runtime.drain_dispatch_tails(&fence).await.unwrap();
    let records = f
        .runtime
        .capture_recovery_records(
            &fence,
            &BTreeMap::from([(run, recipe(ResumePolicy::CoreOwned))]),
        )
        .unwrap();
    assert!(records.iter().any(|record| record.run_id == run));
    assert!(registry.list_pending(None, 10).is_empty());
    f.cleanup(run).await;
}
