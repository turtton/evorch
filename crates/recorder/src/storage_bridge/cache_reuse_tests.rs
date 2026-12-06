//! Which cache observations are stored: only the ones that carry a finding.

use super::*;
use event_bus::cache_diagnosis::{
    CacheBoundary, CacheIncomparableReason, CacheInputComponent, CacheInputDiagnosis,
};
use event_bus::{
    CacheBaselineMissing, CacheComparison, CacheInputOutcome, CacheMissDiagnosis, EventBus,
    ProviderEvent, RequestPurpose,
};
use storage::{Database, Storage, StorageConfig};

fn fixture() -> (tempfile::TempDir, Storage, Database) {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("events.db"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let db = Database::open(&config).unwrap();
    (dir, storage, db)
}

fn compared(previous: &str) -> CacheComparison {
    CacheComparison::Compared {
        previous_request_id: previous.into(),
        previous_cache_tokens: 1_000,
    }
}

fn input(outcome: CacheInputOutcome, previous: Option<&str>) -> CacheInputDiagnosis {
    CacheInputDiagnosis {
        previous_request_id: previous.map(str::to_owned),
        outcome,
        changed: Vec::new(),
        boundaries: Vec::new(),
        incomparable: Vec::new(),
        unexplained: Vec::new(),
    }
}

fn diagnosis(input: CacheInputDiagnosis) -> CacheMissDiagnosis {
    CacheMissDiagnosis {
        input,
        retention_drop: false,
        window_expired: false,
    }
}

fn observed(
    request_id: &str,
    comparison: CacheComparison,
    diagnosis: Option<CacheMissDiagnosis>,
) -> Event {
    observed_reading(request_id, 900, comparison, diagnosis)
}

fn observed_reading(
    request_id: &str,
    cache_read_tokens: u64,
    comparison: CacheComparison,
    diagnosis: Option<CacheMissDiagnosis>,
) -> Event {
    Event::new(ProviderEvent::CacheReuseObserved {
        request_id: request_id.into(),
        cache_read_tokens,
        comparison,
        run_id: Some("run-1".into()),
        purpose: diagnosis.is_some().then_some(RequestPurpose::Agent),
        diagnosis,
    })
}

fn stable(request_id: &str, previous: &str) -> Event {
    observed(
        request_id,
        compared(previous),
        Some(diagnosis(input(CacheInputOutcome::Stable, Some(previous)))),
    )
}

/// Every shape of cache observation the provider can emit, with whether its row is kept.
fn classified() -> Vec<(&'static str, Event, bool)> {
    let mut appended = input(CacheInputOutcome::Stable, Some("req-0"));
    appended.changed = vec![CacheInputComponent::History];
    let mut dropped = diagnosis(input(CacheInputOutcome::Stable, Some("req-0")));
    dropped.retention_drop = true;
    let mut expired = diagnosis(input(CacheInputOutcome::Stable, Some("req-0")));
    expired.window_expired = true;
    let mut expected = input(CacheInputOutcome::Expected, Some("req-0"));
    expected.changed = vec![CacheInputComponent::History];
    expected.boundaries = vec![CacheBoundary::Compaction];
    let mut boundary_on_stable = input(CacheInputOutcome::Stable, Some("req-0"));
    boundary_on_stable.boundaries = vec![CacheBoundary::RoleChain];
    let mut unexpected = input(CacheInputOutcome::Unexpected, Some("req-0"));
    unexpected.changed = vec![CacheInputComponent::Tools];
    unexpected.unexplained = vec![CacheInputComponent::Tools];
    let mut incomparable = input(CacheInputOutcome::Incomparable, None);
    incomparable.incomparable = vec![CacheIncomparableReason::NoPreviousRequest];
    let mut unexplained_on_stable = input(CacheInputOutcome::Stable, Some("req-0"));
    unexplained_on_stable.unexplained = vec![CacheInputComponent::System];
    let mut incomparable_on_stable = input(CacheInputOutcome::Stable, Some("req-0"));
    incomparable_on_stable.incomparable = vec![CacheIncomparableReason::ProtocolChanged];
    let no_baseline = |reason| CacheComparison::NoBaseline { reason };
    vec![
        ("ordinary", stable("req-1", "req-0"), false),
        (
            "stable and not flagged, but nothing was read from a warm baseline",
            observed_reading(
                "req-18",
                0,
                compared("req-0"),
                Some(diagnosis(input(CacheInputOutcome::Stable, Some("req-0")))),
            ),
            true,
        ),
        (
            "stable but the measured reuse dropped",
            observed("req-2", compared("req-0"), Some(dropped)),
            true,
        ),
        (
            "stable but the retention window expired",
            observed("req-3", compared("req-0"), Some(expired)),
            true,
        ),
        (
            "stable outcome with a changed component",
            observed("req-4", compared("req-0"), Some(diagnosis(appended))),
            true,
        ),
        (
            "stable outcome naming a boundary",
            observed(
                "req-5",
                compared("req-0"),
                Some(diagnosis(boundary_on_stable)),
            ),
            true,
        ),
        (
            "stable outcome with an unexplained component",
            observed(
                "req-6",
                compared("req-0"),
                Some(diagnosis(unexplained_on_stable)),
            ),
            true,
        ),
        (
            "stable outcome with an incomparable reason",
            observed(
                "req-7",
                compared("req-0"),
                Some(diagnosis(incomparable_on_stable)),
            ),
            true,
        ),
        (
            "boundary-explained change",
            observed("req-8", compared("req-0"), Some(diagnosis(expected))),
            true,
        ),
        (
            "unexpected change",
            observed("req-9", compared("req-0"), Some(diagnosis(unexpected))),
            true,
        ),
        (
            "incomparable input",
            observed(
                "req-10",
                compared("req-0"),
                Some(diagnosis(incomparable.clone())),
            ),
            true,
        ),
        (
            "no baseline, stable input",
            observed(
                "req-11",
                no_baseline(CacheBaselineMissing::PrefixChanged),
                Some(diagnosis(input(CacheInputOutcome::Stable, Some("req-0")))),
            ),
            true,
        ),
        (
            "no baseline, incomparable input",
            observed(
                "req-12",
                no_baseline(CacheBaselineMissing::NoPreviousRequest),
                Some(diagnosis(incomparable)),
            ),
            true,
        ),
        (
            "invalid usage",
            observed(
                "req-13",
                no_baseline(CacheBaselineMissing::InvalidUsage),
                Some(diagnosis(input(CacheInputOutcome::Stable, Some("req-0")))),
            ),
            true,
        ),
        (
            "compared without a diagnosis",
            observed("req-14", compared("req-0"), None),
            true,
        ),
        (
            "no baseline without a diagnosis",
            observed("req-15", no_baseline(CacheBaselineMissing::Expired), None),
            true,
        ),
        (
            "input diagnosis names another predecessor",
            observed(
                "req-16",
                compared("req-0"),
                Some(diagnosis(input(
                    CacheInputOutcome::Stable,
                    Some("req-other"),
                ))),
            ),
            true,
        ),
        (
            "input diagnosis names no predecessor",
            observed(
                "req-17",
                compared("req-0"),
                Some(diagnosis(input(CacheInputOutcome::Stable, None))),
            ),
            true,
        ),
    ]
}

fn stored_requests(db: &Database) -> Vec<Event> {
    db.events_all_ordered()
        .unwrap()
        .into_iter()
        .map(|row| row.event)
        .collect()
}

// Given: every kind of cache observation, in the synchronous bridge
// Then: only the ordinary comparison is dropped; every other row is stored unchanged
#[test]
fn only_an_ordinary_comparison_is_dropped() {
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session");
    let monitor = bridge.monitor();
    let cases = classified();
    for (_, event, _) in &cases {
        bridge.handle_event(event).unwrap();
    }
    let expected: Vec<Event> = cases
        .iter()
        .filter(|(_, _, kept)| *kept)
        .map(|(_, event, _)| event.clone())
        .collect();
    assert_eq!(stored_requests(&db), expected);
    let snapshot = monitor.snapshot();
    assert_eq!(snapshot.skipped_ordinary_cache_reuses, 1);
    assert_eq!(snapshot.persisted_events, expected.len() as u64);
}

// Given: a ledger-enabled bridge
// Then: the same cache observations are dropped or kept, as the ledger holds none of them
#[test]
fn the_usage_ledger_does_not_change_which_observations_are_dropped() {
    let (_dir, storage, db) = fixture();
    let pricing = std::sync::Arc::new(std::sync::RwLock::new(crate::pricing::UsagePricing::new(
        Default::default(),
        None,
    )));
    let mut bridge = StorageBridge::new(storage.handle(), "session").with_usage_ledger(pricing);
    let cases = classified();
    for (_, event, _) in &cases {
        bridge.handle_event(event).unwrap();
    }
    let kept = cases.iter().filter(|(_, _, kept)| *kept).count();
    assert_eq!(stored_requests(&db).len(), kept);
}

// Given: a request that was sent first but whose response arrives after a newer request's,
// one stable and one that regressed
// Then: each is judged by its own comparison, whatever the order of arrival
#[test]
fn a_late_response_is_judged_by_its_own_comparison() {
    for late_first in [false, true] {
        let (_dir, storage, db) = fixture();
        let mut bridge = StorageBridge::new(storage.handle(), "session");
        let older_regressed = {
            let mut regressed = diagnosis(input(CacheInputOutcome::Stable, Some("req-0")));
            regressed.retention_drop = true;
            observed("req-old", compared("req-0"), Some(regressed))
        };
        let newer_stable = stable("req-new", "req-old");
        let order = if late_first {
            [older_regressed.clone(), newer_stable]
        } else {
            [newer_stable, older_regressed.clone()]
        };
        for event in &order {
            bridge.handle_event(event).unwrap();
        }
        assert_eq!(stored_requests(&db), [older_regressed], "{late_first}");
    }
}

// Given: the production path (bus, queue, writer) and a live subscriber
// Then: the subscriber sees every cache observation; storage keeps all but the ordinary one
#[tokio::test(start_paused = true)]
async fn the_bus_still_delivers_an_ordinary_comparison_that_is_not_stored() {
    let (_dir, storage, db) = fixture();
    let bus = Arc::new(EventBus::new(1024));
    let mut live = bus.subscribe();
    let bridge = StorageBridge::new(storage.handle(), "session");
    let monitor = bridge.monitor();
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let task = spawn_test_bridge_until_shutdown(&bus, bridge, Duration::from_secs(3600), async {
        shutdown.await.unwrap();
    });
    let cases = classified();
    for (_, event, _) in &cases {
        bus.emit(event.clone());
    }
    let kept = cases.iter().filter(|(_, _, kept)| *kept).count();
    monitor
        .wait_for(|state| state.persisted_events == kept as u64 && state.pending_events == 0)
        .await;

    let mut delivered = Vec::new();
    for _ in &cases {
        delivered.push(live.recv().await.unwrap());
    }
    let sent: Vec<Event> = cases.iter().map(|(_, event, _)| event.clone()).collect();
    assert_eq!(delivered, sent);
    let expected: Vec<Event> = cases
        .iter()
        .filter(|(_, _, kept)| *kept)
        .map(|(_, event, _)| event.clone())
        .collect();
    assert_eq!(stored_requests(&db), expected);
    assert_eq!(monitor.snapshot().skipped_ordinary_cache_reuses, 1);
    stop.send(()).unwrap();
    task.await.unwrap();
}
