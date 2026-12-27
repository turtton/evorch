use super::*;
fn seed_lane(f: &Fixture, lead: RunId, index: usize, run: RunId) -> LaneRecord {
    f.storage
        .handle()
        .create_lane(NewLane {
            lane_id: format!("recovery-{index:03}"),
            thread_id: format!("recovery-thread-{index:03}"),
            origin_thread_id: "lead".into(),
            origin_run_id: lead.to_string(),
            creation_key: format!("recovery-call-{index}"),
            brief: brief(),
            start_seed: serde_json::to_string(&StartSeed {
                run_id: run,
                project_root: None,
            })
            .unwrap(),
            project_id: None,
            project_root: None,
            title: None,
            at_ns: 1,
        })
        .unwrap()
        .lane
}
fn sql(f: &Fixture) -> rusqlite::Connection {
    rusqlite::Connection::open(f._dir.path().join("lanes.db")).unwrap()
}
fn corrupt_graph(f: &Fixture, runs: &[RunId]) {
    // Broken payloads must not erase readable relational identities.
    let mut db = sql(f);
    let tx = db.transaction().unwrap();
    tx.execute(
        "INSERT INTO recovery_manifests VALUES('blocked',1,1,0,?1,0,'[]')",
        [runs.len()],
    )
    .unwrap();
    for run in runs {
        tx.execute(
            "INSERT INTO recovery_members VALUES('blocked',?1,'old',0,NULL,1,'broken')",
            [run.to_string()],
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

#[tokio::test]
async fn restart_busy_preserves_stopped_lane_until_explicit_retry() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let run = f.runtime.shared.run_ids.next();
    let lane = seed_lane(&f, lead, 0, run);
    f.storage
        .handle()
        .block_lane_start(&lane.lane_id, storage::lanes::LANE_START_OPERATOR_STOP, 2)
        .unwrap();
    let before = f.storage.handle().lane(&lane.lane_id).unwrap().unwrap();
    let intents = serde_json::to_value(f.runtime.resume_intents().unwrap()).unwrap();
    let attempt = f.runtime.begin_restart_quiesce().unwrap();
    assert_eq!(
        f.runtime
            .resume_stopped_lane(&lane.lane_id)
            .unwrap_err()
            .code,
        "restart_busy"
    );
    assert_eq!(
        f.storage.handle().lane(&lane.lane_id).unwrap().unwrap(),
        before
    );
    assert_eq!(
        serde_json::to_value(f.runtime.resume_intents().unwrap()).unwrap(),
        intents
    );
    f.runtime.cancel_restart_quiesce(&attempt).unwrap();
    assert_eq!(
        f.runtime.resume_stopped_lane(&lane.lane_id).unwrap(),
        Some(run)
    );
    f.phase(run, AgentRunPhase::Waiting).await;
    f.cancel(run).await;
    f.cancel(lead).await;
}
#[tokio::test]
async fn graph_exclusion_precedes_limit_and_only_the_201st_lane_is_admitted() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let excluded = (0..200)
        .map(|i| {
            let run = f.runtime.shared.run_ids.next();
            seed_lane(&f, lead, i, run);
            run
        })
        .collect::<Vec<_>>();
    let run = f.runtime.shared.run_ids.next();
    seed_lane(&f, lead, 200, run);
    corrupt_graph(&f, &excluded);
    f.runtime.fence_graph_lane_recovery().unwrap();
    let before = f.model.admissions.lock().unwrap().len();
    assert_eq!(f.storage.handle().unstarted_lanes(1000).unwrap().len(), 200);
    assert_eq!(
        f.storage
            .handle()
            .unstarted_lanes_excluding(1, f.runtime.lane_recovery_exclusions())
            .unwrap()[0]
            .lane_id,
        "recovery-200"
    );
    assert_eq!(f.runtime.recover_unstarted_lanes().unwrap(), [run]);
    f.phase(run, AgentRunPhase::Waiting).await;
    assert_eq!(
        &f.model.admissions.lock().unwrap()[before..],
        &[run.to_string()]
    );
    assert!(
        f.storage
            .handle()
            .unstarted_lanes_excluding(1, f.runtime.lane_recovery_exclusions())
            .unwrap()
            .is_empty()
    );
    assert!(f.runtime.recover_unstarted_lanes().unwrap().is_empty());
    let admissions = f.model.admissions.lock().unwrap().len();
    let requests = f.model.requests.lock().unwrap().len();
    // The owned retry future must terminate despite 200 excluded pending rows.
    // Await its semantic completion; runner-level hang detection catches regressions.
    f.runtime.prepare_lane_recovery().unwrap().await;
    assert_eq!(f.model.admissions.lock().unwrap().len(), admissions);
    assert_eq!(f.model.requests.lock().unwrap().len(), requests);
    assert_eq!(
        f.model
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _, _)| excluded.iter().any(|run| run.to_string() == *id))
            .count(),
        0
    );
    assert_eq!(f.storage.handle().unstarted_lanes(1000).unwrap().len(), 200);
    f.cancel(run).await;
    f.cancel(lead).await;
}
#[tokio::test]
async fn stopped_graph_lane_is_rejected_before_admission_or_ledger_changes() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let run = f.runtime.shared.run_ids.next();
    let lane = seed_lane(&f, lead, 0, run);
    corrupt_graph(&f, &[run]);
    f.storage
        .handle()
        .block_lane_start(&lane.lane_id, storage::lanes::LANE_START_OPERATOR_STOP, 2)
        .unwrap();
    f.runtime.fence_graph_lane_recovery().unwrap();
    let before = f.storage.handle().lane(&lane.lane_id).unwrap().unwrap();
    assert_eq!(
        f.runtime
            .resume_stopped_lane(&lane.lane_id)
            .unwrap_err()
            .code,
        "graph_recovery_required"
    );
    assert_eq!(
        f.storage.handle().lane(&lane.lane_id).unwrap().unwrap(),
        before
    );
    let seed = serde_json::from_str(&lane.start_seed).unwrap();
    assert_eq!(
        f.runtime.start_recovered(&lane, &seed).unwrap_err().code,
        "graph_recovery_required"
    );
    assert!(f.runtime.recover_unstarted_lanes().unwrap().is_empty());
    assert_eq!(
        f.storage.handle().lane(&lane.lane_id).unwrap().unwrap(),
        before
    );
    f.cancel(lead).await;
}
#[tokio::test]
async fn deleting_a_manifest_keeps_its_orphan_lane_recoverable() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let run = f.runtime.shared.run_ids.next();
    seed_lane(&f, lead, 0, run);
    corrupt_graph(&f, &[run]);
    let db = sql(&f);
    // A retained intent without a manifest is NOT graph ownership.
    let mut intent = f
        .runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == lead)
        .unwrap();
    intent.run_id = run;
    intent.incarnation = "old".into();
    intent.wait = crate::quiesce::ResumeWait::AdmissionQueued;
    intent.inputs.clear();
    intent.checkpoint = None;
    intent.snapshot = None;
    intent.provider_input = None;
    intent.initial_input = Some(crate::quiesce::DurableInput {
        id: "orphan".into(),
        text: "recover".into(),
        trusted_user: true,
        model_preference_update: crate::ModelPreferenceUpdate::Keep,
    });
    db.execute(
        "INSERT INTO resume_intents(run_id,incarnation,payload) VALUES(?1,'old',?2)",
        rusqlite::params![run.to_string(), serde_json::to_string(&intent).unwrap()],
    )
    .unwrap();
    db.execute("DELETE FROM recovery_manifests", []).unwrap();
    assert!(
        f.runtime
            .recovery_plan()
            .unwrap()
            .report
            .skipped
            .iter()
            .any(|entry| entry.runs == [run]
                && entry.reason == crate::quiesce::RecoveryReason::NoCommittedManifest)
    );
    f.runtime.fence_graph_lane_recovery().unwrap();
    assert!(f.runtime.lane_recovery_exclusions().is_empty());
    assert_eq!(f.runtime.recover_unstarted_lanes().unwrap(), [run]);
    f.phase(run, AgentRunPhase::Waiting).await;
    f.cancel(run).await;
    f.cancel(lead).await;
}

