//! DB-1 workload for `Lifecycle/TaskPromptPublished`: a fixed event sequence through the
//! production path (`bus.emit` -> `StorageBridge` -> writer thread -> flush ACK) into a new
//! temporary database, then the sizes the database ends up with. Measurement only, not a CI
//! test; run it on two commits to compare them.
//!
//! ```text
//! TP_EVENTS=240 [TP_CORPUS_ROOT=<repo root whose docs/*.md feed the prompts>] \
//!   cargo run --release --offline -p recorder --example task_prompt_storage_measure
//! ```
//!
//! The prompts are cut from the repository's own markdown (prose that compresses like real
//! prompts), with sizes that follow the distribution of real rows: about a fifth of the rows
//! stay below the 2 KiB body threshold, the rest range from 3 KB to 105 KB (median 28 KB).
//! Every prompt belongs to its own run, as in production. Pass the same `TP_CORPUS_ROOT` to
//! both commits so that they receive identical events.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use event_bus::{Event, EventBus, LifecycleEvent};
use recorder::storage_bridge::{OwnedStorageBridge, StorageBridge};
use serde_json::json;
use storage::{Database, Storage, StorageConfig};

const LONG_SIZES: [usize; 10] = [
    3_000, 6_000, 12_000, 20_000, 28_000, 35_000, 50_000, 67_000, 90_000, 105_000,
];

fn corpus() -> String {
    let root = std::env::var_os("TP_CORPUS_ROOT").map_or_else(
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

fn prompt_event(corpus: &str, index: usize) -> Event {
    let short = index % 5 == 4;
    let size = if short {
        1_200 + (index * 37) % 700
    } else {
        LONG_SIZES[index % LONG_SIZES.len()]
    };
    let body = format!("task {index}\n{}", slice(corpus, index as u64 + 1, size));
    let skilled = index.is_multiple_of(7);
    Event::new(LifecycleEvent::TaskPromptPublished {
        run_id: format!("run-{index}"),
        parent_run_id: (!index.is_multiple_of(3)).then(|| format!("run-{}", index - index % 3)),
        agent_name: "worker".into(),
        role: "Worker".into(),
        prompt: body,
        user_text: skilled.then(|| format!("please do task {index}")),
        skills: if skilled {
            vec!["review".into()]
        } else {
            vec![]
        },
    })
}

fn wchar() -> u64 {
    std::fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("wchar: ")?.trim().parse().ok())
        })
        .unwrap_or(0)
}

fn main() {
    let events: usize = std::env::var("TP_EVENTS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(240);
    let corpus = corpus();
    let workload: Vec<Event> = (0..events)
        .map(|index| prompt_event(&corpus, index))
        .collect();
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
    let bus = Arc::new(EventBus::new(events.max(64) * 2));
    let mut owner = OwnedStorageBridge::spawn(
        bus.clone(),
        storage,
        |handle| StorageBridge::new(handle, "measure"),
        Duration::from_secs(60),
    )
    .unwrap();

    let wchar_before = wchar();
    let started = Instant::now();
    for event in &workload {
        bus.emit(event.clone());
    }
    owner.flush().unwrap();
    let flush_ms = started.elapsed().as_secs_f64() * 1000.0;
    let wchar_delta = wchar() - wchar_before;

    let statistics = handle.statistics().unwrap();
    let wal_bytes = std::fs::metadata(dir.path().join("measure.db-wal")).map_or(0, |m| m.len());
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
    if let Ok(path) = std::env::var("TP_SUMMARY_OUT") {
        std::fs::write(path, serde_json::to_string_pretty(&summary).unwrap()).unwrap();
    }
    println!(
        "{}",
        json!({
            "events": events,
            "input_payload_bytes": input_bytes,
            "flush_ack_wall_ms": flush_ms,
            "writer": {
                "events_written": statistics.events_written,
                "event_payload_bytes": statistics.event_payload_bytes,
                "append_total_micros": statistics.append_total_micros,
                "max_append_micros": statistics.max_append_micros,
                "write_failures": statistics.event_write_failures,
            },
            "wal_bytes_after_flush": wal_bytes,
            "write_syscall_bytes": wchar_delta,
            "summary": summary,
        })
    );
}
