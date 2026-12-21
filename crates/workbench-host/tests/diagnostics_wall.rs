//! The wall time of `diagnostics` usage reads: the running intervals of the runs of a thread
//! or of one run, read from their stored state transitions on every question.
#[path = "memory_reads/support.rs"]
mod support;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use event_bus::{Event, EventKind, EventMeta};
use serde_json::json;
use storage::usage::{UsageRequestRecord, UsageStatus};
use storage::{RunContextRecord, threads::ThreadUpsert};
use support::{World, operation, world};
use workbench_host::areas::{Areas, diagnostics::DiagnosticsArea};
use workbench_protocol::WorkbenchError;
use workbench_protocol::errors::ErrorCode;
use workbench_protocol::events::{Subscribe, SubscriptionScope, UiEvent};
use workbench_protocol::ids::{RunId, ThreadId};
use workbench_protocol::namespaces::diagnostics::{
    DiagnosticsEvent, DiagnosticsQuery, DiagnosticsReply, GetRunUsage, GetThreadUsage, ReadOutcome,
    RunUsage, ThreadUsage,
};
use workbench_protocol::operation::OperationState;
use workbench_protocol::queries::{Query, QueryReply};

const DAY_NS: i64 = 86_400 * 1_000_000_000;

fn diagnostics_world(retention_days: u32) -> World {
    world(|parts| Areas {
        diagnostics: DiagnosticsArea::from_parts(
            parts.tasks,
            parts.projection.source("diagnostics").unwrap(),
            parts.database,
            parts.runtime,
            &parts.storage,
            retention_days,
            Default::default(),
        ),
        ..Default::default()
    })
}

fn ask_thread(
    w: &World,
    id: &str,
    thread: &str,
) -> Result<ReadOutcome<ThreadUsage>, WorkbenchError> {
    match w.query(Query::Diagnostics(DiagnosticsQuery::GetThreadUsage(
        GetThreadUsage {
            operation_id: operation(id),
            thread: ThreadId::new(thread).unwrap(),
        },
    )))? {
        QueryReply::Diagnostics(DiagnosticsReply::ThreadUsage(outcome)) => Ok(*outcome),
        other => panic!("{other:?}"),
    }
}

fn ask_run(w: &World, id: &str, run: &str) -> Result<ReadOutcome<RunUsage>, WorkbenchError> {
    match w.query(Query::Diagnostics(DiagnosticsQuery::GetRunUsage(
        GetRunUsage {
            operation_id: operation(id),
            run: RunId::new(run).unwrap(),
        },
    )))? {
        QueryReply::Diagnostics(DiagnosticsReply::RunUsage(outcome)) => Ok(*outcome),
        other => panic!("{other:?}"),
    }
}

fn thread_usage(w: &World, id: &str, thread: &str) -> ThreadUsage {
    w.read(|| ask_thread(w, id, thread))
        .data
        .expect("the thread's usage is read")
}

fn run_usage(w: &World, id: &str, run: &str) -> RunUsage {
    w.read(|| ask_run(w, id, run))
        .data
        .expect("the run's usage is read")
}

fn now_ns() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap()
}

fn thread_row(id: &str, created_at_ns: i64) -> ThreadUpsert {
    ThreadUpsert {
        thread_id: id.into(),
        project_root: Some("/repo".into()),
        created_at_ns,
        updated_at_ns: created_at_ns,
        ..Default::default()
    }
}

