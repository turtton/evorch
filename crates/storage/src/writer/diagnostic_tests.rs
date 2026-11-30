use std::collections::HashMap;
use std::time::{Instant, UNIX_EPOCH};

use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, EventMeta, MessageEvent};

use super::*;
use crate::repo::event;
use crate::{Database, StorageConfig};

fn fixture() -> WriterState {
    WriterState {
        conn: Database::open_in_memory().unwrap().conn,
        accounting: event::EventAccounting::default(),
        statistics: Default::default(),
        config: StorageConfig::default(),
        pending: HashMap::new(),
        soft_warned: false,
        over_limit_warned: false,
        temp_warned: false,
        next_flush_at: Instant::now(),
        next_checkpoint_at: Instant::now(),
        diagnostic_cursor: None,
        reclaim_wal_pending: false,
        reclaim_after: None,
        index: crate::writer::index::IndexJob::inert(),
        task_progress_cursor: Default::default(),
        event_retention_cursor: Default::default(),
    }
}

fn event(ns: u64, audit: bool) -> Event {
    Event {
        meta: EventMeta {
            schema_version: event_bus::SCHEMA_VERSION,
            monotonic: Duration::ZERO,
            wall_clock: UNIX_EPOCH + Duration::from_nanos(ns),
        },
        kind: DiagnosticEvent {
            source: "sandbox".into(),
            severity: DiagnosticSeverity::Info,
            code: if audit {
                "escalation_review"
            } else {
                "ordinary"
            }
            .into(),
            detail: "details".into(),
            run_id: None,
            thread_id: None,
            call_id: None,
        }
        .into(),
    }
}

fn append(state: &mut WriterState, event: &Event) -> Result<(), StorageError> {
    super::super::append_event_to_conn(state, &Some("session".into()), event)
}

#[test]
fn retention_bounds_scanned_audits_observes_exclusive_cutoff_and_reseeds_quota() {
    let mut state = fixture();
    // A full batch of audits precedes the disposable rows, sharing a timestamp.
    // The first pass must stop at its scan budget and the second must progress.
    for _ in 0..diagnostic::SCAN_BATCH_SIZE {
        append(&mut state, &event(1, true)).unwrap();
    }
    let day_ns = 86_400_000_000_000;
    let expired = event(day_ns - 1, false);
    let boundary = event(day_ns, false);
    let future = event(day_ns + 1, false);
    let message = Event {
        kind: MessageEvent::MessageDelta {
            delta: "keep".into(),
            run_id: None,
        }
        .into(),
        ..expired.clone()
    };
    for event in [&expired, &expired, &boundary, &future, &message] {
        append(&mut state, event).unwrap();
    }
    state.config.hard_limits.max_session_bytes = state.accounting.session_bytes;
    assert!(append(&mut state, &expired).is_err());
    let now = UNIX_EPOCH + Duration::from_secs(31 * 86_400);

    assert_eq!(retain_recent(&mut state, now).unwrap(), 0);
    assert!(state.diagnostic_cursor.is_some());
    assert_eq!(retain_recent(&mut state, now).unwrap(), 2);
    assert!(state.diagnostic_cursor.is_none());
    let remaining = event::list_all_ordered(&state.conn).unwrap();
    assert_eq!(remaining.len(), diagnostic::SCAN_BATCH_SIZE + 3);
    for event in [&boundary, &future, &message] {
        assert!(remaining.iter().any(|row| &row.event == event));
    }

    // Reuse exactly the freed quota without reconnecting the warm writer.
    append(&mut state, &expired).unwrap();
    append(&mut state, &expired).unwrap();
    assert!(append(&mut state, &expired).is_err());
    // A new pass revisits late/backdated rows instead of losing them behind a cursor.
    assert_eq!(retain_recent(&mut state, now).unwrap(), 0);
    assert_eq!(retain_recent(&mut state, now).unwrap(), 2);
}

