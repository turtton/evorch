//! DB-1 workload for `Message/ReasoningDelta`: a fixed event sequence through the production
//! path (`bus.emit` -> `StorageBridge` -> writer thread -> flush ACK) into a new temporary
//! database, then the rows and payload bytes the database ends up with per event type.
//! Measurement only, not a CI test; run it on two commits to compare them.
//!
//! ```text
//! RS_TURNS=200 [RS_CORPUS_ROOT=<repo root whose docs/*.md feed the texts>] \
//!   cargo run --release --offline -p recorder --example reasoning_storage_measure
//! ```
//!
//! Every turn belongs to its own run. It streams a reasoning text as small fragments, accepts
//! it as `ReasoningCompleted`, streams the answer as `MessageDelta` fragments (never stored),
//! and accepts it as `MessageCompleted`. The texts are cut from the repository's own markdown.
//! Pass the same `RS_CORPUS_ROOT` to both commits so that they receive identical events.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use event_bus::{Event, EventBus, MessageEvent};
use recorder::storage_bridge::{OwnedStorageBridge, StorageBridge};
use serde_json::json;
use storage::{Database, Storage, StorageConfig};

const REASONING_SIZES: [usize; 8] = [600, 1_200, 2_000, 3_000, 4_500, 6_000, 9_000, 14_000];
const FRAGMENT_BYTES: usize = 24;

fn corpus() -> String {
    let root = std::env::var_os("RS_CORPUS_ROOT").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."),
        PathBuf::from,
    );
    let mut files: Vec<PathBuf> = std::fs::read_dir(root.join("docs"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .collect();
    files.sort();
    let mut text = String::new();
    for file in files {
        text.push_str(&std::fs::read_to_string(file).unwrap());
    }
    assert!(text.len() > 200_000, "corpus too small: {}", text.len());
    text
}

fn slice(corpus: &str, seed: u64, len: usize) -> String {
    let mut start = (seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407)
        >> 20) as usize
        % (corpus.len() - len.min(corpus.len() - 1) - 1);
    while !corpus.is_char_boundary(start) {
        start += 1;
    }
    let mut end = (start + len).min(corpus.len());
    while !corpus.is_char_boundary(end) {
        end -= 1;
    }
    corpus[start..end].to_owned()
}

fn fragments(text: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + FRAGMENT_BYTES).min(text.len());
        while !text.is_char_boundary(end) {
            end += 1;
        }
        pieces.push(&text[start..end]);
        start = end;
    }
    pieces
}

fn turn(corpus: &str, index: usize) -> Vec<Event> {
    let run = format!("run-{index}");
    let reasoning = slice(
        corpus,
        index as u64 * 2 + 1,
        REASONING_SIZES[index % REASONING_SIZES.len()],
    );
    let answer = slice(corpus, index as u64 * 2 + 2, 1_500 + (index * 53) % 2_000);
    let mut events = Vec::new();
    for piece in fragments(&reasoning) {
        events.push(Event::new(MessageEvent::ReasoningDelta {
            run_id: Some(run.clone()),
            delta: piece.to_owned(),
        }));
    }
    events.push(Event::new(MessageEvent::ReasoningCompleted {
        run_id: run.clone(),
        text: reasoning,
    }));
    for piece in fragments(&answer) {
        events.push(Event::new(MessageEvent::MessageDelta {
            run_id: Some(run.clone()),
            delta: piece.to_owned(),
        }));
    }
    events.push(Event::new(MessageEvent::MessageCompleted {
        run_id: run,
        text: answer,
    }));
    events
}

fn main() {
    let turns: usize = std::env::var("RS_TURNS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(200);
    let corpus = corpus();
    let workload: Vec<Event> = (0..turns).flat_map(|n| turn(&corpus, n)).collect();
    let input_bytes: usize = workload
        .iter()
        .map(|event| serde_json::to_string(&event.kind).unwrap().len())
        .sum();

    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("measure.db"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let handle = storage.handle();
    let bus = Arc::new(EventBus::new(workload.len().max(64) * 2));
    let mut owner = OwnedStorageBridge::spawn(
        bus.clone(),
        storage,
        |handle| StorageBridge::new(handle, "measure"),
        Duration::from_secs(60),
    )
    .unwrap();

    let started = Instant::now();
    for event in &workload {
        bus.emit(event.clone());
    }
    owner.flush().unwrap();
    let flush_ms = started.elapsed().as_secs_f64() * 1000.0;

    let statistics = handle.statistics().unwrap();
    owner.try_shutdown().unwrap();
    drop(owner);
    drop(handle);

    let database = Database::open(&config).unwrap();
    let summary = database
        .storage_summary(
            &config.db_path,
            storage::inspect::StorageSummaryOptions {
                physical: true,
                ..Default::default()
            },
        )
        .unwrap();
    if let Ok(path) = std::env::var("RS_SUMMARY_OUT") {
        std::fs::write(path, serde_json::to_string_pretty(&summary).unwrap()).unwrap();
    }
    println!(
        "{}",
        json!({
            "turns": turns,
            "emitted_events": workload.len(),
            "input_payload_bytes": input_bytes,
            "flush_ack_wall_ms": flush_ms,
            "writer": {
                "events_written": statistics.events_written,
                "event_payload_bytes": statistics.event_payload_bytes,
                "append_total_micros": statistics.append_total_micros,
                "write_failures": statistics.event_write_failures,
            },
            "summary": summary,
        })
    );
}
