use super::{fixture::Fixture, *};
use crate::escalation_review::support::SingleQuestion as _;
use crate::{AgentRuntime, Role, RunConfig, StopScope};
use event_bus::EventBus;
#[path = "recovery_06c_tests.rs"]
mod prepared_adoption;
use std::{collections::BTreeMap, sync::Arc, sync::atomic::Ordering};

async fn saved(f: &Fixture) -> RunId {
    saved_with_compactions(f, Vec::new()).await
}

async fn saved_with_compactions(
    f: &Fixture,
    compactions: Vec<crate::CompactionCheckpoint>,
) -> RunId {
    let run = f.start();
    f.runtime.request_quiesce();
    f.runtime.wait_quiesced().await.unwrap();
    let fence = f.runtime.fence_dispatch_restart().await.unwrap();
    f.runtime.drain_dispatch_tails(&fence).await.unwrap();
    if !compactions.is_empty() {
        // Seed the durable intent copy before capture so the manifest records
        // the writer-assigned revision that will actually be claimed.
        let mut intent = f.intent(run);
        intent.compactions = compactions;
        f._storage
            .handle()
            .save_resume_intent(
                storage::resume_intent::ResumeIntentRecord {
                    run_id: run.to_string(),
                    incarnation: intent.incarnation.clone(),
                    payload: serde_json::to_string(&intent).unwrap(),
                },
                Some(intent.incarnation),
            )
            .unwrap();
    }
    let recipe = RecoveryRecipe {
        settings_reference: crate::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
        policy: ResumePolicy::CoreOwned,
        goal_id: None,
        lane: None,
        descriptor: None,
    };
    let records = f
        .runtime
        .capture_recovery_records(
            &f.runtime.fence_dispatch_restart().await.unwrap(),
            &BTreeMap::from([(run, recipe)]),
        )
        .unwrap();
    f.runtime
        .save_recovery_graph("paused-test", &records)
        .unwrap();
    run
}
// Logical fixture: this handle retains the SAME adopted successor epoch.
// Physical cold launches never install the proof and are covered separately.
pub(super) fn new_process(f: &Fixture) -> AgentRuntime {
    let bus = Arc::new(EventBus::new(256));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        f.model.clone(),
    )
    .with_run_store(RunStore::open(&f.config, f._storage.handle()).unwrap());
    runtime.install_planned_recovery_fixture().unwrap();
    runtime
}
pub(super) fn prepare(f: &Fixture, runtime: &AgentRuntime) -> crate::PausedRecoveryComponent {
    let root = f._dir.path().join("ownership");
    let leases =
        storage::shared_with_wait(&f.config.db_path, &root, std::time::Duration::ZERO).unwrap();
    let startup = leases
        .recovery_startup_complete(&f.config.db_path, &root)
        .unwrap();
    let plan = runtime.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1, "{plan:?}");
    runtime
        .prepare_component(&plan.components[0], startup, &root)
        .unwrap()
}

fn adopt_for_stop(
    f: &Fixture,
    runtime: &AgentRuntime,
    paused: crate::PausedRecoveryComponent,
) -> crate::PausedRecoveryComponent {
    let run = paused.claim().members[0].run_id.parse().unwrap();
    let authority = prepared_adoption::authority(f, run);
    let (proof, startup, root) = prepared_adoption::evidence(f, &paused.claim().claim_id);
    runtime
        .adopt_prepared_claim(proof, startup, &root, &authority)
        .unwrap()
}

/// `prepare_component` compares the whole component with the group's current
/// state, not only that its manifest is still a candidate.
#[tokio::test]
async fn activation_rechecks_the_whole_component_against_current_state() {
    for case in ["revision", "authority", "unchanged"] {
        let f = Fixture::new(0);
        let run = saved(&f).await;
        let runtime = new_process(&f);
        let manifest_id = runtime.recovery_plan().unwrap().components[0]
            .manifest_id
            .clone();
        let mut component = runtime
            .recovery_plan_component(&manifest_id)
            .unwrap()
            .unwrap();
        match case {
            "revision" => {
                let changed = rusqlite::Connection::open(&f.config.db_path)
                    .unwrap()
                    .execute(
                        "UPDATE resume_intents SET revision=revision+1 WHERE run_id=?1",
                        [run.to_string()],
                    )
                    .unwrap();
                assert_eq!(changed, 1);
            }
            // The stored candidate stays valid; only the caller's copy differs.
            "authority" => component.required_authority.clear(),
            _ => {}
        }
        let root = f._dir.path().join("ownership");
        let leases =
            storage::shared_with_wait(&f.config.db_path, &root, std::time::Duration::ZERO).unwrap();
        let startup = leases
            .recovery_startup_complete(&f.config.db_path, &root)
            .unwrap();
        let prepared = runtime.prepare_component(&component, startup, &root);
        let claims = storage::Database::open(&f.config)
            .unwrap()
            .recovery_claims()
            .unwrap();
        if case == "unchanged" {
            prepared.unwrap();
            assert_eq!(claims.len(), 1);
            assert_eq!(runtime.paused_recovery_run_ids(), [run]);
        } else {
            let error = prepared.err().unwrap().to_string();
            assert!(
                error.contains("no longer a recovery candidate"),
                "{case}: {error}"
            );
            assert!(claims.is_empty(), "{case}");
            assert!(runtime.paused_recovery_run_ids().is_empty(), "{case}");
        }
    }
}

