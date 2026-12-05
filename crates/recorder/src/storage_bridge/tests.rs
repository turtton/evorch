use super::*;
use event_bus::{LifecycleEvent, UsageEvent};
use std::time::{Duration, UNIX_EPOCH};
use storage::{Database, Storage, StorageConfig};

fn fixture() -> (test_socket_dir::SplitDir, Storage, Database) {
    let dir = test_socket_dir::SplitDir::new();
    let config = StorageConfig {
        db_path: dir.path().join("events.db"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let db = Database::open(&config).unwrap();
    (dir, storage, db)
}

fn usage_event(tokens: u64) -> Event {
    let mut event = Event::new(UsageEvent::Usage {
        provider: "provider".into(),
        model: "model".into(),
        input_tokens: tokens,
        output_tokens: 2,
        cache_read_tokens: 3,
        cache_write_tokens: 4,
    });
    event.meta.wall_clock = UNIX_EPOCH + Duration::from_secs(125);
    event
}

#[test]
fn usage_event_is_not_persisted_raw() {
    // Given: a real storage writer.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session");
    // When: usage reaches the bridge.
    let result = bridge.handle_event(&usage_event(10));
    // Then: raw usage is accepted but never persisted.
    assert!(result.is_ok(), "{result:?}");
    assert!(db.events_all_ordered().unwrap().is_empty());
}

#[test]
fn lifecycle_event_is_persisted() {
    // Given: a session lifecycle event.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session");
    let event = Event::new(LifecycleEvent::Started {
        session_id: "session".into(),
    });
    // When: it reaches the bridge.
    bridge.handle_event(&event).unwrap();
    // Then: the event remains available for replay.
    let events = db.events_all_ordered().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event, event);
}

#[test]
fn ledger_event_is_persisted() {
    // Given: a ledger event and a real storage writer.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session");
    let event = Event::new(event_bus::LedgerEvent::RunLedgerAppended {
        run_id: "run-1".into(),
        seq: 7,
        body: "entry".into(),
    });
    // When: the ledger event reaches the bridge.
    bridge.handle_event(&event).unwrap();
    // Then: the complete event is available for replay in its session.
    let events = db.events_all_ordered().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].session_id.as_deref(), Some("session"));
    assert_eq!(events[0].event, event);
}

#[test]
fn flush_usage_produces_metrics_bucket() {
    // Given: two observations in one minute.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session");
    bridge.handle_event(&usage_event(10)).unwrap();
    bridge.handle_event(&usage_event(20)).unwrap();
    // When: usage is flushed twice (the second flush must be empty).
    bridge.flush_usage();
    bridge.flush_usage();
    storage.handle().flush_usage_now().unwrap();
    // Then: one additive bucket, without duplicate accounting.
    let metrics = db.metrics_range(120, 180).unwrap();
    assert_eq!(metrics.len(), 1);
    assert_eq!(metrics[0].input_tokens, 30);
    assert_eq!(metrics[0].output_tokens, 4);
    assert_eq!(metrics[0].cache_read_tokens, 6);
    assert_eq!(metrics[0].cache_write_tokens, 8);
    assert_eq!(metrics[0].request_count, 2);
}

#[test]
fn live_shell_output_is_not_persisted() {
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session");
    bridge
        .handle_event(&Event::new(event_bus::ToolEvent::ShellJobOutput {
            job_uid: None,
            job_id: "job".into(),
            call_id: None,
            run_id: Some("run".into()),
            offset: 0,
            chunk: "line\n".into(),
            status: "running".into(),
            exit_code: None,
        }))
        .unwrap();
    assert!(db.events_all_ordered().unwrap().is_empty());
}

#[test]
fn composing_tool_call_drafts_and_retry_markers_are_not_persisted() {
    // Given: a tool call still being streamed, next to a durable text delta.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session");
    // When: both reach the bridge.
    bridge
        .handle_event(&Event::new(event_bus::MessageEvent::ToolCallDelta {
            run_id: Some("run".into()),
            index: 0,
            call_id: Some("call".into()),
            tool_name: Some("write".into()),
            arguments_delta: "{\"path\":".into(),
        }))
        .unwrap();
    bridge
        .handle_event(&Event::new(event_bus::MessageEvent::StreamRetried {
            run_id: Some("run".into()),
        }))
        .unwrap();
    bridge
        .handle_event(&Event::new(event_bus::MessageEvent::MessageCompleted {
            run_id: "run".into(),
            text: "done".into(),
        }))
        .unwrap();
    // Then: only the accepted response is stored.
    let stored = db.events_all_ordered().unwrap();
    assert_eq!(stored.len(), 1);
    assert!(matches!(
        stored[0].event.kind,
        event_bus::EventKind::Message(event_bus::MessageEvent::MessageCompleted { .. })
    ));
}

