#[path = "approvals.rs"]
mod approvals;
#[path = "cancel_window.rs"]
mod cancel_window;
#[path = "fixture.rs"]
mod fixture;
#[path = "invocation.rs"]
mod invocation;
#[path = "mcp.rs"]
mod mcp;
#[path = "resolver.rs"]
mod resolver;
#[path = "shell.rs"]
mod shell;
use fixture::*;
use std::sync::atomic::Ordering;
use workbench_host::admin::*;
use workbench_protocol::{
    errors::{ErrorCode, ErrorDetails, RetryAdvice},
    namespaces::lifecycle::{restart::*, *},
    wire::Revision,
};

async fn result(f: &Fixture, request: RequestRestart) -> Result<AdminAccepted, AdminFailure> {
    f.submit(command(request))?.await.unwrap()
}

#[tokio::test]
async fn refusals_leave_gate_and_transaction_unchanged() {
    let f = Fixture::new().await;
    let base = f.request("base").await;
    let mut unconfirmed = base.clone();
    unconfirmed.confirmed = false;
    assert!(f.submit(command(unconfirmed)).is_err());
    let mut unknown = base.clone();
    unknown.binding.target_id = id("not-allowlisted");
    unknown.binding.operation_id = id("unknown");
    assert!(
        result(&f, unknown)
            .await
            .unwrap_err()
            .message
            .contains("target")
    );
    let mut epoch = base.clone();
    epoch.binding.expected_core_epoch = workbench_protocol::wire::InstanceEpoch(EPOCH.0 + 1);
    epoch.binding.operation_id = id("old-epoch");
    assert!(
        result(&f, epoch)
            .await
            .unwrap_err()
            .message
            .contains("core epoch changed")
    );
    let mut stale = base.clone();
    stale.binding.target_revision = Revision(999);
    stale.binding.operation_id = id("stale");
    assert!(
        result(&f, stale)
            .await
            .unwrap_err()
            .message
            .contains("target")
    );
    f.graphs.state.lock().unwrap().1 = 1;
    assert!(result(&f, base).await.is_err());
    f.assert_running_untouched();
    f.shutdown().await;
}

#[tokio::test]
async fn graph_change_between_inspection_and_commit_is_rejected_before_gate() {
    let mut f = Fixture::new().await;
    let request = f.request("graph-race").await;
    f.port.hold.store(2, Ordering::SeqCst);
    let response = f.submit(command(request)).unwrap();
    f.event(2, "graph-race").await;
    *f.graphs.state.lock().unwrap() = (Revision(2), 1);
    f.port.release();
    assert!(response.await.unwrap().is_err());
    f.assert_running_untouched();
    f.shutdown().await;
}

#[tokio::test]
async fn public_commit_reports_archived_child_when_a_saved_archive_has_not_projected() {
    assert_saved_archive_refuses_with_child(ArchiveRace::FinalCommit).await;
}

#[tokio::test]
async fn public_commit_reports_archived_child_even_with_an_unsettled_snapshot() {
    assert_saved_archive_refuses_with_child(ArchiveRace::AfterAudit).await;
}

#[tokio::test]
async fn public_inspect_reports_archived_child_without_a_prior_proof_during_snapshot_commit() {
    assert_saved_archive_refuses_with_child(ArchiveRace::FirstInspection).await;
}

#[tokio::test]
async fn public_commit_exhaustion_checks_the_ledger_without_a_sixth_commit() {
    assert_saved_archive_refuses_with_child(ArchiveRace::FinalCommitBudget).await;
}

#[derive(Clone, Copy)]
enum ArchiveRace {
    FirstInspection,
    AfterAudit,
    FinalCommit,
    FinalCommitBudget,
}

