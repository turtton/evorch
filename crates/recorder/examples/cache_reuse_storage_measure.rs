//! DB-1 workload for `Provider/CacheReuseObserved`: a fixed event sequence through the production
//! path (`bus.emit` -> `StorageBridge` -> writer thread -> flush ACK) into a new temporary
//! database, then the rows and payload bytes the database ends up with per event type.
//! Measurement only, not a CI test; run it on two commits to compare them.
//!
//! ```text
//! CR_RUNS=40 CR_REQUESTS=100 \
//!   cargo run --release --offline -p recorder --example cache_reuse_storage_measure
//! ```
//!
//! Each run is a chain of Agent requests (`RequestStarted`, `CacheReuseObserved`,
//! `RequestCompleted`). The first request of a run has no baseline, every 25th request's reuse
//! dropped, every 40th changed an unexplained input component, every 60th follows a compaction
//! boundary, and the rest are ordinary stable comparisons (the shape that makes up about 92 %
//! of the rows in the real database). A few requests are Btw requests without a diagnosis.

use std::sync::Arc;
use std::time::{Duration, Instant};

use event_bus::{
    CacheBaselineMissing, CacheBoundary, CacheComparison, CacheIncomparableReason,
    CacheInputComponent, CacheInputDiagnosis, CacheInputOutcome, CacheMissDiagnosis, Event,
    EventBus, ProviderEvent, RequestPurpose,
};
use recorder::storage_bridge::{OwnedStorageBridge, StorageBridge};
use serde_json::json;
use storage::{Database, Storage, StorageConfig};

fn input(outcome: CacheInputOutcome, previous: Option<String>) -> CacheInputDiagnosis {
    CacheInputDiagnosis {
        previous_request_id: previous,
        outcome,
        changed: Vec::new(),
        boundaries: Vec::new(),
        incomparable: Vec::new(),
        unexplained: Vec::new(),
    }
}

fn request(run: usize, index: usize) -> [Event; 3] {
    let run_id = format!("run-{run}");
    let id = |n: usize| format!("req-{run}-{n}");
    let request_id = id(index);
    let previous = (index > 0).then(|| id(index - 1));
    let cached = 20_000 + index as u64 * 900;
    let mut diagnosis = CacheMissDiagnosis {
        input: input(CacheInputOutcome::Stable, previous.clone()),
        retention_drop: false,
        window_expired: false,
    };
    let mut comparison = previous.map_or(
        CacheComparison::NoBaseline {
            reason: CacheBaselineMissing::NoPreviousRequest,
        },
        |previous_request_id| CacheComparison::Compared {
            previous_request_id,
            previous_cache_tokens: cached - 900,
        },
    );
    let mut purpose = RequestPurpose::Agent;
    if index == 0 {
        diagnosis.input = input(CacheInputOutcome::Incomparable, None);
        diagnosis.input.incomparable = vec![CacheIncomparableReason::NoPreviousRequest];
    } else if index.is_multiple_of(25) {
        diagnosis.retention_drop = true;
    } else if index.is_multiple_of(40) {
        diagnosis.input.outcome = CacheInputOutcome::Unexpected;
        diagnosis.input.changed = vec![CacheInputComponent::Tools];
        diagnosis.input.unexplained = vec![CacheInputComponent::Tools];
    } else if index.is_multiple_of(60) {
        diagnosis.input.outcome = CacheInputOutcome::Expected;
        diagnosis.input.changed = vec![CacheInputComponent::History];
        diagnosis.input.boundaries = vec![CacheBoundary::Compaction];
        comparison = CacheComparison::NoBaseline {
            reason: CacheBaselineMissing::PrefixChanged,
        };
    } else if index.is_multiple_of(97) {
        purpose = RequestPurpose::Btw;
    }
    let diagnosis = (purpose == RequestPurpose::Agent).then_some(diagnosis);
    [
        Event::new(ProviderEvent::RequestStarted {
            request_id: request_id.clone(),
            provider: "openai".into(),
            profile: Some("main".into()),
            protocol: "openai-responses".into(),
            model: "gpt-5".into(),
            streaming: true,
            run_id: Some(run_id.clone()),
            reasoning_effort: None,
            purpose: Some(purpose),
            cache_input: None,
        }),
        Event::new(ProviderEvent::CacheReuseObserved {
            request_id: request_id.clone(),
            cache_read_tokens: cached,
            comparison,
            run_id: Some(run_id.clone()),
            purpose: Some(purpose),
            diagnosis,
        }),
        Event::new(ProviderEvent::RequestCompleted {
            generation: None,
            request_id,
            provider: "openai".into(),
            profile: Some("main".into()),
            protocol: "openai-responses".into(),
            model: "gpt-5".into(),
            streaming: true,
            duration_ms: 4_200,
            input_tokens: cached + 1_000,
            output_tokens: 600,
            cache_read_tokens: cached,
            cache_write_tokens: 0,
            finish_reason: "tool_use".into(),
            run_id: Some(run_id),
            reasoning_tokens: Some(200),
            purpose: Some(purpose),
            service_tier: None,
            access_program: None,
            usage_reported: true,
            cursor_transport: None,
        }),
    ]
}

fn env(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let runs = env("CR_RUNS", 40);
    let requests = env("CR_REQUESTS", 100);
    let workload: Vec<Event> = (0..runs)
        .flat_map(|run| (0..requests).flat_map(move |index| request(run, index)))
        .collect();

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
    if let Ok(path) = std::env::var("CR_SUMMARY_OUT") {
        std::fs::write(path, serde_json::to_string_pretty(&summary).unwrap()).unwrap();
    }
    println!(
        "{}",
        json!({
            "runs": runs,
            "requests_per_run": requests,
            "emitted_events": workload.len(),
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