#[tokio::test]
async fn idempotent_open_of_a_graph_lane_never_admits() {
    let mut f = Fixture::new();
    let lead = f
        .runtime
        .delegate_chat(
            "lead",
            Role::Orchestrator,
            "coordinate".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                ..Default::default()
            },
        )
        .unwrap();
    f.phase(lead, AgentRunPhase::Waiting).await;
    *f.model.lead.lock().unwrap() = Some(lead.to_string());
    let run = f.runtime.shared.run_ids.next();
    let lane = seed_lane(&f, lead, 0, run);
    corrupt_graph(&f, &[run]);
    f.runtime.fence_graph_lane_recovery().unwrap();
    let before = f.storage.handle().lane(&lane.lane_id).unwrap().unwrap();
    let admissions = f.model.admissions.lock().unwrap().len();
    let requests = f.model.requests.lock().unwrap().len();
    for _ in 0..2 {
        assert_eq!(
            f.runtime
                .open_lane(lead, "recovery-call-0", brief())
                .unwrap_err()
                .code,
            "graph_recovery_required"
        );
    }
    assert_eq!(
        f.storage.handle().lane(&lane.lane_id).unwrap().unwrap(),
        before
    );
    assert_eq!(f.storage.handle().unstarted_lanes(200).unwrap(), [before]);
    assert!(f.runtime.shared.lanes.opening.lock().unwrap().is_empty());
    assert!(
        f.runtime
            .shared
            .lanes
            .creation_intents
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(f.runtime.admission_snapshot(run).is_none());
    assert!(f.runtime.inspect_agent(run).is_err());
    assert_eq!(f.model.admissions.lock().unwrap().len(), admissions);
    assert_eq!(f.model.requests.lock().unwrap().len(), requests);
    f.cancel(lead).await;
}