async fn assert_saved_archive_refuses_with_child(race: ArchiveRace) {
    use workbench_host::areas::workspace::WorkspaceArea;
    use workbench_protocol::{
        commands::CommandResult,
        ids::ThreadId as WireThread,
        namespaces::workspace::{
            FamilyIdentity, SetFamilyArchived, WorkspaceCommand, WorkspaceResult,
        },
    };
    use workspace_state::{ProjectId, SidebarStore, ThreadId, ThreadRecord};
    let mut f = Fixture::new().await;
    let runtime = f.host.runtime.clone();
    let mut events = runtime.event_bus().subscribe();
    let config = runtime::RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let root = runtime
        .delegate_chat(
            "archive-race",
            runtime::Role::Orchestrator,
            "parent".into(),
            config.clone(),
        )
        .unwrap();
    let child = runtime
        .delegate_background_as_child(root, runtime::Role::Worker, "unfinished child", config)
        .unwrap();
    let mut waiting = std::collections::BTreeSet::from([root.to_string(), child.to_string()]);
    while !waiting.is_empty() {
        if let event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to: event_bus::AgentRunPhase::Waiting,
            ..
        }) = events.recv().await.unwrap().kind
        {
            waiting.remove(&run_id);
        }
    }
    for run in [root, child] {
        f.recipes.0.lock().unwrap().insert(
            run,
            runtime::quiesce::RecoveryRecipe {
                settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                policy: runtime::quiesce::ResumePolicy::CoreOwned,
                goal_id: None,
                lane: None,
                descriptor: None,
            },
        );
    }
    let writer = f.host.storage_writer().clone();
    let config = f.host.storage_config().clone();
    let sidebar_path = f.root().join("archive-fixture-sidebar.json");
    let store = SidebarStore::new(sidebar_path.clone());
    let mut document = workspace_state::SidebarDocument::default();
    let project = ProjectId::new("p");
    let thread = ThreadId::new("archive-race");
    document
        .sidebar
        .add_project(project.clone(), "p", f.root())
        .unwrap();
    document
        .sidebar
        .threads
        .push(ThreadRecord::new(thread.clone(), project, "thread"));
    document.sidebar.refresh_derived();
    let family = document.sidebar.lane_family_revision(&thread).unwrap();
    store.write(&store.lock().unwrap(), &document).unwrap();
    let area =
        WorkspaceArea::with_store(store, None, vec![], None, |_| false).with_mirror(writer.clone());
    area.declare_saved().unwrap();
    let unsettled_collections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let verifications = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    *f.recipes.3.lock().unwrap() = Some(ArchiveLedgerSource {
        thread: "archive-race".into(),
        reader: area.archive_reader().unwrap(),
        storage: config.clone(),
        writer: writer.clone(),
        runtime: runtime.clone(),
        unsettled_collections: unsettled_collections.clone(),
        verifications: verifications.clone(),
    });

    let db = rusqlite::Connection::open(&config.db_path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER deny_archive BEFORE UPDATE ON threads \
        WHEN NEW.archived = 1 BEGIN SELECT RAISE(ABORT, 'projection fault'); END;",
    )
    .unwrap();
    let operation = "pending-projection";
    let request = f.request(operation).await;
    let command_context = workbench_host::provenance::local_desktop();
    let commit_writer = writer.clone();
    let archive = move || {
        let stamp = commit_writer.observe_thread_ledger().unwrap();
        let reply = area
            .command(
                WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
                    thread: WireThread::new("archive-race").unwrap(),
                    archived: true,
                    expected_family: FamilyIdentity {
                        key: WireThread::new(family.key.to_string()).unwrap(),
                        membership_epoch: family.membership_epoch,
                    },
                    expected_revision: Revision(family.archive_revision),
                }),
                &command_context,
            )
            .unwrap();
        assert!(matches!(
            *reply.result.unwrap(),
            CommandResult::Workspace(WorkspaceResult::Applied(_))
        ));
        let store = SidebarStore::new(sidebar_path);
        let saved = store.read(&store.lock().unwrap()).unwrap();
        assert!(saved.sidebar.resolve_states()[&thread].archived);
        assert!(
            !stamp.is_current() && commit_writer.observe_thread_ledger().is_some(),
            "the failed projection may invalidate a stamp, but cannot poison later reads"
        );
    };
    let error = match race {
        ArchiveRace::FirstInspection => {
            let _pending = runtime.hold_snapshot_commit_for_test();
            archive();
            let error = result(&f, request).await.unwrap_err();
            assert!(f.core.operation_diagnostic(&id(operation)).is_none());
            error
        }
        ArchiveRace::AfterAudit => {
            f.port.hold.store(2, Ordering::SeqCst);
            let reply = f.submit(command(request)).unwrap();
            f.event(2, operation).await;
            let _pending = runtime.hold_snapshot_commit_for_test();
            archive();
            assert!(matches!(
                runtime.restart_recipe_inventory(),
                Err(runtime::RuntimeError::RestartObservationChanged)
            ));
            f.port.release();
            reply.await.unwrap().unwrap_err()
        }
        ArchiveRace::FinalCommit | ArchiveRace::FinalCommitBudget => {
            if matches!(race, ArchiveRace::FinalCommitBudget) {
                let fence = writer
                    .sidebar_projection_snapshot(vec!["archive-race".to_owned()])
                    .unwrap()
                    .fence;
                // The fifth commit is the last allowed. The first four lose
                // only the writer stamp, without changing any observed value.
                for _ in 0..4 {
                    let writer = writer.clone();
                    let fence = fence.clone();
                    f.graphs.before_commit(move || {
                        writer
                            .project_sidebar_threads(Vec::new(), fence, false)
                            .unwrap();
                    });
                }
            }
            f.graphs.before_commit(archive);
            result(&f, request).await.unwrap_err()
        }
    };
    assert_eq!(error.code, ErrorCode::Conflict);
    assert_eq!(error.retry, RetryAdvice::Never);
    for expected in [
        &format!("unfinished child {child}"),
        "archived thread archive-race",
        "has no current execution authority",
        "unarchive the thread or wait for the child to finish",
    ] {
        assert!(error.message.contains(expected), "{error:?}");
    }
    assert_eq!(
        unsettled_collections.load(Ordering::SeqCst),
        usize::from(matches!(race, ArchiveRace::FirstInspection)),
        "diagnose on the first stale observation, without retrying stale recipes"
    );
    if matches!(race, ArchiveRace::FinalCommitBudget) {
        assert_eq!(
            verifications.load(Ordering::SeqCst),
            5,
            "the final diagnostic does not refresh the admission proof a sixth time"
        );
    }
    let mirrored: bool = db
        .query_row(
            "SELECT archived FROM threads WHERE thread_id='archive-race'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!mirrored);
    f.assert_running_untouched();
    db.execute_batch("DROP TRIGGER deny_archive").unwrap();
    f.shutdown().await;
}

