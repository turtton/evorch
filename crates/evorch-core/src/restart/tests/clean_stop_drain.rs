//! Storage drain and exit stage contracts that clean stop shares with the planned
//! exit, proved through the real bootstrap, recorder, SQLite and clean stop.
//! Nothing here measures time: recorder tracing, clean stop progress, a second
//! SQLite connection and the producer gates are the only observations.
use super::*;
use crate::restart::clean_stop::{CleanStop, CleanStopOrigin, CleanStopProgress};
use storage::recovery::{
    RestartHeader,
    restart::{RestartMetadata, RestartPhase as DurablePhase},
};

mod trace;
use trace::{Observer, Trace};
// Shared with the planned exit test until that module is removed and the file
// moves here.
#[allow(clippy::duplicate_mod)]
#[path = "finalization/guard_lost.rs"]
mod guard_lost;

const WORKER: &str = "restart::tests::clean_stop_drain::clean_stop_drain_worker";
const GROUP: &str = "EVORCH_CLEAN_STOP_DRAIN_GROUP";

// The drain cells need a process-wide subscriber, so each group runs in a fresh
// subprocess of this test binary.
fn run_worker(group: &str, expected_cells: usize) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            WORKER,
            "--nocapture",
            "--test-threads=1",
        ])
        .env(GROUP, group)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    eprintln!("{stdout}");
    assert!(
        output.status.success(),
        "worker: {:?}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(stdout.matches("DRAIN-CELL ").count(), expected_cells);
}

#[test]
fn clean_stop_drain_composition_empty_queue() {
    run_worker("queue:0", 2);
}
#[test]
fn clean_stop_drain_composition_normal_queue() {
    run_worker("queue:100", 2);
}
#[test]
fn clean_stop_drain_composition_near_capacity() {
    run_worker("queue:16383", 2);
}
#[test]
fn clean_stop_drain_composition_backpressure() {
    run_worker("queue:16385", 2);
}
#[test]
fn clean_stop_drain_composition_uncertain_ack_and_subscriber_join() {
    run_worker("faults", 2);
}

#[tokio::test]
#[ignore = "subprocess with a global subscriber, invoked by the clean_stop_drain parents"]
async fn clean_stop_drain_worker() {
    let group = std::env::var(GROUP).unwrap();
    let observer = Observer::install();
    if group == "faults" {
        fault_cell(
            &observer.cell(),
            "ack_unknown",
            "flush_reply",
            "storage bridge flush was interrupted",
        )
        .await;
        fault_cell(
            &observer.cell(),
            "subscriber_join_failure",
            "bridge_worker_joined",
            "storage bridge thread panicked",
        )
        .await;
        return;
    }
    let queue = group.strip_prefix("queue:").unwrap().parse().unwrap();
    for rows in [0, 10_000] {
        queue_cell(&observer.cell(), queue, rows).await;
        println!("DRAIN-CELL {group} rows={rows}");
    }
}

fn request(
    core: &RestartCoordinator,
    host: &mut BootstrappedHost,
    meta: RestartMetadata,
) -> CleanStop {
    core.request_clean_stop(host, CleanStopOrigin::Internal, 0, meta)
        .unwrap()
}

fn find_header(host: &BootstrappedHost, restart_id: &str) -> Option<RestartHeader> {
    storage::Database::open_read_only(&host.storage_config().db_path)
        .unwrap()
        .restart_headers()
        .unwrap()
        .into_iter()
        .find(|row| row.restart_id == restart_id)
}

fn header(host: &BootstrappedHost, restart_id: &str) -> RestartHeader {
    find_header(host, restart_id).unwrap()
}

fn assert_not_sealed(host: &BootstrappedHost, restart_id: &str) {
    let row = header(host, restart_id);
    assert_ne!(row.phase, DurablePhase::Sealed);
    let authority = row.authority.unwrap();
    assert_eq!(authority.seal_revision, None);
    assert_eq!(authority.seal_digest, None);
}

fn assert_sealed(result: &CleanStopProgress, host: &BootstrappedHost, restart_id: &str) {
    assert!(
        matches!(result, CleanStopProgress::Sealed { id, .. } if id == restart_id),
        "{result:?}"
    );
    assert_eq!(header(host, restart_id).phase, DurablePhase::Sealed);
}