// Given: a core with no unstarted lane left to recover, and a lead whose new lane would run on a
//        provider that is not set up
// When: the lead opens the lane through the ordinary open, and the core restarts
// Then: the refusal alone leaves the start held with the reason (no scan runs after it), and the
//       restarted core never tries the lane
#[tokio::test]
async fn a_lane_opened_on_a_provider_that_is_not_set_up_is_held_by_its_own_refusal() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    f.model.refuse_setup.lock().unwrap().insert("*".into());
    let opened = f.runtime.open_lane(lead, "call", brief()).unwrap();
    next_diagnostic(&mut f, "lane_setup_required").await;

    let record = f.storage.handle().lane(&opened.lane_id).unwrap().unwrap();
    assert_eq!(
        record.start_blocked_reason.as_deref(),
        Some("setup_required: claude is not set up")
    );
    assert!(!record.is_started());

    let (restarted, model, _events) = f.restarted();
    assert!(restarted.recover_unstarted_lanes().unwrap().is_empty());
    assert!(model.admissions.lock().unwrap().is_empty());
    f.cancel(lead).await;
}

/// Waits for the next diagnostic of `code` on the fixture's bus.
async fn next_diagnostic(f: &mut Fixture, code: &str) {
    loop {
        if matches!(&f.events.recv().await.unwrap().kind, EventKind::Diagnostic(d) if d.code == code)
        {
            return;
        }
    }
}

/// How many diagnostics of `code` the fixture's bus carried since the last call.
fn diagnostics(f: &mut Fixture, code: &str) -> usize {
    f.events
        .drain_pending_snapshot()
        .into_iter()
        .filter(|event| matches!(&event.kind, EventKind::Diagnostic(d) if d.code == code))
        .count()
}

