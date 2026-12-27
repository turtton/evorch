use super::*;
use std::time::UNIX_EPOCH;
use storage::{Database, Storage, StorageConfig};

#[test]
fn synchronous_bridge_also_preserves_oversized_completed_text() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("sync-parts.db"),
        hard_limits: storage::HardLimits {
            max_event_bytes: 200,
            ..Default::default()
        },
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let mut bridge = StorageBridge::new(storage.handle(), "session");
    let event = Event::new(event_bus::MessageEvent::MessageCompleted {
        run_id: "r".into(),
        text: "あ\"\\\n".repeat(300),
    });
    bridge.handle_event(&event).unwrap();
    storage.close();
    let db = Database::open(&config).unwrap();
    let mut assembler = event_bus::MessagePartAssembler::new();
    let mut completions = Vec::new();
    let rows = db.events_all_ordered().unwrap();
    assert!(rows.len() > 1);
    for row in &rows {
        assert!(serde_json::to_vec(&row.event.kind).unwrap().len() <= 200);
        if let Some(done) = assembler.accept(&row.event) {
            completions.push(done.into_owned());
        }
    }
    assert_eq!(completions, [event]);
}

// Given: accepted reasoning observations whose single text is larger than a stored row
// Then: each is split into rows within the cap that lose no text
#[tokio::test]
async fn oversized_unicode_and_escaped_observations_respect_every_row_cap() {
    const ROW_CAP: u64 = 64 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("single-observation.db"),
        hard_limits: storage::HardLimits {
            max_event_bytes: ROW_CAP,
            ..Default::default()
        },
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let db = Database::open(&config).unwrap();
    let bus = Arc::new(EventBus::new(32));
    let bridge = StorageBridge::new(storage.handle(), "session");
    let monitor = bridge.monitor();
    let task = spawn_test_bridge(&bus, bridge, Duration::from_secs(3600));
    let expected = ["あ".repeat(30_000), "\"\\\n\u{1}🦀".repeat(12_000)];
    for (run, text) in ["a", "b"].into_iter().zip(&expected) {
        bus.emit(Event::new(event_bus::MessageEvent::ReasoningCompleted {
            run_id: run.to_owned(),
            text: text.clone(),
        }));
    }
    drop(bus);
    task.await.unwrap();
    let mut actual = [String::new(), String::new()];
    let mut counts = [0, 0];
    for row in db.events_all_ordered().unwrap() {
        assert!(serde_json::to_vec(&row.event.kind).unwrap().len() as u64 <= ROW_CAP);
        let EventKind::Message(event_bus::MessageEvent::ReasoningCompleted { run_id, text }) =
            row.event.kind
        else {
            panic!("expected a reasoning observation")
        };
        let index = usize::from(run_id == "b");
        actual[index].push_str(&text);
        counts[index] += 1;
    }
    assert_eq!(actual, expected);
    assert!(counts.into_iter().all(|count| count > 1));
    assert_eq!(monitor.snapshot().failed_events, 0);
}

#[tokio::test]
async fn oversized_secret_text_is_rejected_whole_instead_of_hidden_by_splitting() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("guard.db"),
        hard_limits: storage::HardLimits {
            max_event_bytes: 200,
            ..Default::default()
        },
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let db = Database::open(&config).unwrap();
    let bus = Arc::new(EventBus::new(32));
    let bridge = StorageBridge::new(storage.handle(), "session");
    let monitor = bridge.monitor();
    let task = spawn_test_bridge(&bus, bridge, Duration::from_secs(3600));
    // Construct a synthetic shape without logging its value in diagnostics.
    let fixture = ["sk", "-", &"a".repeat(80)].concat();
    assert!(
        secret_guard::SecretRedactor::from_env()
            .detect(&fixture)
            .is_some()
    );
    let text = format!("{}{}{}", " ".repeat(90), fixture, " ".repeat(100));
    bus.emit(Event::new(event_bus::MessageEvent::ReasoningCompleted {
        run_id: "r".into(),
        text: text.clone(),
    }));
    bus.emit(Event::new(event_bus::MessageEvent::MessageCompleted {
        run_id: "r".into(),
        text,
    }));
    drop(bus);
    task.await.unwrap();
    assert!(db.events_all_ordered().unwrap().is_empty());
    assert_eq!(monitor.snapshot().failed_events, 2);
    assert_eq!(monitor.snapshot().persisted_events, 0);
}

const DISPLAY_ROW_CAP: u64 = 4096;