fn unsealed_reason(result: CleanStopProgress) -> String {
    let CleanStopProgress::Unsealed { reason, .. } = result else {
        panic!("expected an unsealed clean stop: {result:?}");
    };
    reason
}

fn numbered(index: usize) -> event_bus::Event {
    event_bus::Event::new(event_bus::MessageEvent::ReasoningCompleted {
        run_id: "composition-run".into(),
        text: format!("composition-{index}"),
    })
}

/// Seed unrelated rows, then wait until the recorder has nothing pending.
async fn seed(trace: &Trace, host: &BootstrappedHost, rows: usize) {
    let sql = rusqlite::Connection::open(&host.storage_config().db_path).unwrap();
    if rows != 0 {
        sql.execute(
            "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<?1)
             INSERT INTO events(session_id,schema_version,monotonic_ns,wall_clock_ns,kind,payload)
             SELECT 'existing',1,0,x,'Message',?2 FROM n",
            rusqlite::params![
                rows,
                serde_json::to_string(&numbered(usize::MAX).kind).unwrap()
            ],
        )
        .unwrap();
    }
    let settled = event_bus::Event::new(event_bus::MessageEvent::ReasoningCompleted {
        run_id: "composition-run".into(),
        text: "settle".into(),
    });
    let (seen, release) = trace.block(
        "persist_end",
        Some(settled.meta.monotonic.as_nanos() as u64),
    );
    host.runtime.event_bus().emit(settled);
    seen.await.unwrap();
    assert_eq!(trace.read(|state| state.pending), 0);
    release.send(()).unwrap();
}

/// Hold the recorder's writer on the first event and fill its queue up to `queue`
/// accepted events. The returned sender releases the writer.
async fn backlog(
    trace: &Trace,
    host: &BootstrappedHost,
    queue: usize,
) -> Option<std::sync::mpsc::Sender<()>> {
    if queue == 0 {
        return None;
    }
    let first = numbered(0);
    let (entered, release) = trace.block(
        "persist_begin",
        Some(first.meta.monotonic.as_nanos() as u64),
    );
    host.runtime.event_bus().emit(first);
    entered.await.unwrap();
    // Pace the bus, not SQLite: the bus has fewer slots than the recorder has
    // permits, and an accidental bus overflow is not what this tests.
    for start in (1..queue).step_by(512) {
        let end = (start + 512).min(queue);
        for index in start..end {
            host.runtime.event_bus().emit(numbered(index));
        }
        trace.until(|state| state.pending >= end.min(16_384)).await;
    }
    if queue > 16_384 {
        trace.until(|state| state.saw("backpressure")).await;
        assert_eq!(trace.read(|state| state.capacity), 16_384);
    }
    Some(release)
}