// Given: two unstarted lanes, one whose provider is not set up and one that is healthy
// When: the startup scan runs, again after the refusal settled, and again in a restarted core
// Then: the refused lane is tried exactly once, its start is held with the reason (and the user is
//       told once), and the healthy lane of the same scan starts; no later scan, retry future or
//       restart tries the refused lane again
#[tokio::test]
async fn a_lane_whose_provider_is_not_set_up_is_held_after_one_refusal_and_the_others_start() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let (refused, healthy) = (
        f.runtime.shared.run_ids.next(),
        f.runtime.shared.run_ids.next(),
    );
    let lane = seed_lane(&f, lead, 0, refused);
    seed_lane(&f, lead, 1, healthy);
    f.model
        .refuse_setup
        .lock()
        .unwrap()
        .insert(refused.to_string());
    let admissions_of = |model: &Model, run: RunId| {
        model
            .admissions
            .lock()
            .unwrap()
            .iter()
            .filter(|id| **id == run.to_string())
            .count()
    };

    assert_eq!(f.runtime.recover_unstarted_lanes().unwrap().len(), 2);
    assert!(matches!(
        f.runtime.wait_admission(refused).await,
        Err(crate::RuntimeError::SetupRequired { .. })
    ));
    // The refusal itself holds the lane and tells the user, once: no scan is needed for it. The
    // healthy lane of the same scan starts.
    let (mut waiting, mut told) = (false, 0);
    while !(waiting && told > 0) {
        match f.events.recv().await.unwrap().kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. })
                if run_id == healthy.to_string() && to == AgentRunPhase::Waiting =>
            {
                waiting = true;
            }
            EventKind::Diagnostic(d) if d.code == "lane_setup_required" => told += 1,
            _ => {}
        }
    }
    assert_eq!(told, 1);
    assert_eq!(admissions_of(&f.model, refused), 1);
    // A scan after the hold goes on without an error.
    assert!(f.runtime.recover_unstarted_lanes().unwrap().is_empty());
    let record = f.storage.handle().lane(&lane.lane_id).unwrap().unwrap();
    let held = record.start_blocked_reason.expect("the start is held");
    assert!(held == "setup_required: claude is not set up", "{held}");
    assert!(
        f.storage
            .handle()
            .unstarted_lanes_excluding(10, f.runtime.lane_recovery_exclusions())
            .unwrap()
            .iter()
            .all(|unstarted| unstarted.lane_id != lane.lane_id)
    );

    assert!(f.runtime.recover_unstarted_lanes().unwrap().is_empty());
    f.runtime.prepare_lane_recovery().unwrap().await;
    assert_eq!(admissions_of(&f.model, refused), 1);
    assert_eq!(diagnostics(&mut f, "lane_setup_required"), 0);

    let (restarted, model, _events) = f.restarted();
    restarted.recover_unstarted_lanes().unwrap();
    assert_eq!(admissions_of(&model, refused), 0);
    f.cancel(healthy).await;
    f.cancel(lead).await;
}

fn unstarted_lane(f: &Fixture, lead: RunId, lane_id: &str, start_seed: String) {
    f.storage
        .handle()
        .create_lane(NewLane {
            lane_id: lane_id.into(),
            thread_id: format!("{lane_id}-thread"),
            origin_thread_id: "lead".into(),
            origin_run_id: lead.to_string(),
            creation_key: format!("{lane_id}-call"),
            brief: brief(),
            start_seed,
            project_id: None,
            project_root: None,
            title: None,
            at_ns: 1,
        })
        .unwrap();
}

fn healthy_lane(f: &Fixture, lead: RunId, lane_id: &str) -> RunId {
    let run = f.runtime.shared.run_ids.next();
    let seed = serde_json::to_string(&StartSeed {
        run_id: run,
        project_root: None,
    })
    .unwrap();
    unstarted_lane(f, lead, lane_id, seed);
    run
}