fn run_row(run: &str, parent: Option<&str>, thread: &str) -> RunContextRecord {
    RunContextRecord {
        run_id: run.into(),
        role: "worker".into(),
        name: format!("name-{run}"),
        parent_run_id: parent.map(str::to_owned),
        config_json: if parent.is_some() {
            "{}".into()
        } else {
            format!(r#"{{"thread_id":"{thread}"}}"#)
        },
        messages_json: "[]".into(),
        checkpoints_json: "[]".into(),
        terminal_phase: "Done".into(),
        restorable: false,
        updated_at_ns: 1,
        host_inputs_json: "[]".into(),
    }
}

fn state_change(
    run: &str,
    from: &str,
    to: &str,
    reason: Option<&str>,
    wall_clock: SystemTime,
) -> Event {
    let value = json!({"kind": "Lifecycle", "payload": {"kind": "AgentRunStateChanged",
        "payload": {"run_id": run, "from": from, "to": to, "reason": reason}}});
    Event {
        meta: EventMeta {
            wall_clock,
            ..EventMeta::now()
        },
        kind: serde_json::from_value::<EventKind>(value).unwrap(),
    }
}

/// Records `from -> to` of `run` at `secs` seconds after a fixed past instant.
fn record(w: &World, run: &str, from: &str, to: &str, secs: u64) {
    let at = UNIX_EPOCH + Duration::from_secs(1_000_000 + secs);
    w.store
        .handle()
        .append_event(None, &state_change(run, from, to, None, at))
        .unwrap();
}

/// Thread `t`: a parent running [0, 10) s and a child of it running [4, 14) s, a second root
/// running [100, 103) s; thread `other` has a root running [0, 50) s.
fn seeded(retention_days: u32, created_at_ns: i64) -> World {
    let w = diagnostics_world(retention_days);
    let writer = w.store.handle();
    for id in ["t", "other"] {
        writer
            .upsert_thread_runtime(&thread_row(id, created_at_ns))
            .unwrap();
    }
    for run in [
        run_row("root-1", None, "t"),
        run_row("root-2", None, "t"),
        run_row("child-1", Some("root-1"), "t"),
        run_row("root-o", None, "other"),
    ] {
        writer.upsert_run_context(&run).unwrap();
    }
    record(&w, "root-1", "Pending", "Running", 0);
    record(&w, "child-1", "Pending", "Running", 4);
    record(&w, "root-1", "Running", "Done", 10);
    record(&w, "child-1", "Running", "Done", 14);
    record(&w, "root-2", "Pending", "Running", 100);
    record(&w, "root-2", "Running", "Waiting", 103);
    record(&w, "root-o", "Pending", "Running", 0);
    record(&w, "root-o", "Running", "Done", 50);
    w
}

#[test]
fn a_thread_shows_the_union_of_its_runs_and_each_card_its_own_run_alone() {
    // Given: a parent [0, 10) and its child [4, 14), a later root of the thread, and a run of
    // another thread.
    let w = seeded(90, now_ns());

    // When: the thread and the runs are asked for, each question under a new operation id.
    let thread = thread_usage(&w, "t1", "t");
    let parent = run_usage(&w, "r1", "root-1");
    let child = run_usage(&w, "r2", "child-1");

    // Then: the thread counts the overlap once (14 + 3), each card only its own time, and
    // nothing is running.
    assert_eq!(thread.wall_ms, 17_000);
    assert!(!thread.running);
    assert_eq!((parent.wall_ms, parent.running), (10_000, false));
    assert_eq!((child.wall_ms, child.running), (10_000, false));
    assert_eq!(thread_usage(&w, "t2", "other").wall_ms, 50_000);
    // And: the stored time is read again under another operation, not reused.
    record(&w, "root-2", "Waiting", "Running", 200);
    record(&w, "root-2", "Running", "Done", 205);
    assert_eq!(thread_usage(&w, "t3", "t").wall_ms, 22_000);
}

#[test]
fn a_run_without_transitions_is_zero_and_an_unknown_thread_is_still_not_found() {
    let w = seeded(90, now_ns());
    w.store
        .handle()
        .upsert_run_context(&run_row("quiet", None, "t"))
        .unwrap();
    assert_eq!(run_usage(&w, "q", "quiet").wall_ms, 0);
    let unknown = w.read(|| ask_thread(&w, "u", "missing"));
    assert!(unknown.data.is_none());
    assert_eq!(
        unknown.operation.state,
        OperationState::Failed {
            code: ErrorCode::NotFound
        }
    );
}

#[test]
fn the_ledger_retention_does_not_bound_the_wall_time_and_a_deleted_run_is_not_counted() {
    // Given: a thread created long before the retention, so its costs are only a lower bound.
    let w = seeded(1, now_ns() - 400 * DAY_NS);

    // Then: the cost says incomplete, while the stored transitions still give the full time.
    let thread = thread_usage(&w, "t1", "t");
    assert!(thread.total.incomplete);
    assert_eq!(thread.wall_ms, 17_000);

    // When: the child is deleted.
    let db = rusqlite::Connection::open(w.dir.path().join("host.db")).unwrap();
    db.execute(
        "INSERT INTO run_tombstones(run_id, thread_id, family_key) VALUES ('child-1', 't', 'f')",
        [],
    )
    .unwrap();

    // Then: its time leaves the thread, and its card has no time to show.
    assert_eq!(thread_usage(&w, "t2", "t").wall_ms, 13_000);
    assert!(w.read(|| ask_run(&w, "r", "child-1")).data.is_none());
}

fn old_request(id: &str, run: &str, at_ns: i64) -> UsageRequestRecord {
    UsageRequestRecord {
        context_tokens: None,
        request_id: id.into(),
        at_ns,
        provider: "main".into(),
        profile: None,
        model: "model-a".into(),
        run_id: Some(run.into()),
        parent_run_id: None,
        role: Some("Worker".into()),
        purpose: None,
        status: UsageStatus::Ok,
        failure: None,
        finish_reason: None,
        input_tokens: 100,
        output_tokens: 10,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: None,
        ttft_ms: None,
        generation: None,
        duration_ms: 5,
        cost_usd: Some(0.5),
        usage_reported: true,
        service_tier: None,
    }
}

#[test]
fn a_ledger_roll_up_that_drops_the_request_rows_leaves_the_finished_intervals_of_the_runs() {
    // Given: ledger rows of two runs of the thread, older than the 90-day retention, beside
    // their finished intervals.
    let w = seeded(90, now_ns());
    let writer = w.store.handle();
    let old = now_ns() - 100 * DAY_NS;
    writer
        .record_usage_requests(vec![
            old_request("q-root", "root-1", old),
            old_request("q-child", "child-1", old),
        ])
        .unwrap();
    writer.flush_usage_now().unwrap();
    let db = rusqlite::Connection::open(w.dir.path().join("host.db")).unwrap();
    let rows = |table: &str| -> i64 {
        db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    };
    assert_eq!(rows("usage_requests"), 2);
    assert_eq!(thread_usage(&w, "t1", "t").wall_ms, 17_000);

    // When: the maintenance tick rolls the rows up into daily totals.
    writer.checkpoint_now().unwrap();

    // Then: the request rows are gone, and the thread and each run still have the time of
    // their finished intervals.
    assert_eq!(rows("usage_requests"), 0);
    assert!(rows("usage_daily") > 0);
    let thread = thread_usage(&w, "t2", "t");
    assert_eq!(thread.wall_ms, 17_000);
    assert!(!thread.running);
    assert_eq!(run_usage(&w, "r1", "root-1").wall_ms, 10_000);
    assert_eq!(run_usage(&w, "r2", "child-1").wall_ms, 10_000);
}

#[test]
fn an_interval_without_an_end_runs_to_now_only_for_a_run_the_runtime_holds_running() {
    // Given: a run that really runs (inside its first model call) and a run that only the
    // database says is running, each with a finished stretch of 3 s and a start that has no end.
    let w = diagnostics_world(90);
    let _enter = w.rt.enter();
    let live = w.runtime.delegate_background(
        runtime::Role::Worker,
        "work".into(),
        runtime::RunConfig::default(),
    );
    w.rt.block_on(w.reached.notified());
    let live = live.to_string();
    let writer = w.store.handle();
    writer
        .upsert_thread_runtime(&thread_row("t", now_ns()))
        .unwrap();
    for run in [run_row(&live, None, "t"), run_row("ghost", None, "t")] {
        writer.upsert_run_context(&run).unwrap();
    }
    for run in [live.as_str(), "ghost"] {
        record(&w, run, "Pending", "Running", 0);
        record(&w, run, "Running", "Waiting", 3);
    }
    // The ghost's last start was recorded by an earlier core; the live run's is as of now.
    record(&w, "ghost", "Waiting", "Running", 5);
    writer
        .append_event(
            None,
            &state_change(&live, "Waiting", "Running", None, SystemTime::now()),
        )
        .unwrap();

    // When / Then: the ghost shows its finished 3 s and does not run; the live run shows more
    // than its finished 3 s and runs, and so does the thread.
    let ghost = run_usage(&w, "g", "ghost");
    assert_eq!((ghost.wall_ms, ghost.running), (3_000, false));
    let running = run_usage(&w, "l", &live);
    assert!(running.running);
    assert!(running.wall_ms >= 3_000);
    let thread = thread_usage(&w, "t1", "t");
    assert!(thread.running);
    assert!(thread.wall_ms >= 3_000);
}

#[test]
fn a_state_change_is_announced_after_it_commits_with_no_ledger_write_and_a_refused_one_is_not() {
    let w = diagnostics_world(90);
    let mut events = w
        .host
        .projection()
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .unwrap();
    let writer = w.store.handle();

    // A change the writer refuses (a credential in its reason), an event that is no state
    // change, then a good state change.
    let secret = format!("{}_{}", "ghp", "0123456789abcdefghijklmnopqrstuvwxyzAB");
    let refused = state_change(
        "run-refused",
        "Running",
        "Error",
        Some(&secret),
        SystemTime::now(),
    );
    writer.append_event(None, &refused).unwrap_err();
    let prompt = Event {
        meta: EventMeta::now(),
        kind: serde_json::from_value::<EventKind>(json!({"kind": "Lifecycle", "payload": {
            "kind": "TaskPromptPublished", "payload": {"run_id": "run-prompt", "agent_name": "w",
            "role": "Worker", "parent_run_id": null, "prompt": "do", "user_text": null,
            "skills": []}}}))
        .unwrap(),
    };
    writer.append_event(None, &prompt).unwrap();
    writer
        .append_event(
            None,
            &state_change("run-good", "Running", "Waiting", None, SystemTime::now()),
        )
        .unwrap();

    let change = w.rt.block_on(async {
        loop {
            let envelope = events.recv().await.expect("the subscription is open");
            if let UiEvent::Diagnostics(DiagnosticsEvent::UsageChanged { change }) = envelope.event
            {
                return change;
            }
        }
    });
    assert_eq!(
        change.runs.iter().map(RunId::as_str).collect::<Vec<_>>(),
        ["run-good"],
        "only the committed state change is named"
    );
    assert!(!change.all_runs);
}