#[tokio::test]
async fn graph_revision_lock_covers_gate_transition_against_a_competing_collector() {
    let f = Fixture::new().await;
    let graphs = f.graphs.clone();
    let (enter, entered) = std::sync::mpsc::channel();
    let (checked, check) = std::sync::mpsc::channel();
    let competitor = std::thread::spawn(move || {
        entered.recv().unwrap();
        assert!(
            graphs.state.try_lock().is_err(),
            "live collector lock must span the gate transition"
        );
        checked.send(()).unwrap();
    });
    f.graphs.before_commit(move || {
        enter.send(()).unwrap();
        check.recv().unwrap();
    });
    let request = f.request("atomic").await;
    result(&f, request).await.unwrap();
    competitor.join().unwrap();
    assert!(f.core.snapshot().id.is_some());
    f.shutdown().await;
}

#[tokio::test]
async fn audit_admission_failures_have_no_restart_effects() {
    for stage in [1, 2] {
        let f = Fixture::new().await;
        let request = f.request(&format!("audit-{stage}")).await;
        f.port.fail.store(stage, Ordering::SeqCst);
        assert!(result(&f, request).await.is_err());
        f.assert_running_untouched();
        f.shutdown().await;
    }
}

#[tokio::test]
async fn held_restart_mapping_ack_blocks_sealing_but_not_cancellation() {
    let mut f = Fixture::new().await;
    f.port.hold.store(3, Ordering::SeqCst);
    let request = f.request("mapping-held").await;
    let response = f.submit(command(request)).unwrap();
    f.event(3, "mapping-held").await;
    let mut changes = f.core.subscribe();
    loop {
        if f.core.snapshot().phase == evorch_core::restart::RestartPhase::Sealing {
            break;
        }
        changes.changed().await.unwrap();
    }
    assert_eq!(f.finalizer.calls.load(Ordering::SeqCst), 0);
    let cancel = f.cancel("cancel-mapping-held");
    f.submit(cancel).unwrap().await.unwrap().unwrap();
    f.port.release();
    response.await.unwrap().unwrap();
    f.event(4, "mapping-held").await;
    assert_eq!(f.finalizer.calls.load(Ordering::SeqCst), 0);
    f.shutdown().await;
}