#[test]
fn bounded_retention_seeks_past_large_non_diagnostic_history() {
    let mut state = fixture();
    state
        .conn
        .execute_batch(
            "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM n WHERE x < 10000)
         INSERT INTO events(schema_version, monotonic_ns, wall_clock_ns, kind, payload)
         SELECT 1, 0, x, 'Message', '{}' FROM n;",
        )
        .unwrap();
    append(&mut state, &event(1, false)).unwrap();
    // A VM instruction guard, independent of machine speed, detects a regression
    // to scanning all event rows during an automatic maintenance tick.
    let instructions = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = instructions.clone();
    state
        .conn
        .progress_handler(
            100,
            Some(move || observed.fetch_add(100, std::sync::atomic::Ordering::Relaxed) > 5_000),
        )
        .unwrap();
    assert_eq!(
        retain_recent(&mut state, UNIX_EPOCH + Duration::from_secs(31 * 86_400)).unwrap(),
        1
    );
    state
        .conn
        .progress_handler(0, None::<fn() -> bool>)
        .unwrap();
    assert_eq!(
        state
            .conn
            .query_row("SELECT COUNT(*) FROM events", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        10_000
    );
}

#[test]
fn retention_cursor_seeks_past_protected_rows_with_identical_timestamps() {
    let mut state = fixture();
    let audit_payload = serde_json::to_string(&event(1, true).kind).unwrap();
    state
        .conn
        .execute(
            "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM n WHERE x < 10000)
         INSERT INTO events(schema_version, monotonic_ns, wall_clock_ns, kind, payload)
         SELECT 1, 0, 1, 'Diagnostic', ?1 FROM n;",
            [audit_payload],
        )
        .unwrap();
    state.diagnostic_cursor = Some((1, 9500));
    let instructions = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = instructions.clone();
    state
        .conn
        .progress_handler(
            100,
            Some(move || observed.fetch_add(100, std::sync::atomic::Ordering::Relaxed) > 5_000),
        )
        .unwrap();
    assert_eq!(
        retain_recent(&mut state, UNIX_EPOCH + Duration::from_secs(31 * 86_400)).unwrap(),
        0
    );
    state
        .conn
        .progress_handler(0, None::<fn() -> bool>)
        .unwrap();
    assert_eq!(
        state.diagnostic_cursor,
        Some((1, 9500 + diagnostic::SCAN_BATCH_SIZE as i64))
    );
}

fn manifest_event(ns: u64) -> Event {
    let mut manifest = event(ns, true);
    if let event_bus::EventKind::Diagnostic(diagnostic) = &mut manifest.kind {
        diagnostic.code = "escalation_review_manifest".into();
    }
    manifest
}

const DAY_NS: u64 = 86_400_000_000_000;

#[test]
fn review_manifest_audit_records_outlive_ordinary_diagnostics() {
    let mut state = fixture();
    let manifest = manifest_event(1);
    let decision = event(1, true);
    let ordinary = event(1, false);
    for event in [&manifest, &decision, &ordinary] {
        append(&mut state, event).unwrap();
    }
    // Past the 30 days of ordinary diagnostics, well inside the audit window.
    let now = UNIX_EPOCH + Duration::from_secs(31 * 86_400);
    assert_eq!(retain_recent(&mut state, now).unwrap(), 1);
    let remaining = event::list_all_ordered(&state.conn).unwrap();
    assert_eq!(remaining.len(), 2);
    for kept in [&manifest, &decision] {
        assert!(remaining.iter().any(|row| &row.event == kept));
    }
}

#[test]
fn audit_records_expire_after_ninety_days_and_ordinary_retention_is_unchanged() {
    let mut state = fixture();
    let now_day = 200;
    let at = |age_days: u64| (now_day - age_days) * DAY_NS;
    // Audit rows: a manifest with its continuation part and a decision, all of
    // one review (the part is a manifest-coded event), past and inside the window.
    let expired_audits = [
        manifest_event(at(91)),
        manifest_event(at(91) + 1),
        event(at(91), true),
    ];
    let kept_audits = [
        manifest_event(at(90)), // exactly 90 days old: the cutoff is exclusive
        manifest_event(at(89)),
        event(at(31), true),
    ];
    let expired_ordinary = event(at(31), false);
    let kept_ordinary = event(at(29), false);
    for event in expired_audits
        .iter()
        .chain(&kept_audits)
        .chain([&expired_ordinary, &kept_ordinary])
    {
        append(&mut state, event).unwrap();
    }
    let now = UNIX_EPOCH + Duration::from_secs(now_day * 86_400);

    assert_eq!(retain_recent(&mut state, now).unwrap(), 4);
    let remaining = event::list_all_ordered(&state.conn).unwrap();
    assert_eq!(remaining.len(), 4);
    for kept in kept_audits.iter().chain([&kept_ordinary]) {
        assert!(remaining.iter().any(|row| &row.event == kept));
    }
    // Nothing further expires on the next pass.
    assert_eq!(retain_recent(&mut state, now).unwrap(), 0);
}

#[test]
fn expired_audits_behind_a_full_scan_batch_are_reached() {
    let mut state = fixture();
    // More expired audits than one scan batch, then one inside the window.
    let total = diagnostic::SCAN_BATCH_SIZE + 6;
    for index in 0..total {
        append(&mut state, &manifest_event(1 + index as u64)).unwrap();
    }
    let protected = manifest_event(150 * DAY_NS);
    append(&mut state, &protected).unwrap();
    let now = UNIX_EPOCH + Duration::from_secs(200 * 86_400);

    let mut removed = 0;
    for _ in 0..4 {
        removed += retain_recent(&mut state, now).unwrap();
    }
    assert_eq!(removed, total as u64);
    let remaining = event::list_all_ordered(&state.conn).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].event, protected);
}

#[test]
fn observation_retention_follows_the_configured_provider_window() {
    let mut state = fixture();
    for (kind, tag) in [
        ("Fault", "SubscriberLagged"),
        ("Provider", "RequestCompleted"),
    ] {
        state
            .conn
            .execute(
                "INSERT INTO events (session_id, schema_version, monotonic_ns, wall_clock_ns, kind, payload, subkind) \
                 VALUES (NULL, 1, 1, 1000, ?1, ?2, ?3)",
                rusqlite::params![
                    kind,
                    format!(r#"{{"kind":"{kind}","payload":{{"kind":"{tag}","payload":{{}}}}}}"#),
                    tag
                ],
            )
            .unwrap();
    }
    let count = |state: &WriterState| -> i64 {
        state
            .conn
            .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .unwrap()
    };
    let now = std::time::SystemTime::now();

    state.config.provider_event_retention_days = 0;
    assert_eq!(
        super::super::retain_observation_events(&mut state, now).unwrap(),
        1
    );
    assert_eq!(count(&state), 1);

    state.config.provider_event_retention_days = 90;
    assert_eq!(
        super::super::retain_observation_events(&mut state, now).unwrap(),
        1
    );
    assert_eq!(count(&state), 0);
}