async fn queue_cell(trace: &Trace, queue: usize, rows: usize) {
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let meta = super::clean_stop::metadata(&host);
    seed(trace, &host, rows).await;
    let (ack, release_ack) = trace.block("flush_ack", None);
    let release_writer = backlog(trace, &host, queue).await;
    trace.probe(&host.storage_config().db_path, &meta.restart_id);

    let op = request(&core, &mut host, meta.clone());
    let progress = op.subscribe();
    tokio::select! {
        () = trace.until(|state| state.saw("flush_begin")) => {}
        result = op.finished() => panic!("finished before the storage drain: {result:?}"),
    }
    assert_eq!(*progress.borrow(), CleanStopProgress::Storage);
    if let Some(release) = release_writer {
        release.send(()).unwrap();
    }
    ack.await.unwrap();
    // The flush ACK alone is neither the subscriber join nor the end of the
    // drain. The drain is held after receiving the real ACK.
    assert_eq!(*progress.borrow(), CleanStopProgress::Storage);
    assert!(!trace.read(|state| state.saw("subscriber_join_end")));
    host.composition.storage_writer.barrier().unwrap();
    host.runtime.event_bus().emit(numbered(queue));
    release_ack.send(()).unwrap();
    let result = op.finished().await;

    // First: a drain that leaves the join to a later drop also changes the result.
    trace.assert_joined_before_the_seal_decision();
    assert_sealed(&result, &host, &meta.restart_id);
    let sql = rusqlite::Connection::open(&host.storage_config().db_path).unwrap();
    let existing: usize = sql
        .query_row(
            "SELECT count(*) FROM events WHERE session_id='existing'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(existing, rows);
    let mut statement = sql
        .prepare("SELECT payload FROM events WHERE session_id!='existing'")
        .unwrap();
    let payloads = statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap();
    let mut actual = Vec::new();
    for payload in payloads {
        if let event_bus::EventKind::Message(event_bus::MessageEvent::ReasoningCompleted {
            text,
            ..
        }) = serde_json::from_str(&payload.unwrap()).unwrap()
            && let Some(index) = text.strip_prefix("composition-")
        {
            actual.push(index.parse::<usize>().unwrap());
        }
    }
    actual.sort_unstable();
    assert_eq!(
        actual,
        (0..=queue).collect::<Vec<_>>(),
        "missing or duplicate accepted events, including the post-ACK final snapshot"
    );
    trace.assert_order(&[
        ("flush_ack", "subscriber_drain_begin"),
        ("final_flush_end", "bridge_worker_joined"),
        ("bridge_worker_joined", "subscriber_join_end"),
    ]);
}

async fn fault_cell(trace: &Trace, name: &str, panic_on: &'static str, expected: &str) {
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let meta = super::clean_stop::metadata(&host);
    trace.probe(&host.storage_config().db_path, &meta.restart_id);
    // `flush_reply`: the real writer drops the reply sender before sending.
    // `bridge_worker_joined`: the flush succeeded, the subscriber thread fails.
    trace.panic_on(panic_on);

    let reason = unsealed_reason(request(&core, &mut host, meta.clone()).finished().await);

    assert!(reason.contains(expected), "{name}: {reason}");
    trace.assert_order(&[("bridge_worker_joined", "subscriber_join_end")]);
    trace.assert_joined_before_the_seal_decision();
    assert_not_sealed(&host, &meta.restart_id);
    assert!(host.restart_producers().iter().all(|gate| !gate.is_open()));
    println!("DRAIN-CELL {name}: {reason}");
}

#[tokio::test]
async fn clean_stop_does_not_seal_when_a_final_event_write_fails() {
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let meta = super::clean_stop::metadata(&host);
    let sql = rusqlite::Connection::open(&host.storage_config().db_path).unwrap();
    sql.execute_batch(
        "CREATE TRIGGER reject_final_event BEFORE INSERT ON events
         BEGIN SELECT RAISE(ABORT,'final event rejected'); END;",
    )
    .unwrap();
    host.runtime.event_bus().emit(event_bus::Event::new(
        event_bus::MessageEvent::ReasoningCompleted {
            run_id: "run".into(),
            text: "last event".into(),
        },
    ));

    let reason = unsealed_reason(request(&core, &mut host, meta.clone()).finished().await);

    assert!(reason.contains("final event rejected"), "{reason}");
    assert_eq!(
        sql.query_row(
            "SELECT count(*) FROM events WHERE instr(payload,'last event')>0",
            [],
            |row| row.get::<_, usize>(0),
        )
        .unwrap(),
        0
    );
    assert_not_sealed(&host, &meta.restart_id);
}

fn diagnostic(source: &str, code: &str, detail: String) -> event_bus::Event {
    event_bus::Event::new(event_bus::DiagnosticEvent {
        source: source.into(),
        severity: event_bus::DiagnosticSeverity::Warning,
        code: code.into(),
        detail,
        run_id: None,
        thread_id: None,
        call_id: None,
    })
}

#[tokio::test]
async fn clean_stop_seals_after_a_non_audit_oversize_rejection() {
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let meta = super::clean_stop::metadata(&host);
    let rejected = diagnostic("test", "oversize-observation", "x".repeat(300 * 1024));
    let marker = diagnostic("test", "after-clean-rejection", "saved".into());
    host.runtime.event_bus().emit(rejected.clone());
    host.runtime.event_bus().emit(marker.clone());

    let result = request(&core, &mut host, meta.clone()).finished().await;

    assert_sealed(&result, &host, &meta.restart_id);
    let events = storage::Database::open_read_only(&host.storage_config().db_path)
        .unwrap()
        .events_all_ordered()
        .unwrap();
    assert!(!events.iter().any(|row| row.event.kind == rejected.kind));
    assert!(events.iter().any(|row| row.event.kind == marker.kind));
}

// A refused non-audit event must not hide a later refused audit event of another
// refusal kind. Failure output never prints the events or the refusal text.
#[tokio::test]
async fn clean_stop_does_not_seal_when_a_non_audit_secret_precedes_audit_oversize() {
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let meta = super::clean_stop::metadata(&host);
    let rejected = event_bus::Event::new(event_bus::MessageEvent::MessageCompleted {
        run_id: "clean-drain-fixture".into(),
        text: ["AK", "IA", &"Q".repeat(16)].concat(),
    });
    let audit = diagnostic(
        "sandbox",
        event_bus::event::diagnostic_codes::ESCALATION_REVIEW_MANIFEST,
        "x".repeat(320 * 1024),
    );
    let marker = diagnostic("test", "after-clean-rejection", "saved".into());
    let bus = host.runtime.event_bus();
    bus.emit(rejected.clone());
    bus.emit(audit.clone());
    bus.emit(marker.clone());
    let refusal = storage::StorageError::LimitExceeded {
        limit: storage::LimitKind::EventSize,
        actual: serde_json::to_vec(&audit.kind).unwrap().len() as u64,
        max: host.storage_config().hard_limits.max_event_bytes,
    }
    .to_string();

    let result = request(&core, &mut host, meta.clone()).finished().await;

    let refused_by_audit_size = matches!(
        &result,
        CleanStopProgress::Unsealed { id: Some(id), reason }
            if *id == meta.restart_id && *reason == refusal
    );
    assert!(refused_by_audit_size, "expected audit EventSize refusal");
    let events = storage::Database::open_read_only(&host.storage_config().db_path)
        .unwrap()
        .events_all_ordered()
        .unwrap();
    let stored = |event: &event_bus::Event| events.iter().any(|row| row.event.kind == event.kind);
    assert!(!stored(&rejected), "the refused secret event was stored");
    assert!(!stored(&audit), "the refused audit event was stored");
    assert!(stored(&marker), "the marker event was not stored");
    assert_not_sealed(&host, &meta.restart_id);
}

#[tokio::test]
async fn clean_stop_persists_a_service_final_event_usage_and_metrics() {
    use event_bus::{Event, MessageEvent, ProviderEvent};
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let meta = super::clean_stop::metadata(&host);
    let event = Event::new(MessageEvent::ReasoningCompleted {
        run_id: "run".into(),
        text: "final business delta".into(),
    });
    let bus = host.runtime.event_bus();
    let tail = event.clone();
    host.services.start("last-event", |stop| async move {
        stop.await?;
        bus.emit(tail);
        let mut buffered = Event::new(event_bus::UsageEvent::Usage {
            provider: "fixture".into(),
            model: "final-metrics".into(),
            input_tokens: 11,
            output_tokens: 5,
            cache_read_tokens: 4,
            cache_write_tokens: 2,
        });
        buffered.meta.wall_clock = std::time::UNIX_EPOCH + std::time::Duration::from_secs(125);
        bus.emit(buffered);
        bus.emit(Event::new(ProviderEvent::RequestCompleted {
            generation: None,
            cursor_transport: None,
            usage_reported: true,
            request_id: "final-request".into(),
            provider: "fixture".into(),
            profile: None,
            protocol: "openai-chat-completions".into(),
            model: "final-model".into(),
            streaming: false,
            duration_ms: 0,
            input_tokens: 7,
            output_tokens: 3,
            cache_read_tokens: 2,
            cache_write_tokens: 1,
            finish_reason: "stop".into(),
            service_tier: None,
            run_id: Some("final-run".into()),
            reasoning_tokens: None,
            purpose: None,
            access_program: None,
        }));
        Ok(())
    });

    let result = request(&core, &mut host, meta.clone()).finished().await;

    assert_sealed(&result, &host, &meta.restart_id);
    // A separate reader proves the durable rows, not a counter.
    let db = storage::Database::open(&host.composition.storage).unwrap();
    assert!(
        db.events_all_ordered()
            .unwrap()
            .iter()
            .any(|row| row.event == event)
    );
    let usage = db.usage_requests_for_runs(&["final-run".into()]).unwrap();
    let row = usage
        .iter()
        .find(|row| row.record.request_id == "final-request")
        .unwrap();
    assert_eq!(
        (
            row.record.input_tokens,
            row.record.output_tokens,
            row.record.cache_read_tokens,
            row.record.cache_write_tokens
        ),
        (7, 3, 2, 1)
    );
    let buckets = db.metrics_range(120, 180).unwrap();
    let bucket = buckets
        .iter()
        .find(|row| row.key.model == "final-metrics")
        .unwrap();
    assert_eq!(
        (
            bucket.input_tokens,
            bucket.output_tokens,
            bucket.cache_read_tokens,
            bucket.cache_write_tokens,
            bucket.request_count
        ),
        (11, 5, 4, 2, 1)
    );
}

#[tokio::test]
async fn clean_stop_pauses_then_closes_the_auto_archive_owner() {
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    host.enable_retention_producers_for_test().unwrap();
    let archive = host.restart_producers().last().unwrap().clone();
    assert!(archive.is_open());
    let core = RestartCoordinator::new(&host);
    let meta = super::clean_stop::metadata(&host);

    let op = request(&core, &mut host, meta.clone());

    op.subscribe()
        .wait_for(|progress| *progress != CleanStopProgress::NaturalWait)
        .await
        .unwrap();
    assert!(!archive.is_open() && archive.active() == 0);
    assert_sealed(&op.finished().await, &host, &meta.restart_id);
    assert!(archive.is_closed() && archive.active() == 0);
}

/// An unsealed stop for `expected`, with the spawn fence left closed and no
/// producer resumed. Returns the restart ID of the attempt.
async fn stage_failure(
    core: &RestartCoordinator,
    host: &mut BootstrappedHost,
    expected: &str,
) -> String {
    let meta = super::clean_stop::metadata(host);
    let reason = unsealed_reason(request(core, host, meta.clone()).finished().await);
    assert!(reason.contains(expected), "{reason}");
    assert!(host.spawn_ledger.is_fenced());
    assert!(host.restart_producers().iter().all(|gate| !gate.is_open()));
    meta.restart_id
}

// Real process I/O uses the real clock; never start_paused here.
#[tokio::test]
async fn clean_stop_does_not_seal_when_a_reap_is_unconfirmed() {
    if !guard_lost::controller() {
        return;
    }
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let _family = guard_lost::lose_guard(&host.spawn_ledger).await;
    assert_eq!(host.spawn_ledger.child_stats().unconfirmed, 1);
    let restart = stage_failure(&core, &mut host, "reap unconfirmed").await;
    // An unconfirmed reap refuses before any capture row is created.
    assert_eq!(find_header(&host, &restart), None);
}

#[tokio::test]
async fn clean_stop_does_not_seal_when_a_ledger_worker_panicked() {
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let ledger = host.spawn_ledger.clone();
    let mut workers = ledger.watch_workers();
    ledger
        .admit()
        .unwrap()
        .spawn_worker("panicked", async { panic!("owned worker failed") });
    workers.wait_for(|state| state.live == 0).await.unwrap();
    assert_eq!(ledger.worker_stats().panicked, 1);
    let restart = stage_failure(&core, &mut host, "ledger worker panicked").await;
    assert_not_sealed(&host, &restart);
}

#[tokio::test]
async fn clean_stop_does_not_seal_when_a_background_service_panics() {
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    host.services.start("panic-on-stop", |stop| async move {
        stop.await?;
        panic!("owned background worker failed");
    });
    let restart = stage_failure(&core, &mut host, "panic-on-stop").await;
    assert_not_sealed(&host, &restart);
}