#[tokio::test]
async fn diagnostic_join_cap_refuses_extra_operations_without_evicting_accepted_ones() {
    let f = Fixture::new().await;
    let hold = f.host.restart_producers()[1].try_enter().unwrap();
    let mut request = f.request("owner").await;
    result(&f, request.clone()).await.unwrap();

    for n in 0..32 {
        let operation = format!("join-{n}");
        request.binding.operation_id = id(&operation);
        result(&f, request.clone()).await.unwrap();
        f.service.wait_operation_inactive(&operation).await;
    }
    request.binding.operation_id = id("over-cap");
    assert_eq!(
        result(&f, request).await.unwrap_err().details,
        Some(ErrorDetails::RestartRefusal {
            reason: RestartRefusalReason::AdmissionClosed,
        })
    );
    f.submit(f.cancel("cancel-joins"))
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    drop(hold);

    let owner = f.status_for("owner").await.diagnostic.unwrap();
    assert_eq!(owner.reason, Some(RestartFailureReason::Cancelled));
    for operation in ["join-0", "join-31"] {
        let joined = f.status_for(operation).await.diagnostic.unwrap();
        assert_eq!(joined.operation_id, Some(id(operation)));
        assert_eq!(joined.restart_id, owner.restart_id);
        assert_eq!(joined.reason, owner.reason);
    }
    assert!(f.status_for("over-cap").await.diagnostic.is_none());
    f.shutdown().await;
}

#[tokio::test]
async fn canonical_requests_reuse_one_attempt_and_finalization() {
    let f = Fixture::new().await;
    let hold = f.host.restart_producers()[1].try_enter().unwrap();
    let mut request = f.request("leader").await;
    request.binding.interrupt_on_timeout = true;
    result(&f, request.clone()).await.unwrap();
    let before = f.core.snapshot();
    let mut duplicate = request.clone();
    duplicate.binding.operation_id = id("duplicate");
    result(&f, duplicate).await.unwrap();
    let after = f.core.snapshot();
    assert_eq!(before.id, after.id);
    assert_eq!(before.revision, after.revision);
    let mut different_policy = request.clone();
    different_policy.binding.interrupt_on_timeout = false;
    assert_eq!(
        result(&f, different_policy.clone()).await.unwrap_err().code,
        ErrorCode::Conflict
    );
    different_policy.binding.operation_id = id("different-policy");
    let conflict = result(&f, different_policy).await.unwrap_err();
    assert_eq!(
        conflict.details,
        Some(workbench_protocol::errors::ErrorDetails::RestartRefusal {
            reason: RestartRefusalReason::ConditionsConflict
        })
    );
    let mut other = request;
    other.binding.target_id = id("other");
    other.binding.operation_id = id("different-target");
    assert!(result(&f, other).await.is_err());
    drop(hold);
    f.finalizer.reached.notified().await;
    assert_eq!(f.finalizer.calls.load(Ordering::SeqCst), 1);
    // Cancel is the sole management effect which survives unavailable audit.
    f.port.fail.store(1, Ordering::SeqCst);
    let cancel = f.cancel("cancel");
    let receipt = f
        .submit(cancel.clone())
        .unwrap()
        .await
        .unwrap()
        .unwrap()
        .into_receipt();
    assert_eq!(receipt.outcome, AdminOutcome::Cancelled);
    assert!(receipt.audit_warning);
    assert_eq!(
        f.core.snapshot().phase,
        evorch_core::restart::RestartPhase::Running
    );
    let duplicate = f
        .submit(cancel)
        .unwrap()
        .await
        .unwrap()
        .unwrap()
        .into_receipt();
    assert_eq!(duplicate.outcome, AdminOutcome::Cancelled);
    f.shutdown().await;
}