#[test]
fn the_user_image_delivery_record_is_kept_by_default_and_dropped_by_off() {
    use event_bus::{DiagnosticEvent, DiagnosticSeverity, event::diagnostic_codes};
    let record = |severity| {
        Event::new(DiagnosticEvent {
            source: "providers.claude_agent_sdk".into(),
            severity,
            code: diagnostic_codes::PROVIDER_USER_IMAGE_DELIVERY.into(),
            detail: "user input t1 (message u): #0 image/png 70 B -> image/png 70 B".into(),
            run_id: Some("run".into()),
            thread_id: None,
            call_id: None,
        })
    };
    for (policy, expected) in [
        (DiagnosticPersistence::Off, 0),
        (DiagnosticPersistence::Warnings, 2),
        (DiagnosticPersistence::All, 2),
    ] {
        let (_dir, storage, db) = fixture();
        let mut bridge =
            StorageBridge::new(storage.handle(), "session").with_diagnostic_persistence(policy);
        for severity in [DiagnosticSeverity::Info, DiagnosticSeverity::Warning] {
            bridge.handle_event(&record(severity)).unwrap();
        }
        // An ordinary Info diagnostic of the same source is still not kept by default.
        bridge
            .handle_event(&Event::new(DiagnosticEvent {
                source: "providers.claude_agent_sdk".into(),
                severity: DiagnosticSeverity::Info,
                code: diagnostic_codes::PROVIDER_UNAVAILABLE.into(),
                detail: "observation".into(),
                run_id: Some("run".into()),
                thread_id: None,
                call_id: None,
            }))
            .unwrap();
        let kept = db.events_all_ordered().unwrap();
        let delivery = kept
            .iter()
            .filter(|stored| matches!(&stored.event.kind, event_bus::EventKind::Diagnostic(d) if d.is_user_image_delivery()))
            .count();
        assert_eq!(delivery, expected, "{policy:?}");
        let other = kept.len() - delivery;
        assert_eq!(
            other,
            usize::from(policy == DiagnosticPersistence::All),
            "{policy:?}"
        );
    }
}

#[test]
fn diagnostics_policy_preserves_warnings_errors_and_sandbox_audit() {
    use event_bus::{DiagnosticEvent, DiagnosticSeverity};
    for (policy, expected) in [
        (DiagnosticPersistence::Off, 2),
        (DiagnosticPersistence::Warnings, 4),
        (DiagnosticPersistence::All, 5),
    ] {
        let (_dir, storage, db) = fixture();
        let mut bridge =
            StorageBridge::new(storage.handle(), "session").with_diagnostic_persistence(policy);
        for severity in [
            DiagnosticSeverity::Info,
            DiagnosticSeverity::Warning,
            DiagnosticSeverity::Error,
        ] {
            bridge
                .handle_event(&Event::new(DiagnosticEvent {
                    source: "test".into(),
                    severity,
                    code: "observation".into(),
                    detail: "detail".into(),
                    run_id: Some("run".into()),
                    thread_id: None,
                    call_id: None,
                }))
                .unwrap();
        }
        for code in ["escalation_review", "escalation_review_manifest"] {
            bridge
                .handle_event(&Event::new(DiagnosticEvent {
                    source: "sandbox".into(),
                    severity: DiagnosticSeverity::Info,
                    code: code.into(),
                    detail: "audit".into(),
                    run_id: Some("run".into()),
                    thread_id: None,
                    call_id: None,
                }))
                .unwrap();
        }
        assert_eq!(db.events_all_ordered().unwrap().len(), expected);
        assert_eq!(
            bridge.monitor().snapshot().skipped_diagnostics,
            (5 - expected) as u64
        );
    }
}

#[test]
fn metrics_can_be_disabled_without_disabling_conversation_persistence() {
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session").with_metrics_enabled(false);
    bridge.handle_event(&usage_event(10)).unwrap();
    bridge.flush_usage();
    let lifecycle = Event::new(LifecycleEvent::Started {
        session_id: "session".into(),
    });
    bridge.handle_event(&lifecycle).unwrap();
    assert!(db.metrics_range(120, 180).unwrap().is_empty());
    assert_eq!(db.events_all_ordered().unwrap()[0].event, lifecycle);
}

