//! PERF-1: how long the shared lock is held while a run of events that were already received is
//! applied in order. `#[ignore]`d: it prints numbers and asserts nothing about time.
//!
//! `cargo nextest run --release -p gui --lib -E 'test(catch_up_measure)' --run-ignored only --no-capture`
//!
//! The state is the product's: a `Shared` with every feature registered, the selected thread T
//! and its run R holding 4,096 committed rows in both the thread history and the run history
//! (rows are searched linearly when a message is committed, so an empty history would
//! understate the cost). Each sample starts from that state and a valid cursor. Preparing the
//! events and waiting for the lock are not measured: the clock starts once the lock is held and
//! stops when the events are applied and the lock is about to be returned.
use super::*;
use std::time::Instant;
use workbench_protocol::{
    events::EventCursor,
    ids::SubscriptionId,
    namespaces::{ConversationEvent, ExecutionEvent, LifecycleEvent, WorkspaceEvent},
    views::CommittedMessage,
    wire::{InstanceEpoch, Revision, Sequence},
};

const HISTORY_ROWS: u64 = 4096;
const BODY_BYTES: usize = 128;
const PREVIEW_WINDOW: usize = 16 * 1024;
const WARMUP: usize = 20;
const SAMPLES: usize = 200;

fn cursor(sequence: u64) -> EventCursor {
    EventCursor {
        core_epoch: InstanceEpoch(7),
        sequence: Sequence(sequence),
    }
}

fn envelope(sequence: u64, event: UiEvent) -> EventEnvelope {
    EventEnvelope {
        subscription_id: SubscriptionId::new("s").unwrap(),
        cursor: cursor(sequence),
        caused_by_request_id: None,
        event,
    }
}

fn message(index: u64) -> CommittedMessage {
    serde_json::from_value(serde_json::json!({
        "thread": "t",
        "run": "r",
        "index": index.to_string(),
        "role": "assistant",
        "content": {"type": "inline", "payload": {"text": "x".repeat(BODY_BYTES)}},
    }))
    .unwrap()
}

fn thread_event(n: u64) -> UiEvent {
    let thread = serde_json::from_value(serde_json::json!({
        "id": format!("other-{n}"),
        "project": "p",
        "title": "changed",
        "state": "idle",
        "revision": n.to_string(),
        "updated_at": "0",
    }))
    .unwrap();
    UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread })
}

fn run_event(n: u64) -> UiEvent {
    let run = serde_json::from_value(serde_json::json!({
        "id": "r",
        "thread": "t",
        "role": "worker",
        "phase": if n.is_multiple_of(2) { "running" } else { "waiting_for_user" },
        "revision": n.to_string(),
    }))
    .unwrap();
    UiEvent::Execution(ExecutionEvent::RunChanged { run })
}

fn committed_event(index: u64) -> UiEvent {
    UiEvent::Conversation(ConversationEvent::MessageCommitted {
        message: message(index),
    })
}

fn admin_event(n: u64) -> UiEvent {
    UiEvent::Lifecycle(LifecycleEvent::AdminChanged {
        revision: Revision(n),
        restarting: false,
    })
}

fn preview_event(text: String) -> UiEvent {
    let preview = serde_json::from_value(serde_json::json!({ "text": text })).unwrap();
    UiEvent::Conversation(ConversationEvent::ComposingChanged {
        thread: ThreadId::new("t").unwrap(),
        run: RunId::new("r").unwrap(),
        preview: Some(preview),
    })
}

/// A cache holding the initial history, at a cursor the events continue from.
fn base_cache() -> Cache {
    let mut cache = Cache::default();
    let rows: Vec<CommittedMessage> = (0..HISTORY_ROWS).map(message).collect();
    cache.history.insert("t".into(), rows.clone());
    cache.run_history.insert("r".into(), rows);
    cache.at(cursor(100));
    cache
}

fn fresh(base: &Cache) -> Shared {
    let mut shared = Shared::default();
    shared.begin_session(
        base.clone(),
        workbench_protocol::handshake::Capability::IMPLEMENTED.to_vec(),
        &[],
        Vec::new(),
    );
    shared.selected_thread = Some(ThreadId::new("t").unwrap());
    shared
}

/// Mixed: a thread, a run, a new committed message and a lifecycle event, `each` times.
fn mixed(each: u64) -> Vec<EventEnvelope> {
    let mut events = Vec::new();
    let mut sequence = 100;
    for n in 0..each {
        for event in [
            thread_event(n),
            run_event(n),
            committed_event(HISTORY_ROWS + n),
            admin_event(n + 1),
        ] {
            sequence += 1;
            events.push(envelope(sequence, event));
        }
    }
    events
}

