//! The bridge end to end: bus events through the queue into a real database.

use super::*;
use event_bus::{
    ContextComposition, EventBus, FaultEvent, LifecycleEvent, MessageEvent, RunActivity,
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

// Given: two interleaved runs that stream reasoning and answer text before completing
// Then: only the accepted reasoning and answer reach storage, in arrival order
#[tokio::test(start_paused = true)]
async fn streamed_fragments_are_not_stored_but_the_accepted_texts_are() {
    let (_dir, storage, db) = fixture();
    let bus = Arc::new(EventBus::new(1024));
    let bridge = StorageBridge::new(storage.handle(), "session");
    let monitor = bridge.monitor();
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let task = spawn_test_bridge_until_shutdown(&bus, bridge, Duration::from_secs(3600), async {
        shutdown.await.unwrap();
    });

    for n in 0..50 {
        for run in ["run-a", "run-b"] {
            bus.emit(Event::new(MessageEvent::ReasoningDelta {
                run_id: Some(run.into()),
                delta: format!("{run} thought {n}\n"),
            }));
            bus.emit(Event::new(MessageEvent::MessageDelta {
                run_id: Some(run.into()),
                delta: format!("{run} answer {n} "),
            }));
        }
    }
    bus.emit(Event::new(MessageEvent::ReasoningDelta {
        run_id: None,
        delta: "unattributed".into(),
    }));
    let accepted: Vec<Event> = ["run-a", "run-b"]
        .into_iter()
        .flat_map(|run| {
            [
                Event::new(MessageEvent::ReasoningCompleted {
                    run_id: run.into(),
                    text: format!("{run} thought"),
                }),
                Event::new(MessageEvent::MessageCompleted {
                    run_id: run.into(),
                    text: format!("{run} answer"),
                }),
            ]
        })
        .collect();
    for event in &accepted {
        bus.emit(event.clone());
    }
    monitor
        .wait_for(|state| state.persisted_events == 4 && state.pending_events == 0)
        .await;

    let rows = db.events_all_ordered().unwrap();
    assert_eq!(
        rows.iter().map(|row| &row.event).collect::<Vec<_>>(),
        accepted.iter().collect::<Vec<_>>()
    );
    let snapshot = monitor.snapshot();
    assert_eq!(snapshot.skipped_reasoning_deltas, 101);
    assert_eq!(snapshot.skipped_message_deltas, 100);
    // Paused time cannot reveal that the last producer is gone; stop explicitly.
    stop.send(()).unwrap();
    task.await.unwrap();
}

// Given: the synchronous bridge used outside the bus task
// Then: it also leaves a streamed reasoning fragment unstored
#[test]
fn the_synchronous_bridge_does_not_store_a_reasoning_fragment() {
    let (_dir, storage, db) = fixture();
    let mut bridge = StorageBridge::new(storage.handle(), "session");
    let monitor = bridge.monitor();
    let fragment = Event::new(MessageEvent::ReasoningDelta {
        run_id: Some("run".into()),
        delta: "partial thought".into(),
    });
    bridge.handle_event(&fragment).unwrap();
    assert!(db.events_all_ordered().unwrap().is_empty());
    assert_eq!(monitor.snapshot().skipped_reasoning_deltas, 1);
    assert_eq!(monitor.snapshot().persisted_events, 0);
}

#[tokio::test(start_paused = true)]
async fn lag_faults_and_run_progress_are_counted_but_not_stored() {
    let (_dir, storage, db) = fixture();
    let bus = Arc::new(EventBus::new(1024));
    let bridge = StorageBridge::new(storage.handle(), "session");
    let monitor = bridge.monitor();
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let task = spawn_test_bridge_until_shutdown(&bus, bridge, Duration::from_secs(3600), async {
        shutdown.await.unwrap();
    });

    for skipped in [3, 5, 8] {
        bus.emit(Event::new(FaultEvent::SubscriberLagged {
            subscriber_id: 2,
            skipped,
        }));
    }
    for _ in 0..4 {
        bus.emit(Event::new(LifecycleEvent::RunProgress {
            compaction_operation_id: None,
            run_id: "run".into(),
            activity: RunActivity::Model,
            context: Some(ContextComposition::default()),
        }));
    }
    bus.emit(Event::new(event_bus::CompactionEvent::Progress {
        run_id: "run".into(),
        operation_id: "op".into(),
        mode: event_bus::CompactionMode::ModelSummary,
        attempt: 1,
        revision: 1,
        delta: "live only".into(),
    }));
    bus.emit(Event::new(event_bus::CompactionEvent::Aborted {
        run_id: "run".into(),
        operation_id: "op".into(),
    }));
    let marker = Event::new(LifecycleEvent::Started {
        session_id: "session".into(),
    });
    bus.emit(marker.clone());
    monitor.wait_for(|state| state.persisted_events == 1).await;

    // Everything before the marker was already handled, in arrival order.
    let rows = db.events_all_ordered().unwrap();
    assert_eq!(
        rows.iter().map(|row| &row.event).collect::<Vec<_>>(),
        [&marker]
    );
    let snapshot = monitor.snapshot();
    assert_eq!(snapshot.skipped_subscriber_lags, 3);
    assert_eq!(snapshot.lagged_events, 16);
    assert_eq!(snapshot.skipped_run_progress, 4);
    // Paused time cannot reveal that the last producer is gone; stop explicitly.
    stop.send(()).unwrap();
    task.await.unwrap();
}