#[tokio::test(start_paused = true)]
async fn a_single_reasoning_fragment_flushes_on_deadline_and_shutdown_drains_the_tail() {
    let (_dir, storage, db) = fixture();
    let bus = Arc::new(EventBus::new(32));
    let bridge = StorageBridge::new(storage.handle(), "session");
    let monitor = bridge.monitor();
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let task = spawn_test_bridge_until_shutdown(&bus, bridge, Duration::from_secs(3600), async {
        shutdown.await.unwrap();
    });

    let event = Event::new(event_bus::MessageEvent::ReasoningDelta {
        run_id: Some("run".into()),
        delta: "deadline".into(),
    });
    bus.emit(event.clone());
    monitor.wait_for(|state| state.pending_events == 1).await;
    assert_eq!(monitor.snapshot().persisted_events, 0);
    tokio::time::advance(coalescing::MAX_COALESCE_AGE).await;
    monitor.wait_for(|state| state.persisted_events == 1).await;
    assert_eq!(db.events_all_ordered().unwrap()[0].event, event);
    bus.emit(Event::new(event_bus::MessageEvent::ReasoningDelta {
        run_id: Some("run".into()),
        delta: "tail".into(),
    }));
    // The blocking SQLite worker keeps the paused runtime from automatically
    // advancing timers. Signal shutdown explicitly rather than waiting for a
    // future tick to discover that the last producer was dropped.
    stop.send(()).unwrap();
    task.await.unwrap();
    let events = db.events_all_ordered().unwrap();
    assert_eq!(events.len(), 2);
    assert!(matches!(&events[1].event.kind,
        EventKind::Message(event_bus::MessageEvent::ReasoningDelta { delta, .. }) if delta == "tail"));
    assert_eq!(monitor.snapshot().pending_events, 0);
    assert_eq!(monitor.snapshot().oldest_pending_age, Duration::ZERO);
}

#[tokio::test]
async fn filtering_affects_only_durable_rows_and_leaves_live_observations_intact() {
    use event_bus::{DiagnosticEvent, DiagnosticSeverity};
    let (_dir, storage, db) = fixture();
    let bus = Arc::new(EventBus::new(256));
    let mut live = bus.subscribe();
    let bridge = StorageBridge::new(storage.handle(), "session").with_metrics_enabled(false);
    let monitor = bridge.monitor();
    let task = spawn_test_bridge(&bus, bridge, Duration::from_millis(10));

    let info = Event::new(DiagnosticEvent {
        source: "test".into(),
        severity: DiagnosticSeverity::Info,
        code: "observation".into(),
        detail: "detail".into(),
        run_id: None,
        thread_id: None,
        call_id: None,
    });
    for event in [info, usage_event(10)] {
        bus.emit(event.clone());
        assert_eq!(live.recv().await.unwrap(), event);
    }
    drop(bus);
    task.await.unwrap();
    assert!(db.events_all_ordered().unwrap().is_empty());
    assert!(db.metrics_range(120, 180).unwrap().is_empty());
    let snapshot = monitor.snapshot();
    assert_eq!(snapshot.skipped_diagnostics, 1);
    assert_eq!(snapshot.peak_pending_events, 0);
    assert_eq!(snapshot.persisted_events, 0);
}

#[test]
fn a_closed_writer_spools_one_halt_per_episode() {
    // Given: a bridge spooling halts, whose storage writer has shut down.
    let (dir, storage, _db) = fixture();
    let spool = dir.path().join("crash-spool");
    let mut bridge =
        StorageBridge::new(storage.handle(), "session").with_fault_spool(spool.clone());
    drop(storage);
    let event = || {
        Event::new(LifecycleEvent::Started {
            session_id: "session".into(),
        })
    };
    // When: several events are refused in a row.
    for _ in 0..3 {
        assert!(matches!(
            bridge.handle_event(&event()),
            Err(StorageError::WriterClosed)
        ));
    }
    // Then: one spooled StorageWriterHalted fault, ingestible on the next start.
    let spooled = runtime::self_improvement::read_crash_spool(&spool);
    assert_eq!(spooled.len(), 1);
    assert_eq!(spooled[0].code.as_deref(), Some("StorageWriterHalted"));
    assert_eq!(
        spooled[0].location.as_deref(),
        Some("storage:writer_closed")
    );
    assert!(
        spooled[0].message.starts_with("event writes halted:"),
        "{}",
        spooled[0].message
    );
}

fn auto_fix_changed(reason: event_bus::PullRequestAutoFixChange) -> Event {
    Event::new(event_bus::PullRequestEvent::AutoFixChanged {
        thread_id: "thread".into(),
        link_revision: 1,
        transition_seq: 1,
        pull_request: event_bus::PullRequestRef {
            provider: "github".into(),
            host: "github.com".into(),
            repository: "turtton/evorch".into(),
            number: 12,
        },
        reason,
    })
}

#[test]
fn a_change_of_this_process_s_auto_fix_setting_is_not_persisted_but_a_policy_change_is() {
    // Given: a change of the global switch next to a person's policy change.
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session");
    let setting = auto_fix_changed(event_bus::PullRequestAutoFixChange::Settings);
    let policy = auto_fix_changed(event_bus::PullRequestAutoFixChange::Policy);
    // When: both reach the bridge.
    bridge.handle_event(&setting).unwrap();
    bridge.handle_event(&policy).unwrap();
    // Then: only the policy change reaches the event log, which other processes follow.
    let stored = db.events_all_ordered().unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].event, policy);
}