#[test]
fn graph_reservations_are_exclusive_bounded_and_released_on_drop() {
    let f = Fixture::new(0);
    let runtime = &f.runtime;
    let first = runtime.reserve_automatic_activation("graph").unwrap();
    assert!(matches!(
        runtime.reserve_automatic_activation("graph"),
        Err(crate::RuntimeError::ActivationReservationUnavailable {
            reason: crate::ActivationReservationProblem::Contended
        })
    ));
    let mut held = (0..63)
        .map(|n| {
            runtime
                .reserve_automatic_activation(&format!("graph-{n}"))
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert!(matches!(
        runtime.reserve_automatic_activation("overflow"),
        Err(crate::RuntimeError::ActivationReservationUnavailable {
            reason: crate::ActivationReservationProblem::Capacity
        })
    ));
    drop(first);
    held.push(runtime.reserve_automatic_activation("graph").unwrap());
    runtime
        .check_automatic_activation(held.last().unwrap())
        .unwrap();
    drop(held);
    runtime.reserve_automatic_activation("overflow").unwrap();
}

#[tokio::test]
async fn activation_ack_keeps_manual_reservation_contended_until_binding_publication_finishes() {
    for explicit_release in [false, true] {
        let f = Fixture::new(0);
        let run = saved(&f).await;
        let runtime = new_process(&f);
        let prepared = prepare(&f, &runtime);
        let authority = prepared_adoption::authority(&f, run);
        let (proof, startup, root) = prepared_adoption::evidence(&f, &prepared.claim().claim_id);
        let mut paused = runtime
            .adopt_prepared_claim(proof, startup, &root, &authority)
            .unwrap();
        runtime
            .restore_relations_and_continuations(&mut paused)
            .unwrap();
        let manifest = paused.claim().manifest_id.clone();
        let reservation = runtime.reserve_automatic_activation(&manifest).unwrap();
        let (runs, published) = runtime
            .activate_component(paused, authority, reservation)
            .unwrap();
        assert_eq!(runs, vec![run]);
        let effect = storage::recovery::graph_control::GraphEffectKey {
            operation_id: "manual-after-ack".into(),
            attempt_nonce: "attempt".into(),
        };
        // The caller has the FULL ACK but deliberately has not yet called
        // complete_root_recovery. No timing or provider scheduling is involved.
        assert!(matches!(
            runtime.reserve_manual_activation(&manifest, effect.clone(), 0),
            Err(crate::RuntimeError::ActivationReservationUnavailable {
                reason: crate::ActivationReservationProblem::Contended
            })
        ));
        // Both normal publication completion and early-return/failure drop
        // return precisely this slot; the guard does not mint authority.
        if explicit_release {
            published.release();
        } else {
            drop(published);
        }
        drop(
            runtime
                .reserve_manual_activation(&manifest, effect, 0)
                .unwrap(),
        );
        runtime.cancel(run).unwrap();
        let _ = runtime.wait(run).await;
    }
}

#[tokio::test]
async fn known_activation_failure_retains_reservation_until_caller_cleanup_finishes() {
    let f = Fixture::new(0);
    let run = saved(&f).await;
    let runtime = new_process(&f);
    let paused = prepare(&f, &runtime);
    let authority = prepared_adoption::authority(&f, run);
    let manifest = paused.claim().manifest_id.clone();
    let reservation = runtime.reserve_automatic_activation(&manifest).unwrap();
    // Missing relations is a definite pre-writer failure, not an uncertain ACK.
    let mut failure = runtime
        .activate_component(paused, authority, reservation)
        .unwrap_err();
    assert!(
        failure
            .error
            .to_string()
            .contains("relations have not been prepared")
    );
    assert!(failure.reservation.is_some());
    let effect = storage::recovery::graph_control::GraphEffectKey {
        operation_id: "manual-after-failure".into(),
        attempt_nonce: "attempt".into(),
    };
    assert!(matches!(
        runtime.reserve_manual_activation(&manifest, effect.clone(), 0),
        Err(crate::RuntimeError::ActivationReservationUnavailable {
            reason: crate::ActivationReservationProblem::Contended
        })
    ));
    // The caller, not the error return boundary, chooses the end of cleanup.
    drop(failure.reservation.take());
    drop(
        runtime
            .reserve_manual_activation(&manifest, effect, 0)
            .unwrap(),
    );
}

#[tokio::test]
async fn automatic_ack_supervisor_reconciles_only_known_results_without_new_effects() {
    use storage::recovery::RecoveryActivationObservation as Observation;
    for (committed, corrupt_readback, expected) in [
        (true, false, Observation::Activated),
        (false, false, Observation::NotActivated),
        (false, true, Observation::Indeterminate),
    ] {
        let f = Fixture::new(0);
        let run = saved(&f).await;
        let runtime = new_process(&f);
        let paused = prepare(&f, &runtime);
        let authority = prepared_adoption::authority(&f, run);
        let (proof, startup, root) = prepared_adoption::evidence(&f, &paused.claim().claim_id);
        let mut paused = runtime
            .adopt_prepared_claim(proof, startup, &root, &authority)
            .unwrap();
        runtime
            .restore_relations_and_continuations(&mut paused)
            .unwrap();
        let claim = paused.claim().clone();
        let reservation = runtime
            .reserve_automatic_activation(&claim.manifest_id)
            .unwrap();
        f._storage
            .handle()
            .inject_restart_write_fault(committed)
            .unwrap();
        let failure = runtime
            .activate_component(paused, authority, reservation)
            .unwrap_err();
        assert!(
            failure.reservation.is_none(),
            "uncertain ACK is owned only by the supervisor"
        );
        if corrupt_readback {
            rusqlite::Connection::open(&f.config.db_path)
                .unwrap()
                .execute(
                    "UPDATE resume_intents SET revision=revision+7 WHERE run_id=?1",
                    [run.to_string()],
                )
                .unwrap();
        }
        let db = storage::Database::open(&f.config).unwrap();
        assert_eq!(db.observe_recovery_activation(&claim).unwrap(), expected);
        assert!(matches!(
            runtime.reserve_automatic_activation(&claim.manifest_id),
            Err(crate::RuntimeError::ActivationReservationUnavailable {
                reason: crate::ActivationReservationProblem::Contended
            })
        ));
        // An uncertain graph occupies ONE slot, not the entire retry service.
        let other_graphs = (0..63)
            .map(|n| {
                runtime
                    .reserve_automatic_activation(&format!("independent-{n}"))
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(matches!(
            runtime.reserve_automatic_activation("overflow"),
            Err(crate::RuntimeError::ActivationReservationUnavailable {
                reason: crate::ActivationReservationProblem::Capacity
            })
        ));
        let effects = runtime.graph_effect_counts();
        assert_eq!(effects, [1, 0, 0]);
        let claims_before = db.recovery_claims().unwrap();
        let intent_before = db.resume_intent(&run.to_string()).unwrap();
        let calls_before = f.model.calls.load(Ordering::SeqCst);
        assert_eq!(
            runtime
                .reconcile_automatic_activation_reservations()
                .unwrap(),
            usize::from(!corrupt_readback)
        );
        assert_eq!(
            runtime
                .reconcile_automatic_activation_reservations()
                .unwrap(),
            0
        );
        assert_eq!(
            runtime.graph_effect_counts(),
            effects,
            "readback must not call activation, release or cleanup"
        );
        assert_eq!(db.recovery_claims().unwrap(), claims_before);
        assert_eq!(db.resume_intent(&run.to_string()).unwrap(), intent_before);
        assert_eq!(f.model.calls.load(Ordering::SeqCst), calls_before);
        if corrupt_readback {
            assert!(matches!(
                runtime.reserve_automatic_activation(&claim.manifest_id),
                Err(crate::RuntimeError::ActivationReservationUnavailable {
                    reason: crate::ActivationReservationProblem::Contended
                })
            ));
            assert!(runtime.reserve_automatic_activation("overflow").is_err());
        } else {
            runtime
                .reserve_automatic_activation(&claim.manifest_id)
                .unwrap();
        }
        drop(other_graphs);
    }
}

#[tokio::test]
async fn recovery_rejects_store_attached_after_a_message_was_issued() {
    let f = Fixture::new(0);
    let run = saved(&f).await;
    let bus = Arc::new(EventBus::new(64));
    let late = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        f.model.clone(),
    );
    let root = late.delegate_background(Role::Worker, "fresh".into(), RunConfig::default());
    let child = late
        .delegate_background_as_child(root, Role::Worker, "child", RunConfig::default())
        .unwrap();
    late.send_agent_message(
        root,
        child,
        event_bus::AgentMessageKind::Send,
        "early",
        None,
    )
    .unwrap();
    let late = late.with_run_store(RunStore::open(&f.config, f._storage.handle()).unwrap());
    let ownership = f._dir.path().join("ownership");
    let leases =
        storage::shared_with_wait(&f.config.db_path, &ownership, std::time::Duration::ZERO)
            .unwrap();
    let startup = leases
        .recovery_startup_complete(&f.config.db_path, &ownership)
        .unwrap();
    let plan = late.recovery_plan().unwrap();
    assert_eq!(plan.components[0].runs, [run]);
    assert!(
        late.prepare_component(&plan.components[0], startup, &ownership)
            .is_err()
    );
    assert!(
        storage::Database::open(&f.config)
            .unwrap()
            .recovery_claims()
            .unwrap()
            .is_empty()
    );
    late.cancel(root).unwrap();
}

#[tokio::test]
async fn startup_fences_expired_message_ids_before_sends_and_delayed_components() {
    startup_message_ids(false).await;
}

#[tokio::test]
async fn startup_restores_consumed_message_correlation_without_reusing_ids() {
    startup_message_ids(true).await;
}

async fn startup_message_ids(retain_correlations: bool) {
    let f = Fixture::new(0);
    let root = f.start();
    let child = f
        .runtime
        .delegate_background_as_child(root, Role::Worker, "child", RunConfig::default())
        .unwrap();
    let other = f.start();
    let recipe = RecoveryRecipe {
        settings_reference: crate::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
        policy: ResumePolicy::CoreOwned,
        goal_id: None,
        lane: None,
        descriptor: None,
    };
    let mut issued = Vec::new();
    for _ in 0..2 {
        let id = f
            .runtime
            .send_agent_message(
                root,
                child,
                event_bus::AgentMessageKind::Send,
                "consumed request",
                None,
            )
            .unwrap();
        assert_eq!(f.runtime.take_inbox(child).unwrap().len(), 1);
        // Consumption does not retire correlation records; IDs still advance.
        assert_eq!(f.runtime.sent_message_recipient(root, &id).unwrap(), child);
        issued.push(id);
    }
    f.runtime.request_quiesce();
    f.runtime.wait_quiesced().await.unwrap();
    let fence = f.runtime.fence_dispatch_restart().await.unwrap();
    f.runtime.drain_dispatch_tails(&fence).await.unwrap();
    let mut records = f
        .runtime
        .capture_recovery_records(
            &f.runtime.fence_dispatch_restart().await.unwrap(),
            &BTreeMap::from([(root, recipe.clone()), (other, recipe)]),
        )
        .unwrap();
    let deliveries = records.iter().flat_map(|record| &record.deliveries);
    let mut retained = Vec::new();
    for delivery in deliveries {
        assert_eq!(delivery.sender, root);
        assert_eq!(delivery.recipient, child);
        assert_eq!(delivery.state, DurableDeliveryState::Consumed);
        assert_eq!(
            delivery.consumed_receipt.as_ref(),
            Some(&delivery.message_id)
        );
        assert!(delivery.message.is_none());
        retained.push(delivery.message_id.clone());
    }
    retained.sort();
    assert_eq!(retained, issued);
    assert!(records.iter().all(|r| r.next_message_id > 2));
    if !retain_correlations {
        // Exercise the high-watermark independently of delivery IDs, as in
        // snapshots where the old reply timeout had already retired receipts.
        // Format compatibility itself is covered by old-writer byte fixtures.
        for record in &mut records {
            record.deliveries.clear();
        }
    }
    f.runtime
        .save_recovery_graph("issued-ids", &records)
        .unwrap();

    let runtime = new_process(&f);
    // A new run can send before *any* recovery component is prepared.
    let fresh = runtime.delegate_background(Role::Worker, "fresh".into(), RunConfig::default());
    let fresh_child = runtime
        .delegate_background_as_child(fresh, Role::Worker, "fresh child", RunConfig::default())
        .unwrap();
    let first = runtime
        .send_agent_message(
            fresh,
            fresh_child,
            event_bus::AgentMessageKind::Send,
            "before activation",
            None,
        )
        .unwrap();
    assert!(!issued.contains(&first));
    let plan = runtime.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 2);
    let ownership = f._dir.path().join("ownership");
    let leases =
        storage::shared_with_wait(&f.config.db_path, &ownership, std::time::Duration::ZERO)
            .unwrap();
    for component in &plan.components {
        let startup = leases
            .recovery_startup_complete(&f.config.db_path, &ownership)
            .unwrap();
        let mut paused = runtime
            .prepare_component(component, startup, &ownership)
            .unwrap();
        runtime
            .restore_relations_and_continuations(&mut paused)
            .unwrap();
        ({
            let reservation = runtime
                .reserve_automatic_activation(&(paused).claim().manifest_id)
                .unwrap();
            runtime.activate_component(
                paused,
                crate::CurrentRecoveryAuthority {
                    members: component
                        .runs
                        .iter()
                        .map(|id| {
                            (
                                *id,
                                RunConfig {
                                    interactive: *id != child,
                                    keep_alive: *id != child,
                                    ..Default::default()
                                },
                            )
                        })
                        .collect(),
                },
                reservation,
            )
        })
        .unwrap()
        .1
        .release();
        let between = runtime
            .send_agent_message(
                fresh,
                fresh_child,
                event_bus::AgentMessageKind::Send,
                "between component activations",
                None,
            )
            .unwrap();
        assert!(!issued.contains(&between));
    }
    let current = runtime
        .send_agent_message(
            root,
            child,
            event_bus::AgentMessageKind::Send,
            "new request",
            None,
        )
        .unwrap();
    assert!(!issued.contains(&current));
    for body in ["late old reply", "second old reply"] {
        let reply = runtime.send_agent_message(
            child,
            root,
            event_bus::AgentMessageKind::Reply,
            body,
            Some(issued[1].clone()),
        );
        if retain_correlations {
            assert!(!issued.contains(&reply.unwrap()));
            assert_eq!(
                runtime.sent_message_recipient(root, &issued[1]).unwrap(),
                child
            );
        } else {
            assert!(reply.is_err());
        }
    }
    runtime.sent_message_recipient(root, &current).unwrap();
    for run in [root, other, fresh] {
        runtime.cancel(run).unwrap();
    }
    for run in [root, other, fresh] {
        runtime.wait(run).await.unwrap();
    }
}

#[tokio::test]
async fn prepare_and_drop_leave_exact_snapshot_and_pending_claim_without_execution() {
    let f = Fixture::new(0);
    let run = saved(&f).await;
    let runtime = new_process(&f);
    let db = storage::Database::open(&f.config).unwrap();
    let before = db.run_context(&run.to_string()).unwrap().unwrap();
    let revision = db
        .resume_intent_revision(&run.to_string())
        .unwrap()
        .unwrap();
    let paused = prepare(&f, &runtime);
    let paused = adopt_for_stop(&f, &runtime, paused);
    assert!(runtime.has_paused_recovery());
    assert!(runtime.list_agents().is_empty());
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
    let after = db.run_context(&run.to_string()).unwrap().unwrap();
    assert_eq!(after.config_json, before.config_json);
    assert_eq!(after.messages_json, before.messages_json);
    assert_eq!(after.updated_at_ns, before.updated_at_ns);
    assert_eq!(
        db.resume_intent_revision(&run.to_string()).unwrap(),
        Some(revision + 1)
    );
    drop(paused);
    assert!(runtime.has_paused_recovery());
    assert_eq!(
        db.run_context(&run.to_string())
            .unwrap()
            .unwrap()
            .config_json,
        before.config_json
    );
    let plan = new_process(&f).recovery_plan().unwrap();
    assert!(plan.components.is_empty());
    assert!(
        plan.report
            .blocked
            .iter()
            .any(|b| b.reason == RecoveryReason::PendingClaim)
    );
    let fence = runtime
        .fence_dispatch_shutdown(|| async { Ok::<(), String>(()) })
        .await
        .unwrap();
    runtime.drain_dispatch_tails(&fence).await.unwrap();
    assert!(!runtime.has_paused_recovery());
    assert_eq!(
        db.recovery_claims().unwrap()[0].state,
        RecoveryClaimState::Released {
            reason: "shutdown".into()
        }
    );
}

#[tokio::test]
async fn paused_stop_cancel_and_subtree_cancel_fence_the_old_incarnation() {
    let checkpoint = crate::CompactionCheckpoint {
        id: "compaction-before-prepared-claim".into(),
        summary: providers::Message {
            role: providers::Role::User,
            content: vec![providers::ContentBlock::Text {
                text: "Previously compacted history".into(),
            }],
        },
        range: (0, 1),
        protects_history: false,
        sdk_projection: None,
    };
    for mode in 0..3 {
        let f = Fixture::new(0);
        let run = saved_with_compactions(&f, vec![checkpoint.clone()]).await;
        let runtime = new_process(&f);
        let db = storage::Database::open(&f.config).unwrap();
        let paused = prepare(&f, &runtime);
        let paused = adopt_for_stop(&f, &runtime, paused);
        let old = paused.claim().members[0].old_incarnation.clone();
        let revision = paused.claim().members[0].reserved_revision;
        let reason = if mode == 0 {
            StopReason::OperatorStopped
        } else {
            StopReason::Cancelled
        };
        match mode {
            0 => runtime.stop(run, StopScope::SelfOnly).unwrap(),
            1 => runtime.cancel(run).unwrap(),
            _ => runtime.cancel_subtree(run).unwrap(),
        }
        let intent =
            ResumeIntent::decode(db.resume_intent(&run.to_string()).unwrap().unwrap()).unwrap();
        assert_eq!(intent.incarnation, old);
        assert_eq!(intent.stop_reason, Some(reason));
        assert!(!intent.active);
        assert_eq!(
            db.recovery_claims().unwrap()[0].state,
            RecoveryClaimState::Prepared
        );
        assert_eq!(
            intent.compactions.as_slice(),
            std::slice::from_ref(&checkpoint)
        );
        assert!(
            db.resume_intent_revision(&run.to_string())
                .unwrap()
                .unwrap()
                > revision
        );
        let expected = if mode == 0 {
            RecoveryReason::OperatorStopped
        } else {
            RecoveryReason::Cancelled
        };
        let plan = new_process(&f).recovery_plan().unwrap();
        assert!(plan.components.is_empty());
        assert!(
            plan.report.skipped.iter().any(|s| s.reason == expected),
            "{plan:?}"
        );
        assert!(
            !plan
                .report
                .blocked
                .iter()
                .any(|s| s.reason == RecoveryReason::IntentRevisionConflict)
        );
        runtime
            .release_prepared_component(&paused, "operator aborted recovery")
            .unwrap();
        assert!(!runtime.has_paused_recovery());
        assert!(!runtime.shared.quiesce.lock().intents.contains_key(&run));
        assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn released_claim_never_rolls_back_revision_or_blocks_manual_registration_in_memory() {
    let f = Fixture::new(0);
    let run = saved(&f).await;
    let runtime = new_process(&f);
    let paused = prepare(&f, &runtime);
    runtime
        .spawn_reserved(run, None, Role::Worker, "not allowed", RunConfig::default())
        .unwrap();
    assert!(runtime.list_agents().is_empty());
    let revision = paused.claim().members[0].reserved_revision;
    assert!(runtime.release_prepared_component(&paused, "").is_err());
    assert!(runtime.has_paused_recovery());
    assert_eq!(
        storage::Database::open(&f.config)
            .unwrap()
            .recovery_claims()
            .unwrap()[0]
            .state,
        RecoveryClaimState::Prepared
    );
    runtime
        .release_prepared_component(&paused, "retry manually")
        .unwrap();
    let db = storage::Database::open(&f.config).unwrap();
    assert_eq!(
        db.resume_intent_revision(&run.to_string()).unwrap(),
        Some(revision)
    );
    assert!(!runtime.has_paused_recovery());
    assert!(!runtime.shared.quiesce.lock().intents.contains_key(&run));
    let plan = runtime.recovery_plan().unwrap();
    assert!(plan.components.is_empty());
    assert!(
        plan.report
            .skipped
            .iter()
            .any(|s| s.reason == RecoveryReason::IntentRevisionConflict)
    );
    // Do not run the old task in the original process after its snapshot was
    // deliberately claimed by this simulated new process.
}

#[tokio::test]
async fn activation_history_is_skipped_and_adopt_does_not_write_the_new_intent_twice() {
    let f = Fixture::new(0);
    let run = saved(&f).await;
    let runtime = new_process(&f);
    let paused = prepare(&f, &runtime);
    let db = storage::Database::open(&f.config).unwrap();
    let claim = paused.claim().clone();
    let mut intent =
        ResumeIntent::decode(db.resume_intent(&run.to_string()).unwrap().unwrap()).unwrap();
    let manifest = db.recovery_manifests().unwrap().remove(0).record.unwrap();
    let record = db.run_context(&run.to_string()).unwrap().unwrap();
    intent.incarnation = claim.members[0].new_incarnation.clone();
    let before = claim.members[0].reserved_revision;
    f._storage
        .handle()
        .activate_recovery_claim(storage::recovery::RecoveryActivationRequest {
            reservation: storage::recovery::graph_control::ActivationControl::Automatic,
            claim_id: claim.claim_id.clone(),
            intents: vec![storage::resume_intent::ResumeIntentRecord {
                run_id: run.to_string(),
                incarnation: intent.incarnation.clone(),
                payload: serde_json::to_string(&intent).unwrap(),
            }],
            snapshots: vec![storage::recovery::RecoverySnapshotExpectation {
                run_id: run.to_string(),
                receipt: manifest.members[0].snapshot.clone().unwrap(),
                config_json: record.config_json.clone(),
            }],
        })
        .unwrap();
    assert_eq!(
        db.resume_intent_revision(&run.to_string()).unwrap(),
        Some(before + 1)
    );
    let plan = new_process(&f).recovery_plan().unwrap();
    assert!(plan.components.is_empty());
    assert!(plan.report.blocked.is_empty(), "{plan:?}");
    assert!(
        plan.report
            .skipped
            .iter()
            .any(|s| s.reason == RecoveryReason::SupersededManifest)
    );
    assert!(
        plan.report
            .skipped
            .iter()
            .any(|s| s.reason == RecoveryReason::NoCommittedManifest)
    );
    assert!(
        runtime
            .release_prepared_component(&paused, "not permitted after activation")
            .is_err()
    );
    assert!(runtime.has_paused_recovery());
    let coordinator = Coordinator::default();
    coordinator.adopt([intent.clone()], true);
    assert_eq!(
        db.resume_intent_revision(&run.to_string()).unwrap(),
        Some(before + 1)
    );
    coordinator
        .update(
            run,
            &intent.incarnation,
            runtime.shared.run_store.get(),
            |next| {
                next.boundary_pending = !next.boundary_pending;
            },
        )
        .unwrap();
    assert_eq!(
        db.resume_intent_revision(&run.to_string()).unwrap(),
        Some(before + 2)
    );
    assert_eq!(
        db.run_context(&run.to_string())
            .unwrap()
            .unwrap()
            .config_json,
        record.config_json
    );
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn planned_restart_does_not_release_or_publish_a_paused_component() {
    let f = Fixture::new(0);
    let run = saved(&f).await;
    let runtime = new_process(&f);
    let paused = prepare(&f, &runtime);
    let before = runtime.resume_intents().unwrap();
    let attempt = runtime.begin_restart_quiesce().unwrap();
    let fence = runtime.fence_dispatch_restart().await.unwrap();
    runtime.drain_dispatch_tails(&fence).await.unwrap();
    let db = storage::Database::open(&f.config).unwrap();
    assert_eq!(
        db.recovery_claims().unwrap()[0].state,
        RecoveryClaimState::Prepared
    );
    assert!(runtime.has_paused_recovery());
    assert!(runtime.list_agents().is_empty());
    assert_eq!(
        db.resume_intent_revision(&run.to_string()).unwrap(),
        Some(paused.claim().members[0].reserved_revision)
    );
    runtime.cancel_restart_quiesce(&attempt).unwrap();
    assert_eq!(runtime.resume_intents().unwrap(), before);
    assert!(runtime.has_paused_recovery());
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn activation_commits_once_and_publishes_the_whole_family_before_starting() {
    let f = Fixture::new(0);
    let root = f.runtime.delegate_background(
        Role::Orchestrator,
        "work".into(),
        RunConfig {
            interactive: true,
            keep_alive: true,
            spawn_credits: serde_json::from_value(serde_json::json!({
                "spawned":["old-child"],"observed":[],"unobserved":3
            }))
            .unwrap(),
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
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    let old_messages: Vec<_> = (0..8)
        .map(|_| {
            f.runtime
                .send_agent_message(
                    root,
                    child,
                    event_bus::AgentMessageKind::Send,
                    "request",
                    None,
                )
                .unwrap()
        })
        .collect();
    let original_message = old_messages.last().unwrap().clone();
    let question = f
        .runtime
        .request_user_question(child, "blocking recovery question".into(), vec![], true)
        .unwrap();
    f.runtime.request_quiesce();
    f.runtime.wait_quiesced().await.unwrap();
    let fence = f.runtime.fence_dispatch_restart().await.unwrap();
    f.runtime.drain_dispatch_tails(&fence).await.unwrap();
    let records = f
        .runtime
        .capture_recovery_records(
            &f.runtime.fence_dispatch_restart().await.unwrap(),
            &BTreeMap::from([(
                root,
                RecoveryRecipe {
                    settings_reference: crate::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                    policy: ResumePolicy::CoreOwned,
                    goal_id: None,
                    lane: None,
                    descriptor: None,
                },
            )]),
        )
        .unwrap();
    let question_delivery = records
        .iter()
        .find(|r| r.run_id == root)
        .unwrap()
        .deliveries
        .iter()
        .find(|d| matches!(d.notice, DurableNotice::Question { .. }))
        .unwrap();
    assert_eq!(question_delivery.sender, child);
    assert_eq!(
        question_delivery.message.as_ref().unwrap().sender_run_id,
        "runtime"
    );
    let saved_credits = records
        .iter()
        .find(|r| r.run_id == root)
        .unwrap()
        .recipe
        .descriptor
        .as_ref()
        .unwrap()
        .spawn_credits
        .clone();
    f.runtime
        .save_recovery_graph("activate-family", &records)
        .unwrap();
    let runtime = new_process(&f);
    let mut paused = prepare(&f, &runtime);
    let claim = paused.claim().clone();
    runtime
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let authority = crate::CurrentRecoveryAuthority {
        members: [root, child]
            .into_iter()
            .map(|id| {
                (
                    id,
                    RunConfig {
                        interactive: true,
                        keep_alive: true,
                        ..Default::default()
                    },
                )
            })
            .collect(),
    };
    let execution = runtime.execution_snapshot(root).unwrap();
    let observed = runtime.clone();
    let model = f.model.clone();
    runtime.on_execution(
        crate::runtime::HookPoint::RecoveryActivated,
        &execution,
        move || {
            assert!(observed.list_agents().is_empty());
            assert_eq!(model.calls.load(Ordering::SeqCst), 0);
        },
    );
    let observed = runtime.clone();
    let model = f.model.clone();
    runtime.on_execution(
        crate::runtime::HookPoint::RecoveryPublished,
        &execution,
        move || {
            assert_eq!(observed.list_agents().len(), 2);
            assert_eq!(model.calls.load(Ordering::SeqCst), 0);
        },
    );
    assert_eq!(
        ({
            let reservation = runtime
                .reserve_automatic_activation(&(paused).claim().manifest_id)
                .unwrap();
            runtime.activate_component(paused, authority, reservation)
        })
        .unwrap()
        .0
        .len(),
        2
    );
    assert!(!runtime.has_paused_recovery());
    assert_eq!(
        serde_json::to_value(
            runtime
                .shared
                .runs
                .lock()
                .unwrap()
                .get(&root)
                .unwrap()
                .config
                .spawn_credits
                .clone()
        )
        .unwrap(),
        serde_json::to_value(saved_credits).unwrap()
    );
    let new_message = runtime
        .send_agent_message(
            root,
            child,
            event_bus::AgentMessageKind::Send,
            "after recovery",
            None,
        )
        .unwrap();
    assert!(
        !old_messages.contains(&new_message),
        "recovery must reserve all delivery IDs"
    );
    assert_eq!(
        runtime
            .sent_message_recipient(root, &original_message)
            .unwrap(),
        child
    );
    assert_eq!(
        runtime.sent_message_recipient(root, &new_message).unwrap(),
        child
    );
    assert!(
        runtime
            .sent_message_recipient(child, &question_delivery.message_id)
            .is_err()
    );
    runtime
        .answer_user_question(&question.id, "continue")
        .unwrap();
    let db = storage::Database::open(&f.config).unwrap();
    for member in &claim.members {
        assert_eq!(
            db.resume_intent(&member.run_id)
                .unwrap()
                .unwrap()
                .incarnation,
            member.new_incarnation
        );
        assert_eq!(
            db.resume_intent_revision(&member.run_id).unwrap(),
            Some(member.reserved_revision + 1)
        );
    }
    assert_eq!(
        db.recovery_claims().unwrap()[0].state,
        RecoveryClaimState::Activated
    );
    while f.model.calls.load(Ordering::SeqCst) < 2 {
        f.model.entered.notified().await;
    }
    runtime.cancel_subtree(root).unwrap();
    runtime.wait(root).await.unwrap();
    runtime.wait(child).await.unwrap();
}

#[tokio::test]
async fn activation_failure_after_ack_never_releases_or_replays_the_component() {
    post_activation_fault(crate::runtime::HookPoint::RecoveryActivated, false).await;
}

#[tokio::test]
async fn activation_crash_after_publication_keeps_gate_closed_and_forbids_reactivation() {
    post_activation_fault(crate::runtime::HookPoint::RecoveryPublished, true).await;
}

#[tokio::test]
async fn activation_crash_after_gate_open_never_turns_into_a_prepared_retry() {
    post_activation_fault(crate::runtime::HookPoint::RecoveryGateOpened, true).await;
}

async fn post_activation_fault(point: crate::runtime::HookPoint, published: bool) {
    let f = Fixture::new(0);
    let run = saved(&f).await;
    let runtime = new_process(&f);
    let mut paused = prepare(&f, &runtime);
    runtime
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let authority = crate::CurrentRecoveryAuthority {
        members: BTreeMap::from([(
            run,
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )]),
    };
    let execution = runtime.execution_snapshot(run).unwrap();
    runtime.on_execution(point, &execution, || {
        panic!("fault at the selected post-ACK checkpoint");
    });
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let reservation = runtime
                .reserve_automatic_activation(&(paused).claim().manifest_id)
                .unwrap();
            runtime.activate_component(paused, authority, reservation)
        }))
        .is_err()
    );
    assert_eq!(runtime.list_agents().len(), usize::from(published));
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
    let reopened = new_process(&f);
    let plan = reopened.recovery_plan().unwrap();
    assert!(plan.components.is_empty());
    assert!(
        plan.report
            .skipped
            .iter()
            .any(|s| s.reason == RecoveryReason::SupersededManifest)
    );
    let db = storage::Database::open(&f.config).unwrap();
    let claim = &db.recovery_claims().unwrap()[0];
    assert_eq!(claim.state, RecoveryClaimState::Activated);
    assert!(
        f._storage
            .handle()
            .release_recovery_claim(claim.claim_id.clone(), "retry".into())
            .is_err()
    );
}

#[tokio::test]
async fn released_same_process_continue_commits_input_snapshot_and_new_intent_once() {
    let f = Fixture::new(0);
    let run = saved(&f).await;
    let runtime = new_process(&f);
    let paused = prepare(&f, &runtime);
    let old = paused.claim().members[0].old_incarnation.clone();
    let revision = paused.claim().members[0].reserved_revision;
    runtime
        .release_prepared_component(&paused, "manual Continue")
        .unwrap();
    let db = storage::Database::open(&f.config).unwrap();
    assert_eq!(
        db.resume_intent_revision(&run.to_string()).unwrap(),
        Some(revision)
    );
    let result = runtime.continue_goal(
        run,
        "human input after release".into(),
        RunConfig::default(),
    );
    assert_eq!(result.unwrap(), run);
    let intent =
        ResumeIntent::decode(db.resume_intent(&run.to_string()).unwrap().unwrap()).unwrap();
    assert_ne!(intent.incarnation, old);
    assert!(intent.active);
    assert_eq!(
        db.resume_intent_revision(&run.to_string()).unwrap(),
        Some(revision + 1)
    );
    let record = db.run_context(&run.to_string()).unwrap().unwrap();
    assert!(record.messages_json.contains("human input after release"));
    assert!(!runtime.has_paused_recovery());
    runtime.cancel(run).unwrap();
    runtime.wait(run).await.unwrap();
}

#[tokio::test]
async fn recovery_provider_admission_is_also_behind_the_component_gate() {
    let f = Fixture::with_admission(0, true);
    let run = f.start();
    f.model.admission_entered.notified().await;
    f.runtime.request_quiesce();
    // Let the old admission acknowledge AdmissionQueued under quiesce.
    f.model.admission_release.add_permits(1);
    f.runtime.wait_quiesced().await.unwrap();
    let fence = f.runtime.fence_dispatch_restart().await.unwrap();
    f.runtime.drain_dispatch_tails(&fence).await.unwrap();
    let records = f
        .runtime
        .capture_recovery_records(
            &f.runtime.fence_dispatch_restart().await.unwrap(),
            &BTreeMap::from([(
                run,
                RecoveryRecipe {
                    settings_reference: crate::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                    policy: ResumePolicy::CoreOwned,
                    goal_id: None,
                    lane: None,
                    descriptor: None,
                },
            )]),
        )
        .unwrap();
    f.runtime
        .save_recovery_graph("admission-gate", &records)
        .unwrap();
    let calls_before = f.model.admission_calls.load(Ordering::SeqCst);
    let runtime = new_process(&f);
    let mut paused = prepare(&f, &runtime);
    runtime
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let execution = runtime.execution_snapshot(run).unwrap();
    let model = f.model.clone();
    runtime.on_execution(
        crate::runtime::HookPoint::RecoveryPublished,
        &execution,
        move || {
            assert_eq!(model.admission_calls.load(Ordering::SeqCst), calls_before);
            assert_eq!(model.calls.load(Ordering::SeqCst), 0);
        },
    );
    ({
        let reservation = runtime
            .reserve_automatic_activation(&(paused).claim().manifest_id)
            .unwrap();
        runtime.activate_component(
            paused,
            crate::CurrentRecoveryAuthority {
                members: BTreeMap::from([(
                    run,
                    RunConfig {
                        interactive: true,
                        keep_alive: true,
                        ..Default::default()
                    },
                )]),
            },
            reservation,
        )
    })
    .unwrap()
    .1
    .release();
    while f.model.admission_calls.load(Ordering::SeqCst) == calls_before {
        f.model.admission_entered.notified().await;
    }
    assert_eq!(f.model.calls.load(Ordering::SeqCst), 0);
    runtime.cancel(run).unwrap();
    runtime.wait(run).await.unwrap();
}

#[tokio::test]
async fn prepared_publication_invalidates_unused_scratch_observation() {
    for configured in [true, false] {
        let f = Fixture::new(0);
        let run = saved(&f).await;
        let runtime = new_process(&f);
        let thread = run.to_string();
        runtime.bind_thread_root(&thread, run).unwrap();
        let observation = configured
            .then(|| crate::scratch::publication_tests::Observation::new(&runtime, &thread));
        let _paused = prepare(&f, &runtime);
        if let Some(observation) = observation {
            observation.assert_preserved();
        } else {
            assert!(runtime.shared.thread_scratch.lock().unwrap().is_none());
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_recovery_continue_saves_the_cloud_notice_with_its_receipt() {
    use crate::cloud_exec::CloudInterruptionLedger;
    use crate::cloud_exec::testing::{self, FixedResolver, ScriptedDispatch};

    let f = Fixture::new(0);
    let run = saved(&f).await;
    let runtime = new_process(&f);
    assert!(testing::install(
        &runtime,
        FixedResolver::Cloud,
        ScriptedDispatch::new(|_| ScriptedDispatch::completed("unused")),
    ));
    let paused = prepare(&f, &runtime);
    runtime
        .release_prepared_component(&paused, "manual Continue")
        .unwrap();
    // Written after the claim is released: a saved wait does not plan with an interrupted call.
    let db = storage::Database::open(&f.config).unwrap();
    let mut record = db.run_context(&run.to_string()).unwrap().unwrap();
    let mut descriptor: crate::restore::RunRestoreDescriptor =
        serde_json::from_str(&record.config_json).unwrap();
    descriptor.cloud_interruptions = Some(CloudInterruptionLedger {
        run_id: run.to_string(),
        calls: [("A".to_owned(), "interruption-a".to_owned())].into(),
    });
    descriptor.interrupted_tool_calls = vec![crate::restore::InterruptedToolCall {
        call_id: "A".into(),
        tool_name: "shell".into(),
        result_observed: true,
        may_have_side_effects: true,
    }];
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    f._storage.handle().upsert_run_context(&record).unwrap();

    runtime
        .continue_goal(run, "continue".into(), RunConfig::default())
        .unwrap();

    let record = db.run_context(&run.to_string()).unwrap().unwrap();
    let saved = &record.messages_json;
    assert_eq!(
        saved.matches("[Runtime notice: CloudToolRecovery]").count(),
        1,
        "{saved}"
    );
    let receipts: u64 = rusqlite::Connection::open(&f.config.db_path)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM host_input_receipts WHERE status = 'delivered' \
             AND json_extract(provenance_json, '$.kind') = 'cloud_recovery_notice'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(receipts, 1);
    runtime.cancel(run).unwrap();
    runtime.wait(run).await.unwrap();
}
