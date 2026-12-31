//! A restore of a lane root whose cloud recovery cannot be vouched for tells the lead once
//! per committed restore, and only while the lane is still the one the restore saw
//! (ADR 0056 §10). No call is listed as interrupted here: the findings are the only reason.
use super::setup_required::authority;
use super::*;
use crate::cloud_exec::CloudInterruptionLedger;
use crate::cloud_exec::recovery::test_hooks::{AFTER_RESTORE_COMMIT, JOURNAL_READ_FAULT};
use crate::cloud_exec::testing::{self, FixedEnvironments, FixedResolver, ScriptedDispatch};
use event_bus::event::diagnostic_codes::CLOUD_RECOVERY_ATTENTION;
use integration::MANUAL_SOURCES;
use storage::lane_delivery::CLOUD_RECOVERY_ATTENTION as REASON;

/// A finished lane root that used a cloud environment, and the lead that manages the lane.
async fn finished_cloud_lane(
    environments: Option<Arc<FixedEnvironments>>,
) -> (Fixture, crate::lanes::LaneOpened) {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "cloud").await;
    let root = lane.root_run_id;
    f.finish(root).await;
    let store = f.runtime.shared.run_store.get().unwrap();
    let mut record = store.restore_record(root).unwrap().unwrap();
    let mut descriptor: crate::restore::RunRestoreDescriptor =
        serde_json::from_str(&record.config_json).unwrap();
    descriptor.cloud_interruptions = Some(CloudInterruptionLedger {
        run_id: root.to_string(),
        calls: [("A".to_owned(), "interruption-a".to_owned())].into(),
    });
    assert_eq!(descriptor.interrupted_tool_calls, []);
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    f.storage.handle().upsert_run_context(&record).unwrap();
    let dispatch = ScriptedDispatch::new(|_| ScriptedDispatch::completed("unused"));
    assert!(match environments {
        Some(environments) => testing::install_with_environments(
            &f.runtime,
            FixedResolver::Cloud,
            dispatch,
            environments
        ),
        None => testing::install(&f.runtime, FixedResolver::Cloud, dispatch),
    });
    (f, lane)
}

/// Restores the finished root without a message, and returns the Warnings of that restore.
async fn restore(f: &mut Fixture, root: RunId) -> Vec<String> {
    let mut events = f.runtime.shared.bus.subscribe();
    f.runtime.resume_chat(root, authority()).unwrap();
    f.phase(root, AgentRunPhase::Waiting).await;
    events
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Diagnostic(diagnostic) if diagnostic.code == CLOUD_RECOVERY_ATTENTION => {
                Some(diagnostic.detail)
            }
            _ => None,
        })
        .collect()
}

fn reports(f: &Fixture, lane: &crate::lanes::LaneOpened) -> Vec<event_bus::LaneReport> {
    f.storage
        .handle()
        .lane_reports(&lane.lane_id, 0, 50)
        .unwrap()
        .reports
        .into_iter()
        .filter(|report| report.reason_code.as_deref() == Some(REASON))
        .collect()
}

fn lead_notices(f: &Fixture, lane: &crate::lanes::LaneOpened) -> u64 {
    rusqlite::Connection::open(&f.config.db_path)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM lane_notifications WHERE lane_id = ?1 \
             AND event_kind = 'failed' AND destination_thread_id = 'delivery-lead'",
            [&lane.lane_id],
            |row| row.get(0),
        )
        .unwrap()
}

/// One restore with one finding: one Warning and one more report and notice of it.
async fn told_once(f: &mut Fixture, lane: &crate::lanes::LaneOpened, finding: &str, count: usize) {
    let warnings = restore(f, lane.root_run_id).await;

    let [warning] = &warnings[..] else {
        panic!("{finding}: {warnings:?}");
    };
    assert_eq!(
        warning,
        &format!("Cloud tool recovery needs attention: {finding}.")
    );
    let reports = reports(f, lane);
    assert_eq!(reports.len(), count, "{finding}");
    let report = reports.last().unwrap();
    assert_eq!(report.status, LaneStatus::Failed);
    assert_eq!(report.producer, event_bus::LaneReportProducer::Harness);
    assert!(report.summary.contains(finding), "{}", report.summary);
    assert_eq!(lead_notices(f, lane), count as u64, "{finding}");
    // It is neither a close nor the lane's terminal work.
    let store = f.storage.handle();
    assert_eq!(
        store.current_lane_close(lane.lane_id.clone()).unwrap(),
        None
    );
    let guard = store.lane_wake_guard(lane.lane_id.clone()).unwrap();
    assert_eq!(guard.failure_episode, None, "{finding}");
}

#[tokio::test]
async fn each_restore_with_a_finding_tells_the_lead_once() {
    MANUAL_SOURCES
        .scope((), async {
            let (mut f, lane) =
                finished_cloud_lane(Some(FixedEnvironments::new(Some(Vec::new())))).await;
            let root = lane.root_run_id;

            JOURNAL_READ_FAULT.set(true);
            told_once(&mut f, &lane, "dispatch journal unavailable", 1).await;
            f.finish(root).await;

            f.sql(&format!(
                "INSERT INTO cloud_dispatches (record_id, run_id, interruption, call_id, tool, \
                 env_id, incarnation, recorded_at_ns) \
                 VALUES ('00000000-0000-4000-8000-000000000001', '{root}', 'i', 'c', x'00', \
                 'e', 1, 1)"
            ));
            told_once(&mut f, &lane, "unreadable dispatch records: 1", 2).await;
        })
        .await;
}

#[tokio::test]
async fn unknown_environments_are_told_and_a_lane_that_moved_on_gets_no_report() {
    MANUAL_SOURCES
        .scope((), async {
            let (mut f, lane) = finished_cloud_lane(None).await;
            let root = lane.root_run_id;
            told_once(&mut f, &lane, "environments unknown", 1).await;
            f.finish(root).await;

            // After the lane is fixed for the report, the same root starts again.
            let store = f.storage.handle();
            let held = store.lane(&lane.lane_id).unwrap().unwrap();
            let (lane_id, revision) = (lane.lane_id.clone(), held.management_revision);
            let handle = store.clone();
            AFTER_RESTORE_COMMIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |_| {
                    handle
                        .start_lane_run(&lane_id, revision, &root.to_string(), 200)
                        .unwrap();
                    Ok(())
                }));
            });

            let warnings = restore(&mut f, root).await;

            assert_eq!(
                store.lane(&lane.lane_id).unwrap().unwrap().generation,
                held.generation + 1
            );
            assert_eq!(warnings.len(), 2, "{warnings:?}");
            assert!(warnings[1].contains("The lane changed"), "{warnings:?}");
            assert_eq!(reports(&f, &lane).len(), 1);
            assert_eq!(lead_notices(&f, &lane), 1);
        })
        .await;
}