#[tokio::test]
async fn failed_restart_audit_binding_cancels_before_finalization() {
    let mut f = Fixture::new().await;
    let request = f.request("bind-failure").await;
    f.port.fail.store(3, Ordering::SeqCst);
    result(&f, request).await.unwrap();
    f.event(4, "bind-failure").await;
    assert_eq!(
        f.core.snapshot().phase,
        evorch_core::restart::RestartPhase::Running
    );
    assert_eq!(f.finalizer.calls.load(Ordering::SeqCst), 0);
    assert!(
        storage::Database::open(&f.host.composition.storage)
            .unwrap()
            .restart_transactions()
            .unwrap()
            .is_empty()
    );
    f.shutdown().await;
}

#[tokio::test]
async fn listing_neither_probes_targets_nor_exposes_local_paths() {
    let f = Fixture::new().await;
    std::fs::remove_file(f.root().join("target.sh")).unwrap();
    let reply = f
        .leaf
        .query(
            &LifecycleQuery::Restart(RestartQuery::Targets),
            &f.connection.verified,
        )
        .await
        .unwrap();
    let text = serde_json::to_string(&reply).unwrap();
    assert!(!text.contains(f.root().to_str().unwrap()));
    assert!(!text.contains("target.sh"));
    let LifecycleReply::Restart(RestartReply::Targets(targets)) = reply else {
        panic!()
    };
    assert_eq!(targets.targets.len(), 3);
    let request = f.request("missing-binary").await;
    assert!(result(&f, request).await.is_err());
    f.assert_running_untouched();
    f.shutdown().await;
}

#[tokio::test]
async fn fixed_target_with_another_protocol_is_refused_naming_both_versions() {
    use workbench_protocol::namespaces::lifecycle::restart::PROTOCOL_MISMATCH_PREFIX;
    // Only a real protocol difference is a confirmed mismatch. protocol 0 is a
    // broken description and another snapshot format is a format difference
    // that is not told apart here: both keep the generic reason.
    for case in ["protocol 16", "protocol 0", "snapshot format"] {
        let f = Fixture::new().await;
        match case {
            "protocol 16" => f.describe_target_protocol(16),
            "protocol 0" => f.describe_target_protocol(0),
            _ => {
                f.describe_target_snapshot_format(evorch_core::restart::SNAPSHOT_FORMAT_VERSION + 1)
            }
        }
        let failure = result(&f, f.request("protocol-mismatch").await)
            .await
            .unwrap_err();
        assert_eq!(failure.code, ErrorCode::InvalidRequest);
        assert_eq!(failure.retry, RetryAdvice::Never);
        assert_eq!(
            failure.details,
            Some(ErrorDetails::RestartRefusal {
                reason: RestartRefusalReason::TargetExecutableChanged,
            })
        );
        if case == "protocol 16" {
            let message = &failure.message;
            assert!(
                message.starts_with(&format!(
                    "{PROTOCOL_MISMATCH_PREFIX} running core v{}, restart target v16.",
                    workbench_protocol::handshake::ProtocolVersion::CURRENT.0
                )),
                "{message}"
            );
            let steps = [
                "Cleanly stop the running core",
                "wait for it to exit",
                "cold-start the target build",
            ]
            .map(|step| {
                message
                    .find(step)
                    .unwrap_or_else(|| panic!("{step}: {message}"))
            });
            assert!(steps.is_sorted(), "{message}");
        } else {
            assert!(
                failure
                    .message
                    .starts_with("restart target executable or handoff format is incompatible"),
                "{}",
                failure.message
            );
            assert!(
                !failure.message.starts_with(PROTOCOL_MISMATCH_PREFIX),
                "{}",
                failure.message
            );
        }
        for leaked in [f.root().to_str().unwrap(), "target.sh", "/bin/sh"] {
            assert!(!failure.message.contains(leaked), "{}", failure.message);
        }
        f.assert_running_untouched();
        f.shutdown().await;
    }
}

