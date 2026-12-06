use super::*;
use event_bus::{
    DiagnosticEvent, DiagnosticSeverity, Event, MessageEvent, PersistenceStage, ToolEvent,
    event::diagnostic_codes,
};
use std::sync::atomic::{AtomicBool, Ordering};
use storage::{Database, StorageConfig, StorageError};

// These tests exercise explicit flush/shutdown, so keep deltas queued until
// those boundaries rather than allowing the unrelated deadline to race them.
fn shutdown_only_bridge(handle: StorageHandle) -> StorageBridge {
    let mut bridge = StorageBridge::new(handle, "session");
    bridge.automatic_flush_enabled = false;
    bridge
}

fn fixture() -> (test_socket_dir::SplitDir, Storage, Database) {
    let dir = test_socket_dir::SplitDir::new();
    let config = StorageConfig {
        db_path: dir.path().join("shutdown.db"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let db = Database::open(&config).unwrap();
    (dir, storage, db)
}

fn reasoning(text: &str) -> Event {
    Event::new(MessageEvent::ReasoningCompleted {
        run_id: "run".into(),
        text: text.into(),
    })
}

#[test]
fn owned_shutdown_drains_accepted_events_with_a_continuously_live_producer() {
    let (_dir, storage, db) = fixture();
    let handle = storage.handle();
    let bus = Arc::new(EventBus::new(256));
    let owner = OwnedStorageBridge::spawn(
        bus.clone(),
        storage,
        shutdown_only_bridge,
        Duration::from_secs(60),
    )
    .unwrap();
    let monitor = owner.monitor();
    // The writer is held, so the first event stays accepted-but-unwritten until shutdown
    // drains it, and the producer below starts only after the bridge has taken that event
    // (the bus keeps 256 slots, so a faster producer could otherwise overwrite it unseen).
    let (entered, entered_rx) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    handle.pause_writer_for_test(entered, released).unwrap();
    entered_rx.recv().unwrap();
    let event = reasoning("accepted before application close");
    assert_eq!(bus.emit(event.clone()), 1);
    monitor.wait_for_blocking(|state| state.pending_events >= 1);
    assert_eq!(monitor.snapshot().persisted_events, 0);
    let running = Arc::new(AtomicBool::new(true));
    let emit = running.clone();
    let producer_bus = bus.clone();
    let producer = std::thread::spawn(move || {
        while emit.load(Ordering::Relaxed) {
            producer_bus.emit(Event::new(DiagnosticEvent {
                source: "test".into(),
                severity: DiagnosticSeverity::Info,
                code: "observation".into(),
                detail: "a live observation the default policy does not store".into(),
                run_id: None,
                thread_id: None,
                call_id: None,
            }));
            // Keep a producer alive until the subscriber explicitly closes.
            if producer_bus.receiver_count() == 0 {
                break;
            }
            std::thread::yield_now();
        }
    });
    let (closed, completion) = std::sync::mpsc::channel();
    let closer = std::thread::spawn(move || {
        drop(owner);
        let _ = closed.send(());
    });
    release.send(()).unwrap();
    let result = completion.recv();
    running.store(false, Ordering::Relaxed);
    producer.join().unwrap();
    result.expect("live producer must not prevent bounded shutdown");
    closer.join().unwrap();
    let stored = db.events_all_ordered().unwrap();
    // Info diagnostics are skipped and lag faults are not persisted, so only the
    // accepted reasoning remains, exactly once.
    let events: Vec<_> = stored.iter().map(|row| &row.event).collect();
    assert_eq!(events, [&event]);
    assert_eq!(monitor.snapshot().pending_events, 0);
    assert_eq!(monitor.snapshot().failed_events, 0);
    // Producers can still emit, but events after closure are outside its snapshot.
    assert_eq!(bus.emit(reasoning("after close")), 0);
    assert_eq!(db.events_all_ordered().unwrap(), stored);
}

#[test]
fn startup_error_drops_guard_and_persists_its_snapshot_before_storage_closes() {
    fn fail_after_start(
        bus: Arc<EventBus>,
        storage: Storage,
        event: Event,
    ) -> Result<(), &'static str> {
        let _owner = OwnedStorageBridge::spawn(
            bus.clone(),
            storage,
            shutdown_only_bridge,
            Duration::from_secs(60),
        )
        .unwrap();
        bus.emit(event);
        Err("later startup failure")
    }
    let (_dir, storage, db) = fixture();
    let bus = Arc::new(EventBus::new(32));
    let event = reasoning("startup tail");
    assert_eq!(
        fail_after_start(bus.clone(), storage, event.clone()),
        Err("later startup failure")
    );
    let stored = db.events_all_ordered().unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].event, event);
    assert_eq!(bus.receiver_count(), 0);
}