fn presented(run: &str, text: String) -> Event {
    Event::new(event_bus::MessageEvent::InputPresented {
        run_id: run.into(),
        source: event_bus::PresentedInput {
            kind: event_bus::PresentedInputKind::Send,
            topic: None,
            summary: Some("summary".into()),
            sender_run_id: Some("run-sender".into()),
            sender_thread_id: None,
            lane_id: None,
            item_id: Some("msg-1".into()),
            truncated_from_bytes: None,
        },
        text,
    })
}

fn stored_len(kind: &EventKind) -> u64 {
    serde_json::to_vec(kind).unwrap().len() as u64
}

fn capped_config(dir: &tempfile::TempDir, max_event_bytes: u64) -> StorageConfig {
    StorageConfig {
        db_path: dir.path().join("display.db"),
        hard_limits: storage::HardLimits {
            max_event_bytes,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// The stored text and the size it was shortened from.
fn display_row(kind: &EventKind) -> (&str, Option<u64>) {
    let EventKind::Message(event_bus::MessageEvent::InputPresented { source, text, .. }) = kind
    else {
        panic!("expected a presented input")
    };
    (text, source.truncated_from_bytes)
}

// Given: display copies at the row limit, one byte over it, and cut inside multibyte and escaped
//        text
// Then: only a copy over the limit is shortened, to the longest prefix the row holds, and records
//       the full size; the size that counts is the stored kind's, not the whole event's
#[tokio::test]
async fn an_oversized_display_copy_is_shortened_to_the_stored_row_limit() {
    let dir = tempfile::tempdir().unwrap();
    let config = capped_config(&dir, DISPLAY_ROW_CAP);
    let storage = Storage::open(config.clone()).unwrap();
    let db = Database::open(&config).unwrap();
    let bus = Arc::new(EventBus::new(32));
    let bridge = StorageBridge::new(storage.handle(), "session");
    let monitor = bridge.monitor();
    let task = spawn_test_bridge(&bus, bridge, Duration::from_secs(3600));

    let room = (DISPLAY_ROW_CAP - stored_len(&presented("exact", String::new()).kind)) as usize;
    let exact = presented("exact", "a".repeat(room));
    assert_eq!(stored_len(&exact.kind), DISPLAY_ROW_CAP);
    // The whole event is over the limit while its kind is within it.
    assert!(serde_json::to_vec(&exact).unwrap().len() as u64 > DISPLAY_ROW_CAP);
    let over = presented("over1", "a".repeat(room + 1));
    assert_eq!(stored_len(&over.kind), DISPLAY_ROW_CAP + 1);
    let texts = [
        "a".repeat(room + 1),
        "あ🦀".repeat(2000),
        "\"\\\n\u{1}é".repeat(2000),
    ];
    bus.emit(exact.clone());
    bus.emit(over);
    bus.emit(presented("multi", texts[1].clone()));
    bus.emit(presented("escap", texts[2].clone()));
    drop(bus);
    task.await.unwrap();

    let rows = db.events_all_ordered().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows[0].event.kind, exact.kind,
        "a fitting copy is unchanged"
    );
    for (row, full) in rows[1..].iter().zip(&texts) {
        assert!(stored_len(&row.event.kind) <= DISPLAY_ROW_CAP);
        let (text, from) = display_row(&row.event.kind);
        assert_eq!(from, Some(full.len() as u64));
        assert!(full.starts_with(text));
        let next = full[text.len()..].chars().next().unwrap();
        let grown = format!("{text}{next}");
        let mut kind = row.event.kind.clone();
        let EventKind::Message(event_bus::MessageEvent::InputPresented { text, .. }) = &mut kind
        else {
            panic!("expected a presented input")
        };
        *text = grown;
        assert!(
            stored_len(&kind) > DISPLAY_ROW_CAP,
            "one more would not fit"
        );
    }
    assert_eq!(monitor.snapshot().failed_events, 0);
}

// Given: an oversized display copy with a secret past the cut, and a limit no copy fits
// Then: neither is shortened: storage refuses the whole event as it does any other
#[test]
fn a_display_copy_that_cannot_be_shortened_safely_is_refused_whole() {
    let dir = tempfile::tempdir().unwrap();
    let config = capped_config(&dir, DISPLAY_ROW_CAP);
    let storage = Storage::open(config.clone()).unwrap();
    let mut bridge = StorageBridge::new(storage.handle(), "session");
    // Built here so no token-shaped literal is in the source.
    let secret = ["sk", "-", &"a".repeat(80)].concat();
    let text = format!("{} {secret}", " word".repeat(2000));
    let error = bridge.handle_event(&presented("secret", text)).unwrap_err();
    assert!(
        matches!(error, storage::StorageError::SecretDetected { .. }),
        "{error}"
    );
    storage.close();
    assert!(
        Database::open(&config)
            .unwrap()
            .events_all_ordered()
            .unwrap()
            .is_empty()
    );

    let dir = tempfile::tempdir().unwrap();
    let config = capped_config(&dir, 64);
    let storage = Storage::open(config.clone()).unwrap();
    let mut bridge = StorageBridge::new(storage.handle(), "session");
    let error = bridge
        .handle_event(&presented("tiny", "text ".repeat(100)))
        .unwrap_err();
    assert!(
        matches!(error, storage::StorageError::LimitExceeded { .. }),
        "{error}"
    );
    storage.close();
    assert!(
        Database::open(&config)
            .unwrap()
            .events_all_ordered()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn small_storage_limit_keeps_a_burst_and_splits_the_oversized_original_without_loss() {
    // Given: a cap fitting exactly two escaped chunks when measured like storage.
    let chunk = "chunk \"with\" \n🦀 ";
    let observation = |text: String| {
        Event::new(event_bus::MessageEvent::ReasoningCompleted {
            run_id: "limited".into(),
            text,
        })
    };
    let base = serde_json::to_vec(&observation(String::new()).kind)
        .unwrap()
        .len();
    let increment = serde_json::to_vec(chunk).unwrap().len() - 2;
    let max_event_bytes = (base + 2 * increment) as u64;
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("small-limit.db"),
        hard_limits: storage::HardLimits {
            max_event_bytes,
            ..Default::default()
        },
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let db = Database::open(&config).unwrap();
    let bus = Arc::new(EventBus::new(64));
    let bridge = StorageBridge::new(storage.handle(), "session");
    let monitor = bridge.monitor();
    let task = spawn_test_bridge(&bus, bridge, Duration::from_secs(60));

    // When: valid originals arrive in a burst, followed by one original above the cap.
    for _ in 0..25 {
        bus.emit(observation(chunk.into()));
    }
    bus.emit(observation(chunk.repeat(3)));
    drop(bus);
    task.await.unwrap();

    // Then: every row respects the hard cap and no text is lost, including the
    // oversized original, which is split into two rows instead of rejected.
    let stored = db.events_all_ordered().unwrap();
    assert_eq!(stored.len(), 27);
    let mut actual = String::new();
    for row in stored {
        assert!(serde_json::to_vec(&row.event.kind).unwrap().len() as u64 <= max_event_bytes);
        let EventKind::Message(event_bus::MessageEvent::ReasoningCompleted { run_id, text }) =
            row.event.kind
        else {
            panic!("expected an observation")
        };
        assert_eq!(run_id, "limited");
        actual.push_str(&text);
    }
    assert_eq!(actual, chunk.repeat(28));
    let snapshot = monitor.snapshot();
    assert_eq!(snapshot.persisted_events, 27);
    assert_eq!(snapshot.failed_events, 0);
    assert_eq!(snapshot.pending_events, 0);
}

#[tokio::test]
async fn invalid_timestamp_events_remain_independently_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("timestamps.db"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let db = Database::open(&config).unwrap();
    let bus = Arc::new(EventBus::new(32));
    let bridge = StorageBridge::new(storage.handle(), "session");
    let monitor = bridge.monitor();
    let task = spawn_test_bridge(&bus, bridge, Duration::from_secs(60));

    let mut valid = Event::new(event_bus::MessageEvent::ReasoningCompleted {
        run_id: "run".into(),
        text: "accepted".into(),
    });
    valid.meta.wall_clock = UNIX_EPOCH + Duration::from_nanos(i64::MAX as u64 - 1);
    let mut overflow = valid.clone();
    overflow.meta.wall_clock = UNIX_EPOCH + Duration::from_nanos(i64::MAX as u64 + 1);
    let mut pre_epoch = valid.clone();
    pre_epoch.meta.wall_clock = UNIX_EPOCH - Duration::from_nanos(1);
    for event in [valid.clone(), overflow, pre_epoch] {
        bus.emit(event);
    }
    drop(bus);
    task.await.unwrap();
    let stored: Vec<_> = db
        .events_all_ordered()
        .unwrap()
        .into_iter()
        .map(|row| row.event)
        .collect();
    assert_eq!(stored, [valid]);
    assert_eq!(monitor.snapshot().failed_events, 2);
    assert_eq!(monitor.snapshot().pending_bytes, 0);
}