// Given: a lane whose start seed cannot be read, ordered before two healthy lanes, with a
//        graph exclusion in force (which makes the scan query look into the seeds)
// When: the startup scan and its retry future run, and again in a restarted core
// Then: the healthy lanes start; the broken one is reported once per process to the user and
//       once in all to its lead, and does not keep the retry future alive
#[tokio::test]
async fn a_lane_that_cannot_start_is_reported_and_does_not_stop_the_others() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    f.runtime
        .shared
        .lanes
        .graph_exclusions
        .set(["run-9999".to_string()].into())
        .unwrap();
    unstarted_lane(&f, lead, "a-broken", "not json".into());
    let first = healthy_lane(&f, lead, "b-healthy");
    let second = healthy_lane(&f, lead, "c-healthy");

    assert_eq!(
        f.runtime.recover_unstarted_lanes().unwrap(),
        [first, second]
    );
    assert_eq!(diagnostics(&mut f, LANE_RECOVERY_FAILED), 1);
    let report = f
        .storage
        .handle()
        .lane_current_report("a-broken")
        .unwrap()
        .expect("the lead has a report of the failure");
    assert_eq!(report.status, event_bus::LaneStatus::Failed);
    assert_eq!(report.producer, event_bus::LaneReportProducer::Harness);
    assert_eq!(report.reason_code.as_deref(), Some("restore_failed"));
    assert!(
        report.summary.contains("restore_failed"),
        "{}",
        report.summary
    );

    assert!(f.runtime.recover_unstarted_lanes().unwrap().is_empty());
    f.runtime.prepare_lane_recovery().unwrap().await;
    assert_eq!(diagnostics(&mut f, LANE_RECOVERY_FAILED), 0);

    let (restarted, _model, mut events) = f.restarted();
    restarted.recover_unstarted_lanes().unwrap();
    assert_eq!(
        events
            .drain_pending_snapshot()
            .into_iter()
            .filter(|event| matches!(&event.kind, EventKind::Diagnostic(d) if d.code == LANE_RECOVERY_FAILED))
            .count(),
        1
    );
    let broken = f.storage.handle().lane("a-broken").unwrap().unwrap();
    assert_eq!(broken.latest_report_seq, 1);

    let listed = f.list(lead).await;
    let shown = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["lane_id"] == "a-broken")
        .expect("the lead still lists the broken lane");
    assert!(shown.to_string().contains("restore_failed"), "{shown}");
    for id in [first, second, lead] {
        f.cancel(id).await;
    }
}

// Given: a lane row that does not decode, ordered before a healthy lane
// When: the startup scan and its retry future run
// Then: the healthy lane starts and the user is told once which lane could not be read
#[tokio::test]
async fn an_undecodable_lane_row_does_not_stop_the_others() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    healthy_lane(&f, lead, "a-unreadable");
    let healthy = healthy_lane(&f, lead, "b-healthy");
    sql(&f)
        .execute(
            "UPDATE lanes SET brief_json = 'not json' WHERE lane_id = 'a-unreadable'",
            [],
        )
        .unwrap();

    assert_eq!(f.runtime.recover_unstarted_lanes().unwrap(), [healthy]);
    let told: Vec<_> = f
        .events
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Diagnostic(d) if d.code == LANE_RECOVERY_FAILED => Some(d.detail),
            _ => None,
        })
        .collect();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("a-unreadable"), "{told:?}");

    // Before anything else drains the bus, which would take this run's state events with it.
    f.phase(healthy, AgentRunPhase::Waiting).await;
    assert!(f.runtime.recover_unstarted_lanes().unwrap().is_empty());
    f.runtime.prepare_lane_recovery().unwrap().await;
    assert_eq!(diagnostics(&mut f, LANE_RECOVERY_FAILED), 0);
    f.cancel(healthy).await;
    f.cancel(lead).await;
}