#[test]
fn explicit_shutdown_is_idempotent_and_leaves_the_writer_available_until_drop() {
    let (_dir, storage, db) = fixture();
    let bus = Arc::new(EventBus::new(32));
    let mut owner = OwnedStorageBridge::spawn(
        bus.clone(),
        storage,
        shutdown_only_bridge,
        Duration::from_secs(60),
    )
    .unwrap();
    bus.emit(reasoning("tail"));
    owner.shutdown();
    owner.shutdown();
    owner.handle().flush_usage_now().unwrap();
    assert_eq!(db.events_all_ordered().unwrap().len(), 1);
    assert_eq!(bus.receiver_count(), 0);
}

#[test]
fn flush_acknowledges_durable_rows_without_stopping_the_subscriber() {
    let (_dir, storage, db) = fixture();
    let bus = Arc::new(EventBus::new(32));
    let mut owner = OwnedStorageBridge::spawn(
        bus.clone(),
        storage,
        shutdown_only_bridge,
        Duration::from_secs(60),
    )
    .unwrap();
    let before = reasoning("before barrier");
    bus.emit(before.clone());
    owner.flush().unwrap();
    assert_eq!(db.events_all_ordered().unwrap()[0].event, before);
    assert_eq!(owner.monitor().snapshot().pending_events, 0);
    assert_eq!(bus.receiver_count(), 1);
    let after = reasoning("after barrier");
    bus.emit(after.clone());
    owner.shutdown();
    let rows = db.events_all_ordered().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].event, after);
    assert_eq!(
        owner.flush().unwrap_err().kind(),
        std::io::ErrorKind::BrokenPipe
    );
}