/// Committed: every event is a new committed message of T/R.
fn committed(count: u64) -> Vec<EventEnvelope> {
    (0..count)
        .map(|n| envelope(101 + n, committed_event(HISTORY_ROWS + n)))
        .collect()
}

fn frame_bytes(event: &EventEnvelope) -> usize {
    serde_json::to_vec(event).unwrap().len()
}

/// Previews of about 16 KiB, each a different valid window, up to `limit` frame bytes.
fn previews(limit: usize) -> (Vec<EventEnvelope>, usize) {
    let window = |n: u64, len: usize| {
        let letter = char::from(b'a' + u8::try_from(n % 26).unwrap());
        preview_event(letter.to_string().repeat(len))
    };
    let mut events = Vec::new();
    let mut total = 0;
    let mut n = 0;
    loop {
        let candidate = envelope(101 + n, window(n, PREVIEW_WINDOW));
        let bytes = frame_bytes(&candidate);
        if total + bytes > limit {
            break;
        }
        total += bytes;
        events.push(candidate);
        n += 1;
    }
    // The last window takes up the rest, so the total lands just under the limit.
    let overhead = frame_bytes(&envelope(101 + n, window(n, 0)));
    if let Some(len) = limit.checked_sub(total + overhead).filter(|len| *len > 0) {
        let last = envelope(101 + n, window(n, len));
        total += frame_bytes(&last);
        events.push(last);
    }
    (events, total)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let rank = ((sorted.len() as f64) * p).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// Measures `apply` over `events`, one fresh state per sample, and prints one line.
fn measure(name: &str, events: &[EventEnvelope], apply: fn(&mut Shared, Vec<EventEnvelope>)) {
    let base = base_cache();
    let bytes: usize = events.iter().map(frame_bytes).sum();
    let mut millis = Vec::with_capacity(SAMPLES);
    for round in 0..WARMUP + SAMPLES {
        let shared = std::sync::Mutex::new(fresh(&base));
        let batch = events.to_vec();
        let mut state = shared.lock().unwrap();
        let started = Instant::now();
        apply(&mut state, batch);
        let taken = started.elapsed();
        assert_eq!(
            state.cache.cursor(),
            Some(cursor(100 + events.len() as u64)),
            "every event was applied"
        );
        // The previous values are released with the state, outside the clock.
        drop(state);
        if round >= WARMUP {
            millis.push(taken.as_secs_f64() * 1000.0);
        }
    }
    millis.sort_by(f64::total_cmp);
    let verdict = if percentile(&millis, 0.95) <= 8.0 && percentile(&millis, 0.99) <= 16.0 {
        "within"
    } else {
        "OVER"
    };
    println!(
        "PERF-1 {name}: events={} frame_bytes={bytes} p50={:.3}ms p95={:.3}ms p99={:.3}ms max={:.3}ms ({verdict} p95<=8ms p99<=16ms)",
        events.len(),
        percentile(&millis, 0.50),
        percentile(&millis, 0.95),
        percentile(&millis, 0.99),
        millis.last().unwrap(),
    );
}

/// What the actor applies for a run of received events.
fn apply(state: &mut Shared, events: Vec<EventEnvelope>) {
    super::catch_up::apply_events(state, events);
}

fn run_case(name: &str, events: &[EventEnvelope]) {
    measure(name, events, apply);
}

#[test]
#[ignore = "measurement"]
fn catch_up_measure_mixed_256() {
    run_case("P256-M", &mixed(64));
}

#[test]
#[ignore = "measurement"]
fn catch_up_measure_mixed_1024() {
    run_case("P1024-M", &mixed(256));
}

#[test]
#[ignore = "measurement"]
fn catch_up_measure_committed_256() {
    run_case("P256-C", &committed(256));
}

#[test]
#[ignore = "measurement"]
fn catch_up_measure_committed_1024() {
    run_case("P1024-C", &committed(1024));
}

#[test]
#[ignore = "measurement"]
fn catch_up_measure_preview_2m() {
    let (events, _) = previews(2 * 1024 * 1024);
    run_case("P2M", &events);
}

#[test]
#[ignore = "measurement"]
fn catch_up_measure_preview_4m() {
    let (events, _) = previews(4 * 1024 * 1024);
    run_case("P4M", &events);
}