// Given: as many lanes that cannot start as one scan reads, ordered before a healthy lane
// When: the startup scan runs twice
// Then: the lanes that failed no longer fill the scan, so the second one starts the healthy lane
#[tokio::test]
async fn lanes_that_failed_do_not_fill_the_scan() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    for index in 0..200 {
        unstarted_lane(&f, lead, &format!("a-broken-{index:03}"), "not json".into());
    }
    let healthy = healthy_lane(&f, lead, "b-healthy");

    assert!(f.runtime.recover_unstarted_lanes().unwrap().is_empty());
    assert_eq!(f.runtime.recover_unstarted_lanes().unwrap(), [healthy]);
    f.phase(healthy, AgentRunPhase::Waiting).await;
    f.cancel(healthy).await;
    f.cancel(lead).await;
}

// Given: as many lanes that cannot start as one scan reads, followed only by a lane row that
//        does not decode
// When: the startup scan and its retry future run, twice
// Then: the retry future reports the unread row before ending, and reports it only once
#[tokio::test]
async fn an_undecodable_row_behind_a_full_batch_of_failures_is_reported_once() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    for index in 0..200 {
        unstarted_lane(&f, lead, &format!("a-broken-{index:03}"), "not json".into());
    }
    unstarted_lane(&f, lead, "b-unreadable", "{}".into());
    sql(&f)
        .execute(
            "UPDATE lanes SET brief_json = 'not json' WHERE lane_id = 'b-unreadable'",
            [],
        )
        .unwrap();

    let told = |f: &mut Fixture| {
        f.events
            .drain_pending_snapshot()
            .into_iter()
            .filter(|event| {
                matches!(&event.kind, EventKind::Diagnostic(d)
                    if d.code == LANE_RECOVERY_FAILED && d.detail.contains("b-unreadable"))
            })
            .count()
    };
    f.runtime.prepare_lane_recovery().unwrap().await;
    assert_eq!(told(&mut f), 1);
    f.runtime.prepare_lane_recovery().unwrap().await;
    assert_eq!(told(&mut f), 0);
    f.cancel(lead).await;
}

fn assert_held(f: &mut Fixture, lane_id: &str) {
    assert_eq!(diagnostics(f, LANE_RECOVERY_FAILED), 0);
    let lane = f.storage.handle().lane(lane_id).unwrap().unwrap();
    assert_eq!(lane.latest_report_seq, 0);
}

// Given: a lane whose root this process already runs without the scan having opened it
// When: the startup scan runs
// Then: the lane is held without a failure, and the lane after it starts
#[tokio::test]
async fn a_lane_that_is_starting_elsewhere_is_held_without_a_failure() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let seed = serde_json::to_string(&StartSeed {
        run_id: lead,
        project_root: None,
    })
    .unwrap();
    unstarted_lane(&f, lead, "a-elsewhere", seed);
    let healthy = healthy_lane(&f, lead, "b-healthy");

    assert_eq!(f.runtime.recover_unstarted_lanes().unwrap(), [healthy]);
    f.phase(healthy, AgentRunPhase::Waiting).await;
    assert_held(&mut f, "a-elsewhere");
    f.cancel(healthy).await;
    f.cancel(lead).await;
}

// Given: an unstarted lane of a core whose dispatch is shutting down
// When: the startup scan runs, and then the scan of the next core
// Then: no failure of the lane is recorded, and the next core starts it
#[tokio::test]
async fn a_shutting_down_core_holds_an_unstarted_lane_for_the_next_one() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let run = healthy_lane(&f, lead, "a-healthy");
    let _fence = f
        .runtime
        .fence_dispatch_shutdown(|| async { Ok::<_, String>(()) })
        .await
        .unwrap();

    assert!(f.runtime.recover_unstarted_lanes().unwrap().is_empty());
    assert_held(&mut f, "a-healthy");

    let (restarted, _model, mut events) = f.restarted();
    assert_eq!(restarted.recover_unstarted_lanes().unwrap(), [run]);
    loop {
        if let EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            reason,
            ..
        }) = events.recv().await.unwrap().kind
            && run_id == run.to_string()
        {
            assert_ne!(to, AgentRunPhase::Error, "{reason:?}");
            if to == AgentRunPhase::Waiting {
                break;
            }
        }
    }
}