#[test]
fn flush_barrier_reports_a_rejected_write_instead_of_acknowledging_success() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::open(StorageConfig {
        db_path: dir.path().join("rejected.db"),
        hard_limits: storage::HardLimits {
            max_event_bytes: 0,
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let bus = Arc::new(EventBus::new(32));
    let mut owner = OwnedStorageBridge::spawn(
        bus.clone(),
        storage,
        shutdown_only_bridge,
        Duration::from_secs(60),
    )
    .unwrap();
    bus.emit(reasoning("rejected"));
    let error = owner.flush().unwrap_err();
    assert!(error.to_string().contains("EventSize"), "{error}");
    assert_eq!(owner.monitor().snapshot().failed_events, 1);
    // Failures are reported once per barrier interval, while the bridge stays usable.
    owner.flush().unwrap();
}

#[test]
fn a_checked_shutdown_reports_a_tail_write_that_failed_after_the_last_flush() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::open(StorageConfig {
        db_path: dir.path().join("tail-rejected.db"),
        hard_limits: storage::HardLimits {
            max_event_bytes: 0,
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let bus = Arc::new(EventBus::new(32));
    let mut owner = OwnedStorageBridge::spawn(
        bus.clone(),
        storage,
        shutdown_only_bridge,
        Duration::from_secs(60),
    )
    .unwrap();
    owner.flush().unwrap();
    bus.emit(reasoning("rejected tail"));

    let error = owner.try_shutdown().unwrap_err();

    assert!(error.to_string().contains("EventSize"), "{error}");
    assert_eq!(owner.monitor().snapshot().failed_events, 1);
    // An unchecked cleanup cannot erase a failed checked join on a later call.
    owner.shutdown();
    assert_eq!(
        owner.try_shutdown().unwrap_err().to_string(),
        error.to_string()
    );
}

#[test]
fn a_checked_shutdown_reports_a_clean_join_once_the_tail_is_written() {
    let (_dir, storage, db) = fixture();
    let bus = Arc::new(EventBus::new(32));
    let mut owner = OwnedStorageBridge::spawn(
        bus.clone(),
        storage,
        shutdown_only_bridge,
        Duration::from_secs(60),
    )
    .unwrap();
    bus.emit(reasoning("tail"));

    owner.try_shutdown().unwrap();
    owner.try_shutdown().unwrap();

    assert_eq!(db.events_all_ordered().unwrap().len(), 1);
    assert_eq!(bus.receiver_count(), 0);
}

const OVERSIZE_BODY: &str = "not part of the rejection receipt:";

fn oversized_tool() -> Event {
    Event::new(ToolEvent::ToolStarted {
        tool_name: "read".into(),
        call_id: "oversize".into(),
        input: Some(
            serde_json::json!({"path": format!("{OVERSIZE_BODY}{}", "x".repeat(300 * 1024))}),
        ),
        run_id: Some("界".repeat(64)),
        parent_call_id: None,
    })
}

fn oversized_audit() -> Event {
    Event::new(DiagnosticEvent {
        source: "sandbox".into(),
        severity: DiagnosticSeverity::Info,
        code: diagnostic_codes::ESCALATION_REVIEW_MANIFEST.into(),
        detail: format!("{OVERSIZE_BODY}{}", "a".repeat(320 * 1024)),
        run_id: None,
        thread_id: None,
        call_id: None,
    })
}

fn size_error(event: &Event) -> String {
    storage::StorageError::LimitExceeded {
        limit: storage::LimitKind::EventSize,
        actual: serde_json::to_vec(&event.kind).unwrap().len() as u64,
        max: storage::HardLimits::default().max_event_bytes,
    }
    .to_string()
}

fn start_owner(bus: &Arc<EventBus>, storage: Storage) -> OwnedStorageBridge {
    OwnedStorageBridge::spawn(
        bus.clone(),
        storage,
        shutdown_only_bridge,
        Duration::from_secs(60),
    )
    .unwrap()
}

const REJECTED_RUN: &str = "rejected-event-run";
const REJECTED_THREAD: &str = "rejected-event-thread";
const REJECTED_CALL: &str = "rejected-event-call";
const REJECTED_BODY: &str = "rejected-event-body";

fn synthetic_credential() -> String {
    ["AK", "IA", &"Q".repeat(16)].concat()
}

fn secret_diagnostic() -> Event {
    Event::new(DiagnosticEvent {
        source: "test".into(),
        severity: DiagnosticSeverity::Warning,
        code: "secret-observation".into(),
        detail: format!("{REJECTED_BODY}: {}", synthetic_credential()),
        run_id: Some(REJECTED_RUN.into()),
        thread_id: Some(REJECTED_THREAD.into()),
        call_id: Some(REJECTED_CALL.into()),
    })
}

fn secret_error() -> StorageError {
    StorageError::SecretDetected {
        entity: "event",
        field: "Diagnostic.payload",
        rule: secret_guard::SecretRule::ApiKeyShape("aws-access-key-id"),
    }
}

#[test]
fn non_audit_secret_rejection_is_failed_not_stored_and_has_safe_evidence() {
    let (_dir, storage, db) = fixture();
    let bus = Arc::new(EventBus::new(32));
    let rejected = secret_diagnostic();
    let accepted = reasoning("following event");
    let (send, receive) = std::sync::mpsc::channel();
    let (rejected_kind, accepted_kind) = (rejected.kind.clone(), accepted.kind.clone());
    assert!(
        bus.persistence_notifications()
            .install(Arc::new(move |event, stage| {
                if stage != PersistenceStage::Published {
                    let _ = send.send((
                        event.kind == rejected_kind,
                        event.kind == accepted_kind,
                        stage,
                    ));
                }
            }))
    );
    let mut owner = start_owner(&bus, storage);
    bus.emit(rejected);
    bus.emit(accepted.clone());

    let report = owner.flush_report().unwrap();
    assert_eq!(report.rejected_secret(), 1);
    assert!(report.fatal_error().is_none());
    let sample = report.first_secret().unwrap();
    assert_eq!((sample.kind, sample.subkind), ("Diagnostic", ""));
    assert_eq!(sample.field, "Diagnostic.payload");
    assert_eq!(
        sample.rule,
        secret_guard::SecretRule::ApiKeyShape("aws-access-key-id")
    );
    let warning = sample.bridge_warning();
    assert!(warning.contains("kind=Diagnostic subkind= field=Diagnostic.payload"));
    assert!(warning.contains("field=Diagnostic.payload rule=aws-access-key-id"));
    let strict_error = report.clone().into_strict_result().unwrap_err().to_string();
    assert!(strict_error == secret_error().to_string());
    for evidence in [format!("{report:?}"), warning, strict_error] {
        for forbidden in [
            REJECTED_RUN,
            REJECTED_THREAD,
            REJECTED_CALL,
            REJECTED_BODY,
            synthetic_credential().as_str(),
        ] {
            assert!(!evidence.contains(forbidden), "unsafe rejection evidence");
        }
    }
    assert_eq!(owner.monitor().snapshot().failed_events, 1);
    let rows = db.events_all_ordered().unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].event == accepted);
    assert_eq!(
        receive.try_iter().collect::<Vec<_>>(),
        [
            (true, false, PersistenceStage::Failed),
            (false, true, PersistenceStage::Committed),
        ]
    );
    owner.try_shutdown().unwrap();
}

#[test]
fn mixed_secret_oversize_and_fatal_failures_preserve_strict_fifo_order() {
    let (_dir, storage, _) = fixture();
    let bus = Arc::new(EventBus::new(32));
    let mut owner = start_owner(&bus, storage);
    let secret = secret_diagnostic();
    let oversize = oversized_tool();
    let audit = oversized_audit();
    let fatal = size_error(&audit);
    let cases = [
        ([&secret, &oversize, &audit], secret_error().to_string()),
        ([&oversize, &audit, &secret], size_error(&oversize)),
        ([&audit, &secret, &oversize], fatal.clone()),
    ];
    for (events, expected) in cases {
        for event in events {
            bus.emit(event.clone());
        }
        let report = owner.flush_report().unwrap();
        assert_eq!(report.rejected_secret(), 1);
        assert_eq!(report.rejected_oversize(), 1);
        assert!(report.fatal_error() == Some(fatal.as_str()));
        assert!(report.into_strict_result().unwrap_err().to_string() == expected);
    }
    owner.try_shutdown().unwrap();
}

#[test]
fn strict_flush_and_repeated_shutdown_reject_secret_in_their_own_intervals() {
    let (_dir, storage, _) = fixture();
    let bus = Arc::new(EventBus::new(32));
    let mut owner = start_owner(&bus, storage);
    let expected = secret_error().to_string();
    bus.emit(secret_diagnostic());
    assert!(owner.flush().unwrap_err().to_string() == expected);
    owner.flush().unwrap();

    bus.emit(secret_diagnostic());
    bus.emit(secret_diagnostic());
    let tail = owner.shutdown_report().unwrap();
    assert_eq!(tail.rejected_secret(), 2);
    assert_eq!(tail.rejected_oversize(), 0);
    assert!(tail.fatal_error().is_none());
    assert!(owner.try_shutdown().unwrap_err().to_string() == expected);
    assert!(owner.try_shutdown().unwrap_err().to_string() == expected);
}

#[test]
fn oversized_non_audit_is_failed_not_stored_and_does_not_block_the_next_event() {
    let (_dir, storage, db) = fixture();
    let bus = Arc::new(EventBus::new(32));
    let rejected = oversized_tool();
    let accepted = reasoning("following event");
    let (send, receive) = std::sync::mpsc::channel();
    let (rejected_kind, accepted_kind) = (rejected.kind.clone(), accepted.kind.clone());
    assert!(
        bus.persistence_notifications()
            .install(Arc::new(move |event, stage| {
                if stage != PersistenceStage::Published {
                    let _ = send.send((
                        event.kind == rejected_kind,
                        event.kind == accepted_kind,
                        stage,
                    ));
                }
            }))
    );
    let mut owner = start_owner(&bus, storage);
    bus.emit(rejected.clone());
    bus.emit(accepted.clone());

    let report = owner.flush_report().unwrap();
    assert_eq!(report.rejected_oversize(), 1);
    assert_eq!(report.fatal_error(), None);
    let sample = report.first_oversize().unwrap();
    assert_eq!((sample.kind, sample.subkind), ("Tool", "ToolStarted"));
    assert_eq!(sample.run_id.as_deref(), Some("界".repeat(21).as_str()));
    assert_eq!(sample.max, storage::HardLimits::default().max_event_bytes);
    assert!(sample.actual > sample.max);
    assert!(!format!("{report:?}").contains(OVERSIZE_BODY));
    assert_eq!(
        report.into_strict_result().unwrap_err().to_string(),
        size_error(&rejected)
    );
    assert_eq!(owner.monitor().snapshot().failed_events, 1);
    let rows = db.events_all_ordered().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].event, accepted);
    assert_eq!(
        receive.try_iter().collect::<Vec<_>>(),
        [
            (true, false, PersistenceStage::Failed),
            (false, true, PersistenceStage::Committed),
        ]
    );
    owner.try_shutdown().unwrap();
}