#[tokio::test]
async fn public_cancel_checks_revision_and_existing_capture_boundary() {
    use core_launcher::handoff::{
        ProbeLimits,
        targets::{RestartTarget, TargetRequirements, TargetSelection},
    };
    use storage::recovery::restart::{RestartMetadata, RestartMutation};
    let mut f = Fixture::new().await;
    result(&f, f.request("capture").await).await.unwrap();
    f.finalizer.reached.notified().await;
    let id = f.core.snapshot().id.unwrap();
    let before = f.core.snapshot();
    let mut stale = f.cancel("stale-cancel");
    let LifecycleCommand::Restart(RestartCommand::Cancel(ref mut c)) = stale else {
        panic!()
    };
    c.expected_revision = Revision(before.revision + 1);
    assert!(f.submit(stale).is_err());
    assert_eq!(before.revision, f.core.snapshot().revision);
    let path = f.root().join("target.sh");
    let checked = RestartTarget::preflight(
        TargetSelection {
            id: "selected",
            configured_path: Some(&path),
            timeout: std::time::Duration::from_secs(300),
        },
        &f.current,
        TargetRequirements {
            handoff: 1,
            restart: storage::recovery::restart::RESTART_FORMAT_VERSION,
            snapshot: evorch_core::restart::SNAPSHOT_FORMAT_VERSION,
            storage_schema: 62,
            protocol: f.description.protocol,
            platform: &f.description.platform,
        },
        ProbeLimits::default(),
        std::future::pending(),
    )
    .await
    .unwrap()
    .before_capture(&f.current, ProbeLimits::default(), std::future::pending())
    .await
    .unwrap();
    let metadata = RestartMetadata {
        restart_id: "capture-tx".into(),
        capture_id: "capture".into(),
        config_identity: "config".into(),
        old_epoch: 7,
        old_build: "old".into(),
        purpose: storage::recovery::restart::RestartPurpose::PlannedExec(
            storage::recovery::restart::PlannedTarget {
                successor_epoch: 8,
                successor_build: f.description.build_identity.clone(),
                target_identity: "selected".into(),
            },
        ),
        handoff_version: 1,
        snapshot_version: evorch_core::restart::SNAPSHOT_FORMAT_VERSION,
        storage_version: 62,
        old_builtin_tool_names: f.host.runtime.restart_builtin_tool_names(),
        old_compiled_catalog_fingerprint: None,
        new_compiled_catalog_fingerprint: None,
        old_effective_tools_fingerprint: None,
        new_effective_tools_fingerprint: None,
    };
    let tx = f
        .host
        .composition
        .storage_writer
        .mutate_restart(
            "capture-tx".into(),
            None,
            RestartMutation::Create(Box::new(metadata)),
        )
        .unwrap();
    f.core
        .start_finalization(
            id,
            &mut f.host,
            tx,
            evorch_core::restart::FinalizationTarget::new(f.current.clone(), checked),
        )
        .unwrap();
    assert!(f.submit(f.cancel("after-capture")).is_err());
    assert_ne!(
        f.core.snapshot().phase,
        evorch_core::restart::RestartPhase::Running
    );
    // #710 intentionally ends fail-closed without an installed exec environment.
    assert!(f.core.wait_finalization(id).await.is_err());
    assert!(f.submit(f.cancel("after-finalization")).is_err());
    f.shutdown().await;
}

