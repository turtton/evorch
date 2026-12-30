//! The cloud recovery attention report (ADR 0056 §10): it is appended only while the lane
//! still has the root and generation the restore saw, and it is a recovery diagnostic, not
//! the lane's work.
use super::*;

fn attention() -> LaneReportInput {
    LaneReportInput {
        producer: LaneReportProducer::Harness,
        reason_code: Some(CLOUD_RECOVERY_ATTENTION.into()),
        failure_episode: Some("harness:cloud-recovery:run-1:1".into()),
        artifact_revision: None,
        ..report(LaneStatus::Failed)
    }
}

fn append(
    f: &Fixture,
    generation: u64,
    root: &str,
) -> Result<Option<LaneReportAppended>, StorageError> {
    f.h()
        .append_lane_report_for_root("lane-1".into(), 1, generation, root.into(), attention(), 40)
}

/// (reports, notices of them)
fn written(f: &Fixture) -> (u64, u64) {
    let count = |sql: &str| -> u64 { f.sql().query_row(sql, [], |row| row.get(0)).unwrap() };
    (
        count("SELECT COUNT(*) FROM lane_reports"),
        count("SELECT COUNT(*) FROM lane_notifications WHERE event_kind='failed'"),
    )
}

#[test]
fn a_report_for_the_lanes_current_root_is_appended_and_notified_once_per_episode() {
    let f = Fixture::new();
    started(&f);

    let appended = append(&f, 1, "run-1").unwrap().unwrap();
    assert_eq!(appended.report.status, LaneStatus::Failed);
    assert_eq!(
        appended.report.reason_code.as_deref(),
        Some(CLOUD_RECOVERY_ATTENTION)
    );
    assert_eq!(written(&f), (1, 1));

    let retried = append(&f, 1, "run-1").unwrap().unwrap();
    assert_eq!(retried.report, appended.report);
    assert_eq!(written(&f), (1, 1));
}

#[test]
fn another_root_or_a_later_generation_of_the_same_root_gets_no_report_or_notice() {
    let f = Fixture::new();
    started(&f);

    assert_eq!(append(&f, 1, "run-other").unwrap(), None);
    assert_eq!(written(&f), (0, 0));

    // The expectation was taken at generation 1; the same root then starts again.
    f.h().start_lane_run("lane-1", 1, "run-1", 3).unwrap();
    assert_eq!(append(&f, 1, "run-1").unwrap(), None);
    assert_eq!(written(&f), (0, 0));
    assert!(append(&f, 2, "run-1").unwrap().is_some());
}

#[test]
fn the_report_keeps_a_human_close_and_the_wake_guard() {
    let f = Fixture::new();
    started(&f);
    let closed = f
        .h()
        .close_lane(human_close(&f, LaneCloseKind::HumanClosed))
        .unwrap();
    let guard = f.h().lane_wake_guard("lane-1".into()).unwrap();

    append(&f, 1, "run-1").unwrap().unwrap();

    assert_eq!(
        f.h().current_lane_close("lane-1".into()).unwrap(),
        Some(closed)
    );
    assert_eq!(f.h().lane_wake_guard("lane-1".into()).unwrap(), guard);
}