#[test]
fn oversized_escalation_audit_is_a_fatal_append_failure() {
    let (_dir, storage, db) = fixture();
    let bus = Arc::new(EventBus::new(32));
    let mut owner = start_owner(&bus, storage);
    let audit = oversized_audit();
    let expected = size_error(&audit);
    bus.emit(audit);

    let report = owner.flush_report().unwrap();
    assert_eq!(report.rejected_oversize(), 0);
    assert!(report.first_oversize().is_none());
    assert_eq!(report.fatal_error(), Some(expected.as_str()));
    assert_eq!(owner.monitor().snapshot().failed_events, 1);
    assert!(db.events_all_ordered().unwrap().is_empty());
    owner.try_shutdown().unwrap();
}

#[test]
fn mixed_barrier_failures_keep_the_first_fatal_and_preserve_strict_fifo_order() {
    let (_dir, storage, _) = fixture();
    let bus = Arc::new(EventBus::new(32));
    let mut owner = start_owner(&bus, storage);
    let non_audit = oversized_tool();
    let audit = oversized_audit();
    let fatal = size_error(&audit);
    for (first, second) in [(&non_audit, &audit), (&audit, &non_audit)] {
        bus.emit(first.clone());
        bus.emit(second.clone());
        let report = owner.flush_report().unwrap();
        assert_eq!(report.rejected_oversize(), 1);
        assert_eq!(report.fatal_error(), Some(fatal.as_str()));
        assert_eq!(
            report.into_strict_result().unwrap_err().to_string(),
            size_error(first)
        );
    }
    owner.try_shutdown().unwrap();
}

#[test]
fn shutdown_tail_reports_a_fatal_failure_after_a_non_audit_oversize_barrier() {
    let (_dir, storage, _) = fixture();
    let bus = Arc::new(EventBus::new(32));
    let mut owner = start_owner(&bus, storage);
    let audit = oversized_audit();
    let fatal = size_error(&audit);
    bus.emit(oversized_tool());
    let first = owner.flush_report().unwrap();
    assert_eq!(first.rejected_oversize(), 1);
    assert_eq!(first.fatal_error(), None);
    bus.emit(audit);

    let tail = owner.shutdown_report().unwrap();
    assert_eq!(tail.rejected_oversize(), 0);
    assert_eq!(tail.fatal_error(), Some(fatal.as_str()));
    assert_eq!(owner.try_shutdown().unwrap_err().to_string(), fatal);
}