#[tokio::test]
async fn lost_request_reply_reads_back_without_new_inspection_or_restart() {
    let mut f = Fixture::new().await;
    let hold = f.host.restart_producers()[1].try_enter().unwrap();
    let request = f.request("lost-reply").await;
    drop(f.submit(command(request.clone())).unwrap());
    f.event(3, "lost-reply").await;
    let before = f.core.snapshot();
    std::fs::remove_file(f.root().join("target.sh")).unwrap();
    result(&f, request.clone()).await.unwrap();
    let mut changed = request;
    changed.binding.target_id = id("other");
    assert!(result(&f, changed).await.is_err());
    assert_eq!(before.id, f.core.snapshot().id);
    assert_eq!(before.revision, f.core.snapshot().revision);
    f.submit(f.cancel("cancel-lost"))
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    drop(hold);
    assert_eq!(f.finalizer.calls.load(Ordering::SeqCst), 0);
    f.shutdown().await;
}

#[tokio::test]
async fn strict_local_config_and_pre_capture_reprobe_fail_before_transaction() {
    let mut f = Fixture::new().await;
    let request = f.request("bad-config").await;
    let config = f.root().join("config.toml");
    let original = std::fs::read_to_string(&config).unwrap();
    for invalid in [
        "[core.restart]\ntimeout_secs=0\n",
        "[core.restart]\ntimeout_secs=3601\n",
        "[core.restart]\nunknown_field=true\n",
    ] {
        std::fs::write(&config, invalid).unwrap();
        assert!(result(&f, request.clone()).await.is_err());
        f.assert_running_untouched();
    }
    std::fs::write(&config, original).unwrap();
    let request = f.request("changed-binary").await;
    f.port.hold.store(2, Ordering::SeqCst);
    let response = f.submit(command(request)).unwrap();
    f.event(2, "changed-binary").await;
    // Inspection saw the original ELF/description. Stage 2 must re-probe and
    // compare the same immutable target through #710, never retarget it.
    std::fs::write(
        f.root().join("target.sh"),
        "#!/bin/sh\nprintf invalid-description\\n\n",
    )
    .unwrap();
    f.port.release();
    response.await.unwrap().unwrap();
    f.event(4, "changed-binary").await;
    assert_eq!(
        f.core.snapshot().phase,
        evorch_core::restart::RestartPhase::Running
    );
    assert_eq!(f.finalizer.calls.load(Ordering::SeqCst), 0);
    assert!(
        storage::Database::open(&f.host.composition.storage)
            .unwrap()
            .restart_transactions()
            .unwrap()
            .is_empty()
    );
    f.shutdown().await;
}

#[tokio::test]
async fn recipe_binding_aba_after_inspect_refuses_before_gate_and_transaction() {
    let mut f = Fixture::new().await;
    let request = f.request("recipe-binding-race").await;
    f.port.hold.store(2, Ordering::SeqCst);
    let response = f.submit(command(request)).unwrap();
    f.event(2, "recipe-binding-race").await;
    // A real change followed by a return to the original contents does not
    // restore an older proof. A no-op publication is tested separately.
    f.recipes.1.replace(std::collections::BTreeMap::from([(
        "changed".into(),
        workbench_host::lane::ThreadBinding {
            root: runtime::RunId::new(1),
            project_root: None,
            goal_project: None,
        },
    )]));
    f.recipes.1.replace(Default::default());
    f.port.release();
    let error = response.await.unwrap().unwrap_err();
    assert!(error.message.contains("authority changed"));
    f.assert_running_untouched();
    f.shutdown().await;
}

#[tokio::test]
async fn unchanged_publish_and_turn_completion_during_audit_can_commit() {
    ordinary_progress_can_commit(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_after_refresh_retries_final_commit_under_the_same_audit() {
    ordinary_progress_can_commit(true).await;
}

async fn ordinary_progress_can_commit(at_final_compare: bool) {
    let mut f = Fixture::new().await;
    let mut events = f.host.runtime.event_bus().subscribe();
    let run = f
        .host
        .runtime
        .delegate_chat(
            "progress",
            runtime::Role::Worker,
            "first".into(),
            runtime::RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    let waiting = move |event| {
        matches!(event, event_bus::EventKind::Lifecycle(
        event_bus::LifecycleEvent::AgentRunStateChanged { run_id, to: event_bus::AgentRunPhase::Waiting, .. }
    ) if run_id == run.to_string())
    };
    while !waiting(events.recv().await.unwrap().kind) {}
    f.recipes.0.lock().unwrap().insert(
        run,
        runtime::quiesce::RecoveryRecipe {
            settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy: runtime::quiesce::ResumePolicy::CoreOwned,
            goal_id: None,
            lane: None,
            descriptor: None,
        },
    );
    let request = f.request("normal-progress").await;
    let runtime = f.host.runtime.clone();
    let table = f.recipes.1.clone();
    let progress = async move {
        table.replace(Default::default());
        runtime.send_message(run, "another turn".into()).unwrap();
        while !waiting(events.recv().await.unwrap().kind) {}
    };
    let response = if at_final_compare {
        let (release, start) = tokio::sync::oneshot::channel();
        let (done, finished) = std::sync::mpsc::channel();
        let progress = tokio::spawn(async move {
            start.await.unwrap();
            progress.await;
            done.send(()).unwrap();
        });
        f.graphs.before_commit(move || {
            tokio::task::block_in_place(|| {
                release.send(()).unwrap();
                finished.recv().unwrap();
            });
        });
        let response = f.submit(command(request)).unwrap();
        progress.await.unwrap();
        response
    } else {
        f.port.hold.store(2, Ordering::SeqCst);
        let response = f.submit(command(request)).unwrap();
        f.event(2, "normal-progress").await;
        progress.await;
        f.port.release();
        response
    };
    response.await.unwrap().unwrap();
    let attempt = f.core.snapshot().id.unwrap();
    f.core.wait_sealed(attempt).await.unwrap();
    assert_eq!(
        attempt.generation(),
        1,
        "re-observation did not allocate an attempt"
    );
    f.shutdown().await;
}

#[tokio::test]
async fn live_adapter_releases_reservation_only_after_canonical_reversible_cancel() {
    use evorch_core::restart::public::{LiveUndisposedAdmission, UndisposedAdmission};
    let f = Fixture::new().await;
    let epoch = f.host.host.lock().unwrap().projection().instance_epoch();
    let collector = f.host.graph_collector().clone();
    let adapter = LiveUndisposedAdmission {
        collector: collector.clone(),
        core: f.core.clone(),
        epoch,
    };
    let revision = collector.snapshot().unwrap().snapshot_revision;
    let id = adapter
        .admit(revision, &mut || f.core.request().map_err(|_| conflict()))
        .unwrap();
    assert!(
        adapter
            .admit(revision, &mut || -> Result<_, AdminFailure> {
                panic!("reservation must refuse before transition")
            })
            .is_err()
    );
    f.core.cancel(id).unwrap();
    assert_eq!(
        f.core.snapshot().phase,
        evorch_core::restart::RestartPhase::Running
    );
    let next = adapter
        .admit(revision, &mut || f.core.request().map_err(|_| conflict()))
        .unwrap();
    assert_ne!(id, next);
    f.core.cancel(next).unwrap();
    f.shutdown().await;
}

#[tokio::test]
async fn recipe_collection_metadata_race_refuses_prepared_before_gate_or_transaction() {
    let f = Fixture::new().await;
    // A retained run's metadata changes, not its live-set membership. The runtime
    // unit regression also covers active runs with unchanged incarnations.
    let run = f.host.runtime.delegate_background(
        runtime::Role::Worker,
        "done".into(),
        Default::default(),
    );
    f.host.runtime.wait(run).await.unwrap();
    let request = f.request("recipe-metadata-race").await;
    let entered = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let release = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    *f.recipes.2.lock().unwrap() = Some((entered.clone(), release.clone()));
    let response = f.submit(command(request)).unwrap();
    entered.wait().await;
    f.host
        .runtime
        .bind_thread_root("changed-during-collect", run)
        .unwrap();
    release.wait().await;
    assert!(response.await.unwrap().is_err());
    f.assert_running_untouched();
    f.shutdown().await;
}
