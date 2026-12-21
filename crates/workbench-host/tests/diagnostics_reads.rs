//! The `diagnostics` reads (PR 13): the usage ledger reduced to totals that keep
//! unpriced and unreported requests apart, and a run's saved context reduced to
//! an overview and one line per message.
#[path = "memory_reads/support.rs"]
mod support;

use std::time::{SystemTime, UNIX_EPOCH};

use storage::usage::{UsageRequestRecord, UsageStatus};
use support::{World, operation, ready, world, world_with};
use workbench_host::areas::{Areas, diagnostics::DiagnosticsArea};
use workbench_protocol::WorkbenchError;
use workbench_protocol::errors::ErrorCode;
use workbench_protocol::ids::{ProjectId, RunId};
use workbench_protocol::namespaces::diagnostics::{
    ContextMessageRole, DiagnosticsQuery, DiagnosticsReply, GetRunContext, GetUsageSummary,
    ReadOutcome, RunContext, UsageFilter, UsageRange, UsageSummary,
};
use workbench_protocol::operation::OperationState;
use workbench_protocol::queries::{PageRequest, Query, QueryReply};

fn diagnostics_world() -> World {
    diagnostics_world_keeping(90)
}

/// A host whose ledger keeps requests for `retention_days` (0: forever).
fn diagnostics_world_keeping(retention_days: u32) -> World {
    diagnostics_world_stored(retention_days, |_| {})
}

/// Like [`diagnostics_world_keeping`], with the storage configuration adjusted too.
fn diagnostics_world_stored(
    retention_days: u32,
    tune: impl Fn(&mut storage::StorageConfig),
) -> World {
    world_with(tune, |parts| Areas {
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

fn usage(
    w: &World,
    id: &str,
    range: UsageRange,
) -> Result<ReadOutcome<UsageSummary>, WorkbenchError> {
    match w.query(Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(
        GetUsageSummary {
            operation_id: operation(id),
            range,
            filter: UsageFilter::default(),
        },
    )))? {
        QueryReply::Diagnostics(DiagnosticsReply::Usage(outcome)) => Ok(*outcome),
        other => panic!("{other:?}"),
    }
}

fn context(
    w: &World,
    id: &str,
    run: &str,
    page: PageRequest,
) -> Result<ReadOutcome<RunContext>, WorkbenchError> {
    match w.query(Query::Diagnostics(DiagnosticsQuery::GetRunContext(
        GetRunContext {
            operation_id: operation(id),
            run: RunId::new(run).unwrap(),
            page,
        },
    )))? {
        QueryReply::Diagnostics(DiagnosticsReply::Context(outcome)) => Ok(*outcome),
        other => panic!("{other:?}"),
    }
}

fn record(
    id: &str,
    model: &str,
    cost: Option<f64>,
    reported: bool,
    status: UsageStatus,
) -> UsageRequestRecord {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    UsageRequestRecord {
        context_tokens: None,
        request_id: id.into(),
        at_ns: i64::try_from(now.as_nanos()).unwrap(),
        provider: "main".into(),
        profile: None,
        model: model.into(),
        run_id: None,
        parent_run_id: None,
        role: Some("Worker".into()),
        purpose: None,
        status,
        failure: None,
        finish_reason: None,
        input_tokens: if reported { 100 } else { 0 },
        output_tokens: if reported { 10 } else { 0 },
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: None,
        ttft_ms: None,
        generation: None,
        duration_ms: 5,
        cost_usd: cost,
        usage_reported: reported,
        service_tier: None,
    }
}

#[test]
fn usage_keeps_priced_unpriced_and_unreported_requests_apart() {
    let w = diagnostics_world();
    let writer = w.store.handle();
    writer
        .record_usage_requests(vec![
            record("r1", "model-a", Some(0.5), true, UsageStatus::Ok),
            record("r2", "model-a", Some(0.25), true, UsageStatus::Failed),
            record("r3", "model-b", None, true, UsageStatus::Ok),
            record("r4", "model-b", None, false, UsageStatus::Ok),
        ])
        .unwrap();
    writer.flush_usage_now().unwrap();

    assert!(usage(&w, "u", UsageRange::AllTime).unwrap().data.is_none());
    w.settle();
    let outcome = usage(&w, "u", UsageRange::AllTime).unwrap();
    assert!(ready(&outcome.operation.state), "{:?}", outcome.operation);
    let summary = outcome.data.unwrap();
    let totals = &summary.totals;
    assert_eq!((totals.requests, totals.failed), (4, 1));
    assert_eq!(totals.recorded_cost_micro_usd, 750_000);
    assert_eq!(
        totals.unpriced_tokens, 110,
        "only the reported unpriced request"
    );
    assert_eq!(totals.unreported_requests, 1);
    assert_eq!(totals.input_tokens, 300);
    assert_eq!(summary.days.len(), 1);
    assert_eq!(summary.days[0].totals, *totals);
    assert_eq!(summary.models.len(), 2);
    assert_eq!(summary.models[0].model, "model-a");
    assert_eq!(summary.models[0].totals.requests, 2);
    assert_eq!(summary.to_day, summary.days[0].day);

    let today = w
        .read(|| usage(&w, "today", UsageRange::Today))
        .data
        .unwrap();
    assert_eq!(today.totals, summary.totals);
    assert_eq!(today.from_day, today.to_day);
    let other = usage(&w, "u", UsageRange::Today);
    assert_eq!(other.unwrap_err().code, ErrorCode::Conflict);
}

#[test]
fn an_empty_ledger_is_an_empty_summary() {
    let w = diagnostics_world();
    let summary = w
        .read(|| usage(&w, "empty", UsageRange::Last30Days))
        .data
        .unwrap();
    assert_eq!(summary.totals.requests, 0);
    assert!(summary.days.is_empty() && summary.models.is_empty());
}

#[test]
fn a_run_context_is_an_overview_and_one_summary_line_per_message() {
    let w = diagnostics_world();
    let _enter = w.rt.enter();
    let run = w.runtime.delegate_background(
        runtime::Role::Worker,
        "investigate the failing build\nwith details".into(),
        runtime::RunConfig::default(),
    );
    w.rt.block_on(w.reached.notified());
    let run_id = run;
    let run = run.to_string();

    let first = w.read(|| {
        context(
            &w,
            "ctx",
            &run,
            PageRequest {
                cursor: None,
                limit: 1,
            },
        )
    });
    let data = first.data.expect("the context is read");
    assert_eq!(data.overview.role, "Worker");
    assert_eq!(data.overview.run.as_str(), run);
    assert!(data.overview.message_count >= 1, "{:?}", data);
    assert!(data.overview.tools.iter().any(|tool| tool == "send"));
    assert!(!data.overview.segments.is_empty());
    // A live run reports the window its last request used, and the threshold in force is a whole percent.
    let window = data
        .overview
        .window
        .expect("a live run has an observed window");
    assert!(
        window.tokens > 0 && !window.source.resolved_from_settings(),
        "{window:?}"
    );
    assert!(data.overview.compaction.enabled);
    assert!((1..=100).contains(&data.overview.compaction.threshold_percent));
    assert_eq!(data.messages.items.len(), 1);

    let mut roles = vec![];
    let mut page = data.messages;
    loop {
        for message in &page.items {
            assert!(message.summary.len() <= 120);
            assert!(!message.summary.contains('\n'));
            roles.push((message.index, message.role, message.summary.clone()));
        }
        let Some(cursor) = page.next_cursor.clone() else {
            break;
        };
        page = context(
            &w,
            "ctx",
            &run,
            PageRequest {
                cursor: Some(cursor),
                limit: 1,
            },
        )
        .unwrap()
        .data
        .unwrap()
        .messages;
    }
    assert_eq!(roles.len(), data.overview.message_count as usize);
    assert!(
        roles
            .iter()
            .enumerate()
            .all(|(n, (index, ..))| *index as usize == n)
    );
    assert!(
        roles
            .iter()
            .any(|(_, role, summary)| *role == ContextMessageRole::User
                && summary == "investigate the failing build")
    );
    let _ = w.runtime.cancel(run_id);
}

#[test]
fn context_lines_show_thinking_text_but_not_opaque_provider_state() {
    let w = diagnostics_world();
    let run = runtime::RunId::new(42).to_string();
    let mut record = run_row(&run, None, "fixture-thread");
    record.config_json = serde_json::json!({
        "role": "Worker",
        "interactive": false,
        "keep_alive": false,
        "load_skills": [],
        "restorable": false,
    })
    .to_string();
    record.messages_json = serde_json::to_string(&[
        providers::Message {
            role: providers::Role::Assistant,
            content: vec![providers::ContentBlock::Anthropic {
                block: serde_json::json!({
                    "type": "thinking",
                    "thinking": "displayable reasoning",
                    "signature": "opaque-signature-fixture",
                }),
                prefix_hash: None,
            }],
        },
        providers::Message {
            role: providers::Role::Assistant,
            content: vec![providers::ContentBlock::Anthropic {
                block: serde_json::json!({
                    "type": "redacted_thinking",
                    "data": "opaque-redacted-data-fixture",
                }),
                prefix_hash: None,
            }],
        },
    ])
    .unwrap();
    w.store.handle().upsert_run_context(&record).unwrap();

    let data = w
        .read(|| {
            context(
                &w,
                "opaque-context",
                &run,
                PageRequest {
                    cursor: None,
                    limit: 2,
                },
            )
        })
        .data
        .unwrap();
    let lines = data.messages.items;
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].summary, "displayable reasoning");
    let wire = serde_json::to_string(&lines).unwrap();
    assert!(!wire.contains("opaque-signature-fixture"), "{wire}");
    assert!(!wire.contains("opaque-redacted-data-fixture"), "{wire}");
}

#[test]
fn an_unknown_run_fails_as_not_found_and_a_bad_id_is_refused() {
    let w = diagnostics_world();
    let unknown = w.read(|| context(&w, "unknown", "run-9999", PageRequest::default()));
    assert!(unknown.data.is_none());
    assert_eq!(
        unknown.operation.state,
        OperationState::Failed {
            code: ErrorCode::NotFound
        }
    );
    let bad = context(&w, "bad", "not-a-run", PageRequest::default());
    assert_eq!(bad.unwrap_err().code, ErrorCode::InvalidRequest);

    let unwired = world(|_| Areas::default());
    assert_eq!(
        usage(&unwired, "x", UsageRange::Today).unwrap_err().code,
        ErrorCode::UnsupportedCapability
    );
}

// ---- scoped and live usage (ADR 0045 E4) --------------------------------------

use storage::{RunContextRecord, threads::ThreadUpsert};
use workbench_protocol::events::{Subscribe, SubscriptionScope, UiEvent};
use workbench_protocol::ids::ThreadId;
use workbench_protocol::namespaces::diagnostics::{
    DiagnosticsEvent, GetLiveUsage, GetRunUsage, GetThreadUsage, GetUsageAnalysis, LiveUsage,
    RequestTiming, RunUsage, ThreadUsage, UsageAnalysis, UsageGroupKey, UsageGroups,
};

const DAY_NS: i64 = 86_400 * 1_000_000_000;

fn now_ns() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap()
}

fn ask_thread_usage(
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

fn ask_run_usage(w: &World, id: &str, run: &str) -> Result<ReadOutcome<RunUsage>, WorkbenchError> {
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

fn ask_live_usage(w: &World, id: &str) -> Result<ReadOutcome<LiveUsage>, WorkbenchError> {
    match w.query(Query::Diagnostics(DiagnosticsQuery::GetLiveUsage(
        GetLiveUsage {
            operation_id: operation(id),
            range: UsageRange::AllTime,
            filter: UsageFilter::default(),
        },
    )))? {
        QueryReply::Diagnostics(DiagnosticsReply::LiveUsage(outcome)) => Ok(*outcome),
        other => panic!("{other:?}"),
    }
}

fn request_of(id: &str, run: Option<&str>, cost: Option<f64>, at_ns: i64) -> UsageRequestRecord {
    let mut one = record(id, "model-a", cost, true, UsageStatus::Ok);
    one.run_id = run.map(str::to_owned);
    one.at_ns = at_ns;
    one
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

/// A saved run of `thread`; a run with a parent belongs where its parent does.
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

/// Thread `t` has a conversation root, a continued root and a child of the first;
/// thread `other` has a root of its own; `stray` belongs to no thread.
fn seeded_world(created_at_ns: i64) -> World {
    seeded_world_keeping(created_at_ns, 90)
}

fn seeded_world_keeping(created_at_ns: i64, retention_days: u32) -> World {
    let w = diagnostics_world_keeping(retention_days);
    let writer = w.store.handle();
    writer
        .upsert_thread_runtime(&thread_row("t", created_at_ns))
        .unwrap();
    writer
        .upsert_thread_runtime(&thread_row("other", created_at_ns))
        .unwrap();
    for run in [
        run_row("root-1", None, "t"),
        run_row("root-2", None, "t"),
        run_row("child-1", Some("root-1"), "t"),
        run_row("root-o", None, "other"),
    ] {
        writer.upsert_run_context(&run).unwrap();
    }
    let at = now_ns();
    writer
        .record_usage_requests(vec![
            request_of("q-root-1", Some("root-1"), Some(1.0), at),
            request_of("q-root-2", Some("root-2"), Some(2.0), at),
            request_of("q-child", Some("child-1"), Some(4.0), at),
            request_of("q-child-unpriced", Some("child-1"), None, at),
            request_of("q-other", Some("root-o"), Some(8.0), at),
            request_of("q-stray", Some("stray"), Some(16.0), at),
            request_of("q-no-run", None, Some(32.0), at),
        ])
        .unwrap();
    w
}

#[test]
fn a_thread_counts_its_roots_continued_roots_and_children_and_no_other_thread() {
    let w = seeded_world(now_ns());
    let usage = w
        .read(|| ask_thread_usage(&w, "t", "t"))
        .data
        .expect("the thread's usage is read");
    let total = &usage.total.totals;
    assert_eq!(usage.thread.as_str(), "t");
    assert_eq!(total.requests, 4);
    assert_eq!(total.recorded_cost_micro_usd, 7_000_000);
    assert_eq!(total.unpriced_tokens, 110, "the unpriced child request");
    let conversation = &usage.conversation.totals;
    assert_eq!(conversation.requests, 2, "both roots, not the child");
    assert_eq!(conversation.recorded_cost_micro_usd, 3_000_000);
    assert!(!usage.total.incomplete && !usage.conversation.incomplete);

    let other = w.read(|| ask_thread_usage(&w, "o", "other")).data.unwrap();
    assert_eq!(other.total.totals.recorded_cost_micro_usd, 8_000_000);
    assert_eq!(other.total.totals, other.conversation.totals);
}

#[test]
fn a_run_counts_itself_and_not_the_runs_it_started() {
    let w = seeded_world(now_ns());
    let root = w.read(|| ask_run_usage(&w, "r1", "root-1")).data.unwrap();
    assert_eq!(root.run.as_str(), "root-1");
    assert_eq!(root.total.totals.requests, 1);
    assert_eq!(root.total.totals.recorded_cost_micro_usd, 1_000_000);
    let child = w.read(|| ask_run_usage(&w, "r2", "child-1")).data.unwrap();
    assert_eq!(child.total.totals.requests, 2);
    assert_eq!(child.total.totals.recorded_cost_micro_usd, 4_000_000);
    assert!(!root.total.incomplete && !child.total.incomplete);
}

#[test]
fn scoped_timing_uses_the_current_root_for_latest_and_weights_retained_root_requests() {
    let w = diagnostics_world_keeping(0);
    let writer = w.store.handle();
    writer
        .upsert_thread_runtime(&ThreadUpsert {
            root_run_id: Some("root-2".into()),
            ..thread_row("t", 1)
        })
        .unwrap();
    for run in [
        run_row("root-1", None, "t"),
        run_row("root-2", None, "t"),
        run_row("child", Some("root-2"), "t"),
    ] {
        writer.upsert_run_context(&run).unwrap();
    }
    let request = |id, run, at, duration_ms, ttft_ms| UsageRequestRecord {
        output_tokens: 100,
        duration_ms,
        ttft_ms,
        ..request_of(id, Some(run), Some(0.1), at)
    };
    let write = |rows| {
        writer.record_usage_requests(rows).unwrap();
        writer.flush_usage_now().unwrap();
    };
    write(vec![
        UsageRequestRecord {
            cache_read_tokens: 60,
            ..request("b", "root-2", 2, 3_000, Some(840))
        },
        UsageRequestRecord {
            purpose: Some("agent".into()),
            ..request("a", "root-2", 2, 1_000, Some(1_560))
        },
        UsageRequestRecord {
            purpose: Some("title".into()),
            ..request("title", "root-2", 3, 1, Some(1))
        },
        UsageRequestRecord {
            status: UsageStatus::Failed,
            ..request("failed", "root-2", 4, 1, Some(1))
        },
    ]);
    let timing = |tokens_per_second_x10, ttft_ms| RequestTiming {
        tokens_per_second_x10,
        ttft_ms,
        ..Default::default()
    };
    let with_tokens = |timing: RequestTiming, input_tokens, cache_read_tokens| RequestTiming {
        input_tokens: Some(input_tokens),
        cache_read_tokens: Some(cache_read_tokens),
        ..timing
    };
    let run = w.read(|| ask_run_usage(&w, "r", "root-2")).data.unwrap();
    assert_eq!(
        run.latest,
        with_tokens(timing(Some(333), Some(840)), 100, 60)
    );
    assert_eq!(run.average, timing(Some(500), Some(1_200)));
    let read_thread = |id| w.read(|| ask_thread_usage(&w, id, "t")).data.unwrap();
    let thread = read_thread("before-child");
    let root = thread.current_root_latest.unwrap();
    assert_eq!(root.run.as_str(), "root-2");
    assert_eq!(root.latest, run.latest);
    assert_eq!(thread.conversation_average, run.average);

    write(vec![request("child", "child", 5, 5, Some(5))]);
    let with_child = read_thread("with-child");
    assert_eq!(with_child.current_root_latest.as_ref(), Some(&root));
    assert_eq!(with_child.conversation_average, run.average);
    assert_eq!(with_child.conversation, thread.conversation);

    write(vec![request("past-root", "root-1", 6, 1_000, None)]);
    let with_past = read_thread("with-past");
    assert_eq!(with_past.current_root_latest.as_ref(), Some(&root));
    assert_eq!(
        with_past.conversation_average,
        timing(Some(600), Some(1_200))
    );

    write(vec![UsageRequestRecord {
        usage_reported: false,
        input_tokens: 0,
        output_tokens: 0,
        cost_usd: None,
        ..request("unreported", "root-2", 7, 3_000, Some(300))
    }]);
    let unreported = read_thread("unreported");
    assert_eq!(
        unreported.current_root_latest.unwrap().latest,
        timing(None, Some(300))
    );
    assert_eq!(
        unreported.conversation_average,
        timing(Some(600), Some(900))
    );

    write(vec![request("zero-duration", "root-2", 8, 0, None)]);
    let zero_duration = read_thread("zero-duration");
    assert_eq!(
        zero_duration.current_root_latest.unwrap().latest,
        with_tokens(timing(None, None), 100, 0)
    );
    assert_eq!(
        zero_duration.conversation_average,
        unreported.conversation_average
    );

    // A long TTFT is part of the request time: 100 tokens in 5 s, not in the 1 s after the TTFT.
    write(vec![request("slow-start", "root-2", 9, 5_000, Some(4_000))]);
    let slow_start = read_thread("slow-start");
    assert_eq!(
        slow_start.current_root_latest.unwrap().latest,
        with_tokens(timing(Some(200), Some(4_000)), 100, 0)
    );
    assert_eq!(
        slow_start.conversation_average,
        timing(Some(400), Some(1_675)),
        "400 tokens over the 10 s of the four requests that have a usage and a duration"
    );

    // A request that ends with its first output still has a throughput over its whole time.
    write(vec![request("ends-at-ttft", "root-2", 10, 700, Some(700))]);
    let ends_at_ttft = read_thread("ends-at-ttft");
    assert_eq!(
        ends_at_ttft.current_root_latest.unwrap().latest,
        with_tokens(timing(Some(1_429), Some(700)), 100, 0)
    );
    assert_eq!(
        ends_at_ttft.conversation_average,
        timing(Some(467), Some(1_480)),
        "500 tokens over 10.7 s, weighted by duration"
    );
}

// Given: a request of 580 output tokens that ended 1 ms after its first output, and a
// normal one of 20 tokens in 2 s
// When: the usage of its run is read
// Then: the throughput divides by the whole request time, not by the 1 ms after the TTFT
#[test]
fn the_throughput_of_a_request_counts_the_time_before_its_first_output() {
    let w = diagnostics_world_keeping(0);
    let writer = w.store.handle();
    writer
        .upsert_thread_runtime(&ThreadUpsert {
            root_run_id: Some("root".into()),
            ..thread_row("t", 1)
        })
        .unwrap();
    writer
        .upsert_run_context(&run_row("root", None, "t"))
        .unwrap();
    let request = |id, at, output_tokens, duration_ms, ttft_ms| UsageRequestRecord {
        output_tokens,
        duration_ms,
        ttft_ms: Some(ttft_ms),
        ..request_of(id, Some("root"), Some(0.1), at)
    };
    let throughput = |w: &World, id: &str| {
        let usage = w.read(|| ask_run_usage(w, id, "root")).data.unwrap();
        (
            usage.latest.tokens_per_second_x10,
            usage.latest.ttft_ms,
            usage.average.tokens_per_second_x10,
        )
    };
    writer
        .record_usage_requests(vec![request("burst", 2, 580, 1_001, 1_000)])
        .unwrap();
    writer.flush_usage_now().unwrap();
    assert_eq!(
        throughput(&w, "first"),
        (Some(5_794), Some(1_000), Some(5_794)),
        "579.4 tok/s, not 580000.0"
    );

    writer
        .record_usage_requests(vec![request("normal", 3, 20, 2_000, 300)])
        .unwrap();
    writer.flush_usage_now().unwrap();
    assert_eq!(
        throughput(&w, "second"),
        (Some(100), Some(300), Some(1_999)),
        "600 tokens over 3.001 s, not the mean of the two rates"
    );
}

// Given: two measurable streaming requests, an old row without a generation observation, and a
//        newest request that reported no usage but observed its first generation output
// When: the run's and the thread's usage are read
// Then: Effective stays as before, Generation is the summed output-minus-one over the summed
//       spans (not the mean of the rates), TTFT is the mean of the observed requests, and a
//       newest request without a rate reads as a dash rather than an older request
#[test]
fn generation_throughput_and_the_new_ttft_are_aggregated_apart_from_effective() {
    use event_bus::GenerationObservation;
    let w = diagnostics_world_keeping(0);
    let writer = w.store.handle();
    writer
        .upsert_thread_runtime(&ThreadUpsert {
            root_run_id: Some("root".into()),
            ..thread_row("t", 1)
        })
        .unwrap();
    writer
        .upsert_run_context(&run_row("root", None, "t"))
        .unwrap();
    let request = |id, at, output_tokens, duration_ms, generation| UsageRequestRecord {
        output_tokens,
        duration_ms,
        ttft_ms: Some(duration_ms / 10),
        generation,
        ..request_of(id, Some("root"), Some(0.1), at)
    };
    let write = |row| {
        writer.record_usage_requests(vec![row]).unwrap();
        writer.flush_usage_now().unwrap();
    };
    let read = |w: &World, id: &str| {
        let run = w
            .read(|| ask_run_usage(w, &format!("{id}-run"), "root"))
            .data
            .unwrap();
        let thread = w
            .read(|| ask_thread_usage(w, &format!("{id}-thread"), "t"))
            .data
            .unwrap();
        assert_eq!(thread.conversation_average, run.average);
        assert_eq!(
            thread.current_root_latest.unwrap().latest,
            run.latest,
            "the thread's latest root request is this run's latest"
        );
        (run.latest, run.average)
    };

    write(request(
        "A",
        2,
        101,
        3_000,
        Some(GenerationObservation {
            first_ms: 1_000,
            usable_span: true,
        }),
    ));
    write(request(
        "B",
        3,
        201,
        1_500,
        Some(GenerationObservation {
            first_ms: 500,
            usable_span: true,
        }),
    ));
    let (latest, average) = read(&w, "a-and-b");
    assert_eq!(latest.tokens_per_second_x10, Some(1_340));
    assert_eq!(latest.generation_tokens_per_second_x10, Some(2_000));
    assert_eq!(latest.generation_ttft_ms, Some(500));
    assert_eq!(
        average.tokens_per_second_x10,
        Some(671),
        "302 tokens over 4.5 s = 67.1 tok/s"
    );
    assert_eq!(
        average.generation_tokens_per_second_x10,
        Some(1_000),
        "100 and 200 tokens over 2 s and 1 s = 100.0 tok/s, not the mean of 50 and 200"
    );
    assert_eq!(average.generation_ttft_ms, Some(750));
    assert_eq!(average.ttft_ms, Some(225), "the old TTFT is untouched");

    write(request("C", 4, 98, 500, None));
    write(UsageRequestRecord {
        usage_reported: false,
        input_tokens: 0,
        output_tokens: 0,
        cost_usd: None,
        generation: Some(GenerationObservation {
            first_ms: 300,
            usable_span: false,
        }),
        ..request("D", 5, 0, 1_200, None)
    });
    let (latest, average) = read(&w, "with-c-and-d");
    assert_eq!(latest.tokens_per_second_x10, None);
    assert_eq!(latest.generation_tokens_per_second_x10, None);
    assert_eq!(latest.generation_ttft_ms, Some(300));
    assert_eq!(average.tokens_per_second_x10, Some(800));
    assert_eq!(average.generation_tokens_per_second_x10, Some(1_000));
    assert_eq!(
        average.generation_ttft_ms,
        Some(600),
        "(1000 + 500 + 300) / 3"
    );
}

// Given: rows that observed a generation span that must not be rated
// When: the usage of its run is read
// Then: a missing or inconsistent span is a dash: a single output token, a first output at or
//       after the duration, an unusable span, and a zero duration or unreported usage
#[test]
fn an_unmeasurable_generation_span_is_a_dash() {
    use event_bus::GenerationObservation;
    let w = diagnostics_world_keeping(0);
    let writer = w.store.handle();
    writer
        .upsert_thread_runtime(&ThreadUpsert {
            root_run_id: Some("root".into()),
            ..thread_row("t", 1)
        })
        .unwrap();
    writer
        .upsert_run_context(&run_row("root", None, "t"))
        .unwrap();
    let span = |first_ms, usable_span| {
        Some(GenerationObservation {
            first_ms,
            usable_span,
        })
    };
    let cases = [
        ("one-token", 1, 1_000, span(100, true)),
        ("ends-at-first", 100, 1_000, span(1_000, true)),
        ("past-duration", 100, 1_000, span(1_001, true)),
        ("single-burst", 100, 1_000, span(100, false)),
        ("zero-duration", 100, 0, span(0, true)),
    ];
    for (index, (id, output_tokens, duration_ms, generation)) in cases.into_iter().enumerate() {
        // A thread and root run per case, so each case is read as its own latest request.
        let thread = format!("t-{id}");
        let run = format!("r-{id}");
        writer
            .upsert_thread_runtime(&ThreadUpsert {
                root_run_id: Some(run.clone()),
                ..thread_row(&thread, 1)
            })
            .unwrap();
        writer
            .upsert_run_context(&run_row(&run, None, &thread))
            .unwrap();
        writer
            .record_usage_requests(vec![UsageRequestRecord {
                output_tokens,
                duration_ms,
                generation,
                ..request_of(id, Some(&run), Some(0.1), index as i64 + 2)
            }])
            .unwrap();
    }
    writer.flush_usage_now().unwrap();
    let read = |w: &World, id: &str| {
        w.read(|| ask_run_usage(w, &format!("{id}-run"), &format!("r-{id}")))
            .data
            .unwrap()
    };
    for id in [
        "one-token",
        "ends-at-first",
        "past-duration",
        "single-burst",
        "zero-duration",
    ] {
        let usage = read(&w, id);
        assert_eq!(usage.latest.generation_tokens_per_second_x10, None, "{id}");
    }
    // The observation later than the duration is not a TTFT of this request either.
    assert_eq!(read(&w, "past-duration").latest.generation_ttft_ms, None);
    assert_eq!(
        read(&w, "ends-at-first").latest.generation_ttft_ms,
        Some(1_000)
    );
    assert_eq!(
        read(&w, "zero-duration").latest.generation_ttft_ms,
        Some(0),
        "a real zero is kept as a measured value"
    );
    assert_eq!(
        read(&w, "single-burst").latest.generation_ttft_ms,
        Some(100),
        "the first output time is kept even when the span cannot rate"
    );
}

#[test]
fn what_the_ledger_cannot_know_is_unknown_or_incomplete_and_never_a_zero() {
    let w = seeded_world(now_ns());
    let missing = w.read(|| ask_run_usage(&w, "no-run", "no-such-run"));
    assert_eq!(
        missing.operation.state,
        OperationState::Failed {
            code: ErrorCode::NotFound
        }
    );
    assert!(missing.data.is_none());
    let missing = w.read(|| ask_thread_usage(&w, "no-thread", "no-such-thread"));
    assert_eq!(
        missing.operation.state,
        OperationState::Failed {
            code: ErrorCode::NotFound
        }
    );

    // A request of a run no thread knows is a lower bound: its start is unknown.
    let stray = w.read(|| ask_run_usage(&w, "stray", "stray")).data.unwrap();
    assert_eq!(stray.total.totals.requests, 1);
    assert!(stray.total.incomplete);

    // A thread older than the ledger keeps its rows is a lower bound too.
    let old = seeded_world(now_ns() - 200 * DAY_NS);
    let usage = old.read(|| ask_thread_usage(&old, "t", "t")).data.unwrap();
    assert_eq!(usage.total.totals.requests, 4);
    assert!(usage.total.incomplete && usage.conversation.incomplete);
    let run = old
        .read(|| ask_run_usage(&old, "r", "root-1"))
        .data
        .unwrap();
    assert!(run.total.incomplete);
}

#[test]
fn the_live_usage_holds_this_minute_today_and_the_month() {
    let w = diagnostics_world();
    let empty = w.read(|| ask_live_usage(&w, "empty")).data.unwrap();
    assert!(empty.validate().is_ok());
    assert_eq!(empty.today.requests + empty.month.requests, 0);
    assert!(empty.minutes.iter().all(|minute| minute.requests == 0));

    let writer = w.store.handle();
    writer
        .record_usage_requests(vec![
            request_of("live-1", None, Some(0.5), now_ns()),
            request_of("live-2", Some("run-x"), None, now_ns()),
        ])
        .unwrap();
    let live = w.read(|| ask_live_usage(&w, "live")).data.unwrap();
    assert!(live.validate().is_ok());
    assert_eq!(live.minutes.iter().map(|m| m.requests).sum::<u64>(), 2);
    assert_eq!(live.today.requests, 2);
    assert_eq!(live.month.requests, 2);
    assert_eq!(live.month.recorded_cost_micro_usd, 500_000);
    assert_eq!(live.month.unpriced_tokens, 110);
    assert!(live.quota_windows.is_empty());
    assert!(live.day_start_ms <= live.as_of_ms && live.as_of_ms < live.day_end_ms);
}

#[test]
fn a_commit_is_announced_once_it_is_visible_and_a_refused_write_is_not() {
    let w = diagnostics_world();
    let mut events = w
        .host
        .projection()
        .subscribe_with_snapshot(&Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .unwrap();
    let writer = w.store.handle();

    // A write the ledger cannot store, then a good one.
    let mut unstorable = request_of("bad", Some("run-refused"), None, now_ns());
    unstorable.input_tokens = u64::MAX;
    writer.record_usage_requests(vec![unstorable]).unwrap_err();
    writer
        .record_usage_requests(vec![request_of("good", Some("run-good"), None, now_ns())])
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
        "only the committed run is named"
    );
    assert!(!change.all_runs);
    // The announcement is a reason to ask: what it announced can already be read.
    let live = w.read(|| ask_live_usage(&w, "after")).data.unwrap();
    assert_eq!(live.today.requests, 1);
}

#[test]
fn a_ledger_that_keeps_every_request_never_makes_usage_incomplete() {
    let w = seeded_world_keeping(now_ns() - 4_000 * DAY_NS, 0);
    let thread = w.read(|| ask_thread_usage(&w, "t", "t")).data.unwrap();
    assert_eq!(thread.total.totals.requests, 4);
    assert!(!thread.total.incomplete && !thread.conversation.incomplete);
    let run = w.read(|| ask_run_usage(&w, "r", "root-1")).data.unwrap();
    assert!(!run.total.incomplete);
    let stray = w.read(|| ask_run_usage(&w, "s", "stray")).data.unwrap();
    assert_eq!(stray.total.totals.requests, 1);
    assert!(!stray.total.incomplete, "its start does not matter");
}

#[test]
fn a_saved_run_without_a_thread_or_a_request_has_zero_usage_that_is_incomplete() {
    let w = diagnostics_world();
    w.store
        .handle()
        .upsert_run_context(&run_row("saved-orphan", Some("missing-parent"), "t"))
        .unwrap();
    let run = w
        .read(|| ask_run_usage(&w, "r", "saved-orphan"))
        .data
        .unwrap();
    assert_eq!(run.total.totals, Default::default());
    assert!(run.total.incomplete);
}

/// A lane of `origin` whose thread is `thread`, with one saved root run `root`.
fn open_lane(w: &World, origin: &str, thread: &str, root: &str) {
    use storage::lanes::{LaneBrief, LanePolicy, LaneWorkspaceDeclaration, NewLane};
    let writer = w.store.handle();
    writer
        .create_lane(NewLane {
            lane_id: format!("lane-of-{thread}"),
            thread_id: thread.into(),
            origin_thread_id: origin.into(),
            origin_run_id: "root-1".into(),
            creation_key: format!("open-{thread}"),
            brief: LaneBrief {
                objective: "work".into(),
                inputs: vec![],
                deliverables: vec!["artifact".into()],
                acceptance_criteria: vec!["test".into()],
                constraints: vec![],
                workspace: LaneWorkspaceDeclaration {
                    branch: None,
                    worktree: None,
                    notes: None,
                },
                report_policy: LanePolicy::Attached,
                verification_requirements: Default::default(),
            },
            start_seed: "seed".into(),
            project_id: None,
            project_root: Some("/repo".into()),
            title: None,
            at_ns: 1,
        })
        .unwrap();
    writer
        .upsert_run_context(&run_row(root, None, thread))
        .unwrap();
    writer
        .record_usage_requests(vec![request_of(
            &format!("q-{root}"),
            Some(root),
            Some(0.5),
            now_ns(),
        )])
        .unwrap();
}

// Given: thread `t` opened a lane that spent $0.50, and the lane is then detached
// When: the usage of `t`, of another thread and of the lane thread itself is read
// Then: the lane stays in what `t` opened (it is not in `total`, and not in another thread's)
//       even though nobody manages it any more
#[test]
fn a_thread_reports_the_lanes_it_opened_even_after_they_are_detached() {
    use storage::lane_management::{
        LaneAttachGuard, LaneManagementAction, LaneManagementActor, LaneManagementRequest,
    };
    let w = seeded_world(now_ns());
    open_lane(&w, "t", "lane-t", "lane-root");
    let lanes_of = |id: &str, thread: &str| {
        let usage = w.read(|| ask_thread_usage(&w, id, thread)).data.unwrap();
        (usage.lanes, usage.total)
    };

    let (lanes, total) = lanes_of("opened", "t");
    assert_eq!(lanes.lanes, 1);
    assert_eq!(lanes.total.totals.requests, 1);
    assert_eq!(lanes.total.totals.recorded_cost_micro_usd, 500_000);
    assert_eq!(
        total.totals.requests, 4,
        "the lane is not in the thread's own total"
    );
    assert_eq!(lanes_of("other", "other").0.lanes, 0);
    assert_eq!(lanes_of("itself", "lane-t").0.lanes, 0);

    w.store
        .handle()
        .apply_lane_management_transition(
            LaneManagementRequest {
                operation_id: "detach".into(),
                lane_id: "lane-of-lane-t".into(),
                expected_management_revision: 1,
                action: LaneManagementAction::Detach,
            },
            LaneManagementActor::User,
            Some(LaneAttachGuard {
                pinned: false,
                archived: false,
            }),
            2,
        )
        .unwrap();
    let (lanes, _) = lanes_of("detached", "t");
    assert_eq!(lanes.lanes, 1);
    assert_eq!(lanes.total.totals.recorded_cost_micro_usd, 500_000);
}

// Given: thread `t` opened a lane that spent $0.50, and a person then closes it (the close
//        that schedules its archive)
// When: the usage of `t` is read before and after the close
// Then: the closed lane's cost stays in what `t` opened
#[test]
fn a_closed_lane_keeps_its_cost_in_the_thread_that_opened_it() {
    use storage::lane_control::{CloseLane, LaneCloseKind, LaneCloser};
    let w = seeded_world(now_ns());
    open_lane(&w, "t", "lane-c", "lane-c-root");
    let lanes_of = |id: &str| w.read(|| ask_thread_usage(&w, id, "t")).data.unwrap().lanes;
    let before = lanes_of("before");
    assert_eq!(before.lanes, 1);
    assert_eq!(before.total.totals.recorded_cost_micro_usd, 500_000);

    let writer = w.store.handle();
    let context = writer.lane_close_context("lane-of-lane-c".into()).unwrap();
    writer
        .close_lane(CloseLane {
            closer: LaneCloser::Human {
                surface: "gui".into(),
                client_id: None,
            },
            kind: LaneCloseKind::HumanClosed,
            lane_id: context.lane_id,
            ready_seq: None,
            expected_management_revision: context.management_revision,
            expected_request_revision: context.request_revision,
            note: "done".into(),
            verification_id: None,
            at_ns: 3,
        })
        .unwrap();
    assert!(
        writer
            .current_lane_close("lane-of-lane-c".into())
            .unwrap()
            .is_some(),
        "the lane is closed"
    );
    assert_eq!(lanes_of("after"), before);
}

/// The profile `main` prices `model-a` at `input` dollars per million input tokens and
/// $10 per million output tokens.
fn priced(input: f64) -> recorder::pricing::UsagePricing {
    let entry = config::ModelEntryConfig {
        input_price: Some(input),
        output_price: Some(10.0),
        ..config::ModelEntryConfig::enabled("model-a")
    };
    let profile = config::ProviderProfileConfig {
        models: vec![entry],
        ..Default::default()
    };
    recorder::pricing::UsagePricing::new([("main".to_owned(), profile)].into(), None)
}

#[test]
fn a_summary_prices_the_ledger_at_the_prices_of_the_moment_it_begins() {
    let pricing = std::sync::Arc::new(std::sync::RwLock::new(priced(1.0)));
    let w = world(|parts| Areas {
        diagnostics: DiagnosticsArea::from_parts(
            parts.tasks,
            parts.projection.source("diagnostics").unwrap(),
            parts.database,
            parts.runtime,
            &parts.storage,
            90,
            pricing.clone(),
        ),
        ..Default::default()
    });
    let mut first = record("r1", "model-a", Some(0.5), true, UsageStatus::Ok);
    first.ttft_ms = Some(120);
    let mut second = record("r2", "model-a", Some(0.25), true, UsageStatus::Ok);
    second.ttft_ms = Some(80);
    let unpriced = record("r3", "model-b", None, true, UsageStatus::Ok);
    let writer = w.store.handle();
    writer
        .record_usage_requests(vec![first, second, unpriced])
        .unwrap();
    writer.flush_usage_now().unwrap();

    // Each model-a request: 100 × $1 + 10 × $10 per million = $0.0002.
    let before = w
        .read(|| usage(&w, "before", UsageRange::AllTime))
        .data
        .unwrap();
    let current = before.totals.current.clone().expect("the summary prices");
    assert_eq!(current.cost_micro_usd, 400);
    assert_eq!((current.unpriced_tokens, current.approx_requests), (110, 0));
    assert_eq!(before.totals.recorded_cost_micro_usd, 750_000);
    assert_eq!(
        (before.totals.ttft_sum_ms, before.totals.ttft_count),
        (200, 2)
    );
    assert_eq!(
        before.models[0]
            .totals
            .current
            .as_ref()
            .unwrap()
            .cost_micro_usd,
        400
    );

    // The prices change: the next read prices at $3 (100 × $3 + 10 × $10 = $0.0004 each),
    // while what the ledger recorded does not move.
    *pricing.write().unwrap() = priced(3.0);
    let after = w
        .read(|| usage(&w, "after", UsageRange::AllTime))
        .data
        .unwrap();
    assert_eq!(after.totals.current.unwrap().cost_micro_usd, 800);
    assert_eq!(after.totals.recorded_cost_micro_usd, 750_000);
}

fn usage_filtered(
    w: &World,
    id: &str,
    filter: UsageFilter,
) -> Result<ReadOutcome<UsageSummary>, WorkbenchError> {
    match w.query(Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(
        GetUsageSummary {
            operation_id: operation(id),
            range: UsageRange::AllTime,
            filter,
        },
    )))? {
        QueryReply::Diagnostics(DiagnosticsReply::Usage(outcome)) => Ok(*outcome),
        other => panic!("{other:?}"),
    }
}

fn live_filtered(
    w: &World,
    id: &str,
    filter: UsageFilter,
) -> Result<ReadOutcome<LiveUsage>, WorkbenchError> {
    live_in(w, id, UsageRange::AllTime, filter)
}

fn live_in(
    w: &World,
    id: &str,
    range: UsageRange,
    filter: UsageFilter,
) -> Result<ReadOutcome<LiveUsage>, WorkbenchError> {
    match w.query(Query::Diagnostics(DiagnosticsQuery::GetLiveUsage(
        GetLiveUsage {
            operation_id: operation(id),
            range,
            filter,
        },
    )))? {
        QueryReply::Diagnostics(DiagnosticsReply::LiveUsage(outcome)) => Ok(*outcome),
        other => panic!("{other:?}"),
    }
}

/// A ledger of two threads in two projects. Four requests are recent; two are a hundred
/// days old and rolled up into days, which keep their project but not their thread.
///
/// | request | run | project | model | role | purpose |
/// |---|---|---|---|---|---|
/// | recent-1 | root-1 (thread t) | p1 | model-a | Worker | |
/// | recent-2 | child-1 (thread t) | p1 | model-b | Reviewer | |
/// | recent-3 | root-o (thread other) | p2 | model-a | Worker | |
/// | recent-4 | none | | model-a | Worker | title |
/// | old-1 | root-1 | p1 | model-a | Worker | |
/// | old-2 | root-o | p2 | model-a | Worker | |
fn filtered_world() -> World {
    filtered_world_keeping(90)
}

/// The same ledger on a host that rolls requests up after `retention_days` (0: never), so
/// the two old requests stay in detail when that is more than a hundred days.
fn filtered_world_keeping(retention_days: u32) -> World {
    let w = diagnostics_world_stored(retention_days, |config| {
        config.usage_retention_days = retention_days;
    });
    let writer = w.store.handle();
    let created = now_ns();
    // The retained requests take their project from the thread that owns the run; only the
    // rolled-up days take it from the attribution below.
    for (thread, project) in [("t", "p1"), ("other", "p2")] {
        let mut row = thread_row(thread, created);
        row.project_id = Some(project.into());
        writer.upsert_thread_runtime(&row).unwrap();
    }
    for run in [
        run_row("root-1", None, "t"),
        run_row("child-1", Some("root-1"), "t"),
        run_row("root-o", None, "other"),
    ] {
        writer.upsert_run_context(&run).unwrap();
    }
    let attribution = |run: &str, thread: &str, project: &str| storage::usage::RunAttribution {
        run_id: run.into(),
        thread_id: thread.into(),
        project_id: Some(project.into()),
    };
    assert!(writer.try_attribute_usage_runs(vec![
        attribution("root-1", "t", "p1"),
        attribution("child-1", "t", "p1"),
        attribution("root-o", "other", "p2"),
    ]));
    let at = now_ns();
    let old = at - 100 * DAY_NS;
    let with = |id: &str, run: Option<&str>, model: &str, role: &str, at_ns: i64| {
        let mut one = request_of(id, run, Some(1.0), at_ns);
        one.model = model.into();
        one.role = Some(role.into());
        one
    };
    let mut title = with("recent-4", None, "model-a", "Worker", at);
    title.purpose = Some("title".into());
    writer
        .record_usage_requests(vec![
            with("recent-1", Some("root-1"), "model-a", "Worker", at),
            with("recent-2", Some("child-1"), "model-b", "Reviewer", at),
            with("recent-3", Some("root-o"), "model-a", "Worker", at),
            title,
            with("old-1", Some("root-1"), "model-a", "Worker", old),
            with("old-2", Some("root-o"), "model-a", "Worker", old),
        ])
        .unwrap();
    writer.flush_usage_now().unwrap();
    writer.checkpoint_now().unwrap();
    w
}

fn only(set: impl FnOnce(&mut UsageFilter)) -> UsageFilter {
    let mut filter = UsageFilter::default();
    set(&mut filter);
    filter
}

#[test]
fn a_summary_counts_the_rows_the_filter_names_and_lists_what_it_could_name() {
    let w = filtered_world();
    let ask = |id: &str, filter: UsageFilter| {
        w.read(|| usage_filtered(&w, id, filter.clone()))
            .data
            .expect("the summary is read")
    };
    let requests = |summary: &UsageSummary| summary.totals.requests;
    let project = |id: &str| only(|f| f.project = Some(ProjectId::new(id).unwrap()));
    let thread = |id: &str| only(|f| f.thread = Some(ThreadId::new(id).unwrap()));

    let all = ask("all", UsageFilter::default());
    assert_eq!(
        requests(&all),
        6,
        "four retained requests and two rolled-up"
    );
    assert_eq!(all.rolled_up_requests_excluded, 0);
    let facets = all.facets.clone();
    assert_eq!(
        facets
            .models
            .iter()
            .map(|m| (m.provider.as_str(), m.model.as_str()))
            .collect::<Vec<_>>(),
        [("main", "model-a"), ("main", "model-b")]
    );
    assert_eq!(facets.roles, ["Reviewer", "Worker"]);
    assert_eq!(facets.purposes, ["title"]);
    let projects: Vec<_> = facets.projects.iter().map(ProjectId::as_str).collect();
    assert_eq!(
        projects,
        ["p1", "p2"],
        "rolled-up days name their project too"
    );

    // A project is a column of a request and of a rolled-up day alike.
    assert_eq!(requests(&ask("p1", project("p1"))), 3);
    assert_eq!(requests(&ask("p2", project("p2"))), 2);
    // The role, the model and the purpose likewise.
    assert_eq!(
        requests(&ask("role", only(|f| f.role = Some("Reviewer".into())))),
        1
    );
    assert_eq!(
        requests(&ask("title", only(|f| f.purpose = Some("title".into())))),
        1
    );
    let model_b = ask(
        "model-b",
        only(|f| {
            f.provider = Some("main".into());
            f.model = Some("model-b".into());
        }),
    );
    assert_eq!(requests(&model_b), 1);
    assert_eq!(model_b.models.len(), 1);
    assert_eq!(
        model_b.facets, facets,
        "a filter does not shrink its own choices"
    );

    // A thread is its runs, retained requests only: its rolled-up days are left out and
    // counted, not shared out.
    let t = ask("t", thread("t"));
    assert_eq!(requests(&t), 2);
    assert_eq!(t.rolled_up_requests_excluded, 2);
    assert_eq!(requests(&ask("other", thread("other"))), 1);
    assert_eq!(
        t.totals.recorded_cost_micro_usd, 2_000_000,
        "no cost of a rolled-up day is in a thread"
    );

    // The conditions are all required, and the daily rows left out say which.
    let both = ask(
        "t-and-p2",
        only(|f| {
            f.thread = Some(ThreadId::new("t").unwrap());
            f.project = Some(ProjectId::new("p2").unwrap());
        }),
    );
    assert_eq!(requests(&both), 0);
    assert_eq!(
        both.rolled_up_requests_excluded, 1,
        "only the rolled-up day of project p2 matches the other conditions"
    );
    assert_eq!(both.facets, facets);
    let nothing = ask("nothing", only(|f| f.model = Some("model-z".into())));
    assert_eq!(nothing.totals.requests, 0);
    assert_eq!(nothing.totals.recorded_cost_micro_usd, 0);
    assert_eq!(nothing.facets, facets);

    // The same operation id under another filter is another question.
    let clash = usage_filtered(&w, "t", project("p1"));
    assert_eq!(clash.unwrap_err().code, ErrorCode::Conflict);
}

#[test]
fn the_live_usage_counts_the_filtered_rows_in_each_window() {
    let w = filtered_world();
    let ask = |id: &str, filter: UsageFilter| {
        w.read(|| live_filtered(&w, id, filter.clone()))
            .data
            .expect("the live usage is read")
    };
    let all = ask("all", UsageFilter::default());
    assert_eq!((all.today.requests, all.month.requests), (4, 4));

    let reviewer = ask("role", only(|f| f.role = Some("Reviewer".into())));
    assert_eq!((reviewer.today.requests, reviewer.month.requests), (1, 1));
    assert_eq!(reviewer.minutes.iter().map(|m| m.requests).sum::<u64>(), 1);

    let thread = ask("t", only(|f| f.thread = Some(ThreadId::new("t").unwrap())));
    assert_eq!(thread.today.requests, 2);
    let project = ask(
        "p2",
        only(|f| f.project = Some(ProjectId::new("p2").unwrap())),
    );
    assert_eq!(project.month.requests, 1);
    let none = ask("none", only(|f| f.model = Some("model-z".into())));
    assert_eq!(none.today.requests + none.month.requests, 0);
    assert!(none.validate().is_ok());

    let clash = live_filtered(&w, "t", UsageFilter::default());
    assert_eq!(clash.unwrap_err().code, ErrorCode::Conflict);
}

// Given: a ledger that keeps detail more than 90 days (365, and 0: never rolls up)
// When: a thread is chosen, and a project is chosen without one
// Then: only the thread's last 90 local days count and the older detail it leaves out is
//       said apart from rolled-up days; a project counts the old detail as it is
#[test]
fn a_thread_counts_the_last_ninety_days_of_detail_and_nothing_else_does() {
    for retention in [365, 0] {
        let w = filtered_world_keeping(retention);
        let ask = |id: &str, filter: UsageFilter| {
            w.read(|| usage_filtered(&w, id, filter.clone()))
                .data
                .expect("the summary is read")
        };
        let thread = |id: &str| only(|f| f.thread = Some(ThreadId::new(id).unwrap()));

        let all = ask("all", UsageFilter::default());
        assert_eq!(all.totals.requests, 6, "retention {retention}: all detail");
        assert_eq!(
            (all.rolled_up_requests_excluded, all.older_requests_excluded),
            (0, 0)
        );

        let t = ask("t", thread("t"));
        assert_eq!(t.totals.requests, 2, "retention {retention}");
        assert_eq!(t.totals.recorded_cost_micro_usd, 2_000_000);
        assert_eq!(
            t.older_requests_excluded, 1,
            "old-1 is too old for a thread"
        );
        assert_eq!(t.rolled_up_requests_excluded, 0, "nothing was rolled up");
        let other = ask("other", thread("other"));
        assert_eq!(
            (other.totals.requests, other.older_requests_excluded),
            (1, 1)
        );

        let p1 = ask(
            "p1",
            only(|f| f.project = Some(ProjectId::new("p1").unwrap())),
        );
        assert_eq!(p1.totals.requests, 3, "a project keeps the old detail");
        assert_eq!(p1.older_requests_excluded, 0);
        let both = ask(
            "both",
            only(|f| {
                f.thread = Some(ThreadId::new("t").unwrap());
                f.project = Some(ProjectId::new("p1").unwrap());
            }),
        );
        assert_eq!(both.totals.requests, 2);
        assert_eq!(
            both.older_requests_excluded, 1,
            "old-1 matches both conditions of the question; old-2 is another thread's"
        );
        let neither = ask(
            "neither",
            only(|f| {
                f.thread = Some(ThreadId::new("t").unwrap());
                f.project = Some(ProjectId::new("p2").unwrap());
            }),
        );
        assert_eq!(
            (neither.totals.requests, neither.older_requests_excluded),
            (0, 0),
            "no request of thread t is in project p2, old or not"
        );
    }

    let rolled = filtered_world_keeping(90);
    let t = rolled
        .read(|| {
            usage_filtered(
                &rolled,
                "t",
                only(|f| f.thread = Some(ThreadId::new("t").unwrap())),
            )
        })
        .data
        .unwrap();
    assert_eq!(
        (t.rolled_up_requests_excluded, t.older_requests_excluded),
        (2, 0),
        "what the roll-up took is not older detail"
    );
}

// Given: an All time period over a ledger whose oldest day is a hundred days back
// When: the figures are narrowed by a role that only recent requests have
// Then: the period still begins at the oldest day of the ledger
#[test]
fn an_all_time_period_begins_where_the_ledger_does_whatever_the_filter_counts() {
    for retention in [365, 90] {
        let w = filtered_world_keeping(retention);
        let ask = |id: &str, filter: UsageFilter| {
            w.read(|| usage_filtered(&w, id, filter.clone()))
                .data
                .expect("the summary is read")
        };
        let all = ask("all", UsageFilter::default());
        let reviewer = ask("role", only(|f| f.role = Some("Reviewer".into())));
        assert_eq!(reviewer.totals.requests, 1);
        assert_eq!(
            reviewer.from_day, all.from_day,
            "retention {retention}: the days of the figures do not move with the filter"
        );
        assert_ne!(reviewer.from_day, reviewer.to_day);
        assert_eq!(
            ask("none", only(|f| f.model = Some("model-z".into()))).from_day,
            all.from_day
        );
    }
}

// Given: a Live read in one period / When: the same operation id asks for another period
// Then: it is another question, and today still counts in the shortest period
#[test]
fn the_live_usage_is_asked_for_a_period_and_a_period_is_part_of_the_question() {
    let w = filtered_world();
    let today = w
        .read(|| live_in(&w, "p", UsageRange::Today, UsageFilter::default()))
        .data
        .expect("the live usage is read");
    assert_eq!(today.today.requests, 4);
    assert!(
        today.today.current.is_some() && today.month.current.is_some(),
        "the live totals are priced as well"
    );
    let clash = live_in(&w, "p", UsageRange::Last30Days, UsageFilter::default());
    assert_eq!(clash.unwrap_err().code, ErrorCode::Conflict);
}

// ---- the request log ----------------------------------------------------------------

use workbench_protocol::ids::PageCursor;
use workbench_protocol::namespaces::diagnostics::{
    GetUsageRequests, UsageContextSource, UsageRequestPage, UsageRequestStatus,
};

struct Log<'a> {
    w: &'a World,
    range: UsageRange,
    filter: UsageFilter,
    run: Option<&'a str>,
    status: UsageRequestStatus,
}

impl<'a> Log<'a> {
    fn new(w: &'a World) -> Self {
        Self {
            w,
            range: UsageRange::AllTime,
            filter: UsageFilter::default(),
            run: None,
            status: UsageRequestStatus::All,
        }
    }

    fn ask(
        &self,
        id: &str,
        cursor: Option<&PageCursor>,
        limit: u32,
    ) -> Result<ReadOutcome<UsageRequestPage>, WorkbenchError> {
        match self
            .w
            .query(Query::Diagnostics(DiagnosticsQuery::ListUsageRequests(
                GetUsageRequests {
                    operation_id: operation(id),
                    range: self.range,
                    filter: self.filter.clone(),
                    run: self.run.map(|run| RunId::new(run).unwrap()),
                    status: self.status,
                    page: PageRequest {
                        cursor: cursor.cloned(),
                        limit,
                    },
                },
            )))? {
            QueryReply::Diagnostics(DiagnosticsReply::UsageRequests(outcome)) => Ok(*outcome),
            other => panic!("{other:?}"),
        }
    }

    fn page(&self, id: &str, cursor: Option<&PageCursor>, limit: u32) -> UsageRequestPage {
        self.w
            .read(|| self.ask(id, cursor, limit))
            .data
            .expect("the page is read")
    }

    /// Every request id of the log, newest first, read `limit` at a time.
    fn ids(&self, name: &str, limit: u32) -> Vec<String> {
        let mut ids = Vec::new();
        let mut cursor = None;
        for n in 0.. {
            let page = self.page(&format!("{name}-{n}"), cursor.as_ref(), limit);
            ids.extend(page.items.iter().map(|item| item.request_id.clone()));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        ids
    }
}

// Given: six retained requests, four of them in the same instant / When: the log is read
//        two (and then four) at a time / Then: it is newest first, ties go by id, no page
//        repeats or skips a row and the end has no cursor
#[test]
fn the_request_log_is_newest_first_and_a_page_never_repeats_or_skips_a_row() {
    let w = filtered_world_keeping(365);
    let log = Log::new(&w);
    let expected = [
        "recent-4", "recent-3", "recent-2", "recent-1", "old-2", "old-1",
    ];
    assert_eq!(log.ids("two", 2), expected);
    assert_eq!(log.ids("four", 4), expected);
    assert_eq!(log.ids("all", 200), expected);
    let first = log.page("first", None, 4);
    assert!(first.next_cursor.is_some());
    assert!(log.page("whole", None, 6).next_cursor.is_none());
}

// Given: the same ledger on a host that rolled the two old requests up
// Then: the log lists the retained requests only
#[test]
fn a_rolled_up_day_is_not_listed_as_a_request() {
    let w = filtered_world_keeping(90);
    assert_eq!(
        Log::new(&w).ids("log", 50),
        ["recent-4", "recent-3", "recent-2", "recent-1"]
    );
}

// Given: a ledger with a thread, a project, a model, a role, a purpose and a run
// When: the log is read under each condition / Then: it lists exactly the requests the
//       summary counts for that condition (the thread's last 90 days included)
#[test]
fn the_log_applies_the_conditions_of_the_summary() {
    let w = filtered_world_keeping(365);
    let conditions: Vec<(&str, UsageFilter)> = vec![
        (
            "thread",
            only(|f| f.thread = Some(ThreadId::new("t").unwrap())),
        ),
        (
            "other-thread",
            only(|f| f.thread = Some(ThreadId::new("other").unwrap())),
        ),
        (
            "project",
            only(|f| f.project = Some(ProjectId::new("p1").unwrap())),
        ),
        ("model", only(|f| f.model = Some("model-b".into()))),
        ("role", only(|f| f.role = Some("Reviewer".into()))),
        ("purpose", only(|f| f.purpose = Some("title".into()))),
        (
            "thread and project",
            only(|f| {
                f.thread = Some(ThreadId::new("t").unwrap());
                f.project = Some(ProjectId::new("p2").unwrap());
            }),
        ),
        (
            "nothing matches",
            only(|f| f.model = Some("model-z".into())),
        ),
    ];
    for (name, filter) in conditions {
        let counted = w
            .read(|| usage_filtered(&w, name, filter.clone()))
            .data
            .unwrap()
            .totals
            .requests;
        let mut log = Log::new(&w);
        log.filter = filter;
        let listed = log.ids(name, 2);
        assert_eq!(listed.len() as u64, counted, "{name}: {listed:?}");
    }
    let mut log = Log::new(&w);
    log.filter = only(|f| f.thread = Some(ThreadId::new("t").unwrap()));
    assert_eq!(
        log.ids("t", 50),
        ["recent-2", "recent-1"],
        "old-1 is older than a thread's 90 days"
    );
    let mut log = Log::new(&w);
    log.run = Some("child-1");
    assert_eq!(log.ids("run", 50), ["recent-2"], "the run alone");
    log.filter = only(|f| f.model = Some("model-a".into()));
    assert!(log.ids("run-and-model", 50).is_empty());
    let mut today = Log::new(&w);
    today.range = UsageRange::Today;
    assert_eq!(
        today.ids("today", 50),
        ["recent-4", "recent-3", "recent-2", "recent-1"]
    );
}

// Given: a failed attempt, one with a context the provider reported and one that reported
//        no usage / Then: Failed lists the failed attempt only, with its reason, and the
//        context says where it comes from
#[test]
fn a_request_carries_its_outcome_its_costs_and_the_source_of_its_context() {
    let pricing = std::sync::Arc::new(std::sync::RwLock::new(priced(1.0)));
    let w = world(|parts| Areas {
        diagnostics: DiagnosticsArea::from_parts(
            parts.tasks,
            parts.projection.source("diagnostics").unwrap(),
            parts.database,
            parts.runtime,
            &parts.storage,
            90,
            pricing.clone(),
        ),
        ..Default::default()
    });
    let at = now_ns();
    let mut failed = request_of("failed", Some("run-a"), None, at - 4);
    failed.status = UsageStatus::Failed;
    failed.failure = Some("Timeout".into());
    // As the recorder writes a failed attempt: flagged as reported, zero tokens, no cost.
    failed.input_tokens = 0;
    failed.output_tokens = 0;
    let mut reported = request_of("reported", Some("run-a"), Some(0.0005), at - 3);
    reported.context_tokens = Some(12_345);
    reported.reasoning_tokens = Some(4);
    reported.ttft_ms = Some(200);
    reported.duration_ms = 1_000;
    let ok = request_of("ok", Some("run-a"), Some(0.0005), at - 2);
    let mut silent = request_of("silent", Some("run-a"), None, at - 1);
    silent.usage_reported = false;
    silent.input_tokens = 0;
    silent.output_tokens = 0;
    let mut failed_with_context = request_of("failed-context", Some("run-a"), None, at);
    failed_with_context.status = UsageStatus::Failed;
    failed_with_context.context_tokens = Some(777);
    failed_with_context.input_tokens = 0;
    failed_with_context.output_tokens = 0;
    let mut zero = request_of("zero", Some("run-a"), Some(0.0), at - 5);
    zero.input_tokens = 0;
    zero.output_tokens = 0;
    let writer = w.store.handle();
    writer
        .record_usage_requests(vec![
            failed,
            reported,
            ok,
            silent,
            failed_with_context,
            zero,
        ])
        .unwrap();
    writer.flush_usage_now().unwrap();

    let mut log = Log::new(&w);
    let page = log.page("all", None, 50);
    let by = |id: &str| {
        page.items
            .iter()
            .find(|item| item.request_id == id)
            .unwrap()
    };
    let reported = by("reported");
    assert_eq!(reported.usage.recorded_cost_micro_usd, 500);
    // 100 × $1 + 10 × $10 per million.
    assert_eq!(reported.usage.current.as_ref().unwrap().cost_micro_usd, 200);
    assert_eq!(reported.tokens_per_second_x10, Some(100));
    assert_eq!((reported.ttft_ms, reported.duration_ms), (Some(200), 1_000));
    assert_eq!(reported.reasoning_tokens, Some(4));
    let context = reported.context.unwrap();
    assert_eq!(
        (context.tokens, context.source),
        (12_345, UsageContextSource::ProviderContext)
    );
    let context = by("ok").context.unwrap();
    assert_eq!(
        (context.tokens, context.source),
        (100, UsageContextSource::ReportedInput),
        "no report of the context: the input the provider reported, cache included"
    );
    assert!(
        by("silent").context.is_none(),
        "a placeholder zero is not a measurement"
    );
    assert!(!by("silent").usage_reported);
    assert_eq!(by("silent").usage.unreported_requests, 1);
    assert!(by("failed").context.is_none());
    assert_eq!(by("failed").failure.as_deref(), Some("Timeout"));
    assert_eq!(
        by("failed-context").context.map(|context| context.tokens),
        Some(777),
        "a failed attempt shows the context it reported"
    );
    assert_eq!(by("failed").run.as_ref().map(RunId::as_str), Some("run-a"));

    // A failed attempt reported nothing: its zeros are not a measured zero, which a request
    // that did report zero tokens is.
    for id in ["failed", "failed-context"] {
        let item = by(id);
        assert!(!item.usage_reported, "{id}");
        assert_eq!(item.usage.unreported_requests, 1, "{id}");
        assert_eq!(item.usage.unpriced_tokens, 0, "{id}");
        assert_eq!(
            item.usage.current.as_ref().unwrap().priced_requests,
            0,
            "{id}"
        );
        assert_eq!(item.tokens_per_second_x10, None, "{id}");
    }
    let zero = by("zero");
    assert!(zero.usage_reported);
    assert_eq!(zero.usage.unreported_requests, 0);
    assert_eq!(zero.usage.recorded_cost_micro_usd, 0);
    assert_eq!(zero.usage.current.as_ref().unwrap().priced_requests, 1);

    log.status = UsageRequestStatus::Failed;
    let failed = log.page("failed", None, 50);
    assert_eq!(
        failed
            .items
            .iter()
            .map(|item| (item.request_id.as_str(), item.failed))
            .collect::<Vec<_>>(),
        [("failed-context", true), ("failed", true)]
    );
}

// Given: the first page and its cursor / When: the cursor is used for other conditions,
//        is made up, or the same page is asked for again / Then: another condition or a
//        cursor never issued is a Conflict, and the same id asks the same page
#[test]
fn a_cursor_belongs_to_its_conditions_and_the_same_page_is_answered_again() {
    let w = filtered_world_keeping(365);
    let log = Log::new(&w);
    let first = log.page("first", None, 2);
    let cursor = first.next_cursor.clone().unwrap();

    let mut failed = Log::new(&w);
    failed.status = UsageRequestStatus::Failed;
    assert_eq!(
        failed
            .ask("other-status", Some(&cursor), 2)
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    let mut narrowed = Log::new(&w);
    narrowed.filter = only(|f| f.model = Some("model-a".into()));
    assert_eq!(
        narrowed
            .ask("other-filter", Some(&cursor), 2)
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    let mut range = Log::new(&w);
    range.range = UsageRange::Today;
    assert_eq!(
        range.ask("other-range", Some(&cursor), 2).unwrap_err().code,
        ErrorCode::Conflict
    );
    let made_up = PageCursor::new("never-issued").unwrap();
    assert_eq!(
        log.ask("made-up", Some(&made_up), 2).unwrap_err().code,
        ErrorCode::Conflict
    );

    let second = log.page("second", Some(&cursor), 2);
    assert_eq!(
        log.page("second", Some(&cursor), 2),
        second,
        "the same id and request is the same page"
    );
    assert_eq!(
        log.ask("second", Some(&cursor), 3).unwrap_err().code,
        ErrorCode::Conflict,
        "the same id with another page size is another request"
    );
    assert_ne!(first.items, second.items);
    assert_eq!(
        log.ask("bad-size", None, 0).unwrap_err().code,
        ErrorCode::InvalidRequest
    );
}

// Given: a first page and its cursor / When: a newer request is recorded before the next
//        page is read / Then: the next page continues below the cursor, with no repeat
#[test]
fn a_request_recorded_between_two_pages_does_not_move_the_next_page() {
    let w = filtered_world_keeping(365);
    let log = Log::new(&w);
    let first = log.page("first", None, 2);
    let writer = w.store.handle();
    writer
        .record_usage_requests(vec![request_of(
            "newer",
            Some("root-1"),
            Some(1.0),
            now_ns(),
        )])
        .unwrap();
    writer.flush_usage_now().unwrap();
    let second = log.page("second", first.next_cursor.as_ref(), 2);
    let ids: Vec<&str> = first
        .items
        .iter()
        .chain(&second.items)
        .map(|item| item.request_id.as_str())
        .collect();
    assert_eq!(ids, ["recent-4", "recent-3", "recent-2", "recent-1"]);
    assert_eq!(log.page("fresh", None, 1).items[0].request_id, "newer");
}

// Given: a ledger whose runs belong to threads by the runs' own records, with the ledger's
//        attribution table left empty (the runtime does not write it)
// When: the log is read unfiltered and under a thread / Then: every row names the thread its
//       run belongs to, a request without a run names none, and the thread filter lists the
//       same rows the rows name
#[test]
fn a_row_names_the_thread_its_run_belongs_to_without_the_attribution_table() {
    let w = diagnostics_world_stored(365, |config| config.usage_retention_days = 365);
    let writer = w.store.handle();
    let created = now_ns();
    for thread in ["t", "other"] {
        writer
            .upsert_thread_runtime(&thread_row(thread, created))
            .unwrap();
    }
    for run in [
        run_row("root-1", None, "t"),
        run_row("child-1", Some("root-1"), "t"),
        run_row("root-o", None, "other"),
    ] {
        writer.upsert_run_context(&run).unwrap();
    }
    let at = now_ns();
    writer
        .record_usage_requests(vec![
            request_of("loose", None, Some(1.0), at),
            request_of("of-other", Some("root-o"), Some(1.0), at - 1),
            request_of("of-child", Some("child-1"), Some(1.0), at - 2),
            request_of("of-root", Some("root-1"), Some(1.0), at - 3),
            request_of("unknown-run", Some("run-nowhere"), Some(1.0), at - 4),
        ])
        .unwrap();
    writer.flush_usage_now().unwrap();

    let log = Log::new(&w);
    let threads: Vec<(String, Option<String>)> = log
        .page("all", None, 50)
        .items
        .into_iter()
        .map(|item| {
            (
                item.request_id,
                item.thread.map(|thread| thread.to_string()),
            )
        })
        .collect();
    let named = |id: &str, thread: Option<&str>| (id.to_owned(), thread.map(str::to_owned));
    assert_eq!(
        threads,
        [
            named("loose", None),
            named("of-other", Some("other")),
            named("of-child", Some("t")),
            named("of-root", Some("t")),
            named("unknown-run", None),
        ]
    );

    let mut under_t = Log::new(&w);
    under_t.filter = only(|f| f.thread = Some(ThreadId::new("t").unwrap()));
    let page = under_t.page("t", None, 50);
    assert_eq!(
        page.items
            .iter()
            .map(|item| (
                item.request_id.as_str(),
                item.thread.as_ref().unwrap().as_str()
            ))
            .collect::<Vec<_>>(),
        [("of-child", "t"), ("of-root", "t")]
    );
    let counted = w
        .read(|| usage_filtered(&w, "summary-t", under_t.filter.clone()))
        .data
        .unwrap()
        .totals
        .requests;
    assert_eq!(counted, 2, "the summary counts what the log lists");
}

/// Two threads in two projects whose runs are known only by the canonical run ownership:
/// the usage attribution table is never written, as in the product.
///
/// | request | run | owner |
/// |---|---|---|
/// | recent-1 | root-1 (root of thread t) | p1 |
/// | recent-2 | child-1 (saved child of root-1) | p1 |
/// | recent-3 | root-o (root of thread other) | p2 |
/// | recent-4 | none | Unknown |
/// | recent-5 | ledger-child (known only from the ledger, child of root-o) | p2 |
/// | recent-6 | stray (no saved run, no parent: no thread owns it) | Unknown |
fn canonical_world() -> World {
    canonical_world_timed(|_| None)
}

/// [`canonical_world`] whose requests observed the first-token time `ttft` gives by request id
/// (and a duration ten times as long).
fn canonical_world_timed(ttft: impl Fn(&str) -> Option<u64>) -> World {
    let w = diagnostics_world_keeping(90);
    let writer = w.store.handle();
    let created = now_ns();
    for (thread, project) in [("t", "p1"), ("other", "p2")] {
        let mut row = thread_row(thread, created);
        row.project_id = Some(project.into());
        writer.upsert_thread_runtime(&row).unwrap();
    }
    for run in [
        run_row("root-1", None, "t"),
        run_row("child-1", Some("root-1"), "t"),
        run_row("root-o", None, "other"),
    ] {
        writer.upsert_run_context(&run).unwrap();
    }
    let at = now_ns();
    let timed = |id: &str, run: Option<&str>| {
        let mut one = request_of(id, run, Some(1.0), at);
        if let Some(ms) = ttft(id) {
            one.ttft_ms = Some(ms);
            one.duration_ms = ms * 10;
        }
        one
    };
    let mut ledger_child = timed("recent-5", Some("ledger-child"));
    ledger_child.parent_run_id = Some("root-o".into());
    writer
        .record_usage_requests(vec![
            timed("recent-1", Some("root-1")),
            timed("recent-2", Some("child-1")),
            timed("recent-3", Some("root-o")),
            timed("recent-4", None),
            ledger_child,
            timed("recent-6", Some("stray")),
        ])
        .unwrap();
    writer.flush_usage_now().unwrap();
    writer.checkpoint_now().unwrap();
    w
}

// Given: a ledger whose runs are owned by threads only through the canonical run ownership
// When: a project is chosen in the summary, the live usage and the request log
// Then: all three count the same requests, root and child runs belong to their thread's
//       project, and a request no thread owns belongs to no project
#[test]
fn a_project_is_resolved_from_the_run_ownership_in_the_summary_the_live_usage_and_the_log() {
    let w = canonical_world();
    let project = |id: &str| only(|f| f.project = Some(ProjectId::new(id).unwrap()));
    for (id, requests, thread) in [
        ("p1", ["recent-2", "recent-1"], "t"),
        ("p2", ["recent-5", "recent-3"], "other"),
    ] {
        let summary = w
            .read(|| usage_filtered(&w, &format!("summary-{id}"), project(id)))
            .data
            .expect("the summary is read");
        assert_eq!(summary.totals.requests, 2, "summary of {id}");
        let live = w
            .read(|| live_filtered(&w, &format!("live-{id}"), project(id)))
            .data
            .expect("the live usage is read");
        assert_eq!(
            (live.today.requests, live.month.requests),
            (2, 2),
            "live of {id}"
        );
        let mut log = Log::new(&w);
        log.filter = project(id);
        let page = log.page(&format!("log-{id}"), None, 50);
        assert_eq!(
            page.items
                .iter()
                .map(|item| item.request_id.as_str())
                .collect::<Vec<_>>(),
            requests,
            "log of {id}"
        );
        assert!(
            page.items
                .iter()
                .all(|item| item.thread.as_ref().map(ThreadId::as_str) == Some(thread)),
            "every row of {id} shows the thread whose project it was counted under"
        );
    }

    let all = w
        .read(|| usage_filtered(&w, "summary-all", UsageFilter::default()))
        .data
        .expect("the summary is read");
    assert_eq!(all.totals.requests, 6);
    let projects: Vec<_> = all.facets.projects.iter().map(ProjectId::as_str).collect();
    assert_eq!(projects, ["p1", "p2"], "the choices come from the owners");
    let unknown = Log::new(&w).page("log-all", None, 50);
    let owner_of = |id: &str| {
        unknown
            .items
            .iter()
            .find(|item| item.request_id == id)
            .unwrap_or_else(|| panic!("{id} is listed"))
            .thread
            .clone()
    };
    assert_eq!(owner_of("recent-4"), None);
    assert_eq!(owner_of("recent-6"), None);
    assert_eq!(
        owner_of("recent-5").as_ref().map(ThreadId::as_str),
        Some("other")
    );
    assert_eq!(
        w.read(|| usage_filtered(&w, "summary-none", project("p3")))
            .data
            .expect("the summary is read")
            .totals
            .requests,
        0,
        "a project nothing belongs to counts nothing, the unowned requests included"
    );
}

fn analysis_filtered(
    w: &World,
    id: &str,
    filter: UsageFilter,
) -> Result<ReadOutcome<UsageAnalysis>, WorkbenchError> {
    match w.query(Query::Diagnostics(DiagnosticsQuery::GetUsageAnalysis(
        GetUsageAnalysis {
            operation_id: operation(id),
            range: UsageRange::AllTime,
            filter,
        },
    )))? {
        QueryReply::Diagnostics(DiagnosticsReply::UsageAnalysis(outcome)) => Ok(*outcome),
        other => panic!("{other:?}"),
    }
}

fn analysed(w: &World, id: &str, filter: UsageFilter) -> UsageAnalysis {
    w.read(|| analysis_filtered(w, id, filter.clone()))
        .data
        .expect("the analysis is read")
}

fn requests_in(dimension: &UsageGroups, key: &UsageGroupKey) -> Option<u64> {
    dimension
        .groups
        .iter()
        .find(|group| &group.key == key)
        .map(|group| group.totals.requests)
}

// Given: a ledger whose runs are owned by threads only through the canonical run ownership
// When: the analysis is read, whole and under a project
// Then: it counts what the summary counts, projects and threads follow the run ownership
//       (a request no thread owns is Unknown), and the filter narrows every dimension alike
#[test]
fn the_analysis_follows_the_run_ownership_and_counts_what_the_summary_counts() {
    let w = canonical_world();
    let analysis = analysed(&w, "analysis-all", UsageFilter::default());
    let summary = w
        .read(|| usage_filtered(&w, "summary-all", UsageFilter::default()))
        .data
        .expect("the summary is read");
    assert_eq!(analysis.totals, summary.totals);
    let value = |name: &str| UsageGroupKey::Value(name.to_owned());
    for (dimension, expected) in [
        (
            &analysis.projects,
            [
                (value("p1"), 2),
                (value("p2"), 2),
                (UsageGroupKey::Unknown, 2),
            ],
        ),
        (
            &analysis.threads,
            [
                (value("t"), 2),
                (value("other"), 2),
                (UsageGroupKey::Unknown, 2),
            ],
        ),
    ] {
        for (key, requests) in expected {
            assert_eq!(requests_in(dimension, &key), Some(requests), "{key:?}");
        }
        assert_eq!(requests_in(dimension, &UsageGroupKey::RolledUp), None);
    }

    let under_p1 = analysed(
        &w,
        "analysis-p1",
        only(|f| f.project = ProjectId::new("p1").ok()),
    );
    assert_eq!(under_p1.totals.requests, 2);
    assert_eq!(requests_in(&under_p1.threads, &value("t")), Some(2));
    assert_eq!(
        requests_in(&under_p1.threads, &UsageGroupKey::Unknown),
        None
    );
    assert_eq!(requests_in(&under_p1.projects, &value("p2")), None);
}

// Given: a ledger that keeps detail more than 90 days (365, and 0: never rolls up)
// When: the analysis is read whole, and under a thread
// Then: no named thread owns detail older than 90 local days, with or without a thread filter:
//       that detail is counted in the totals and under Rolled up, and a thread's figures are the
//       same in both reads
#[test]
fn a_named_thread_owns_the_last_ninety_days_in_the_analysis_with_or_without_a_filter() {
    for retention in [365, 0] {
        let w = filtered_world_keeping(retention);
        let all = analysed(&w, "analysis-all", UsageFilter::default());
        assert_eq!(all.totals.requests, 6, "retention {retention}: all detail");
        let thread = |name: &str| UsageGroupKey::Value(name.to_owned());
        assert_eq!(requests_in(&all.threads, &thread("t")), Some(2));
        assert_eq!(requests_in(&all.threads, &thread("other")), Some(1));
        assert_eq!(
            requests_in(&all.threads, &UsageGroupKey::RolledUp),
            Some(2),
            "old-1 and old-2 are older than a thread's window"
        );
        let counted: u64 = all
            .threads
            .groups
            .iter()
            .map(|group| group.totals.requests)
            .sum::<u64>()
            + all.threads.omitted_totals.requests;
        assert_eq!(counted, all.totals.requests);

        let under_t = analysed(
            &w,
            "analysis-t",
            only(|f| f.thread = Some(ThreadId::new("t").unwrap())),
        );
        assert_eq!(under_t.totals.requests, 2);
        assert_eq!(
            requests_in(&under_t.threads, &thread("t")),
            requests_in(&all.threads, &thread("t")),
            "the same thread, the same figures"
        );
        assert_eq!(
            requests_in(&under_t.threads, &UsageGroupKey::RolledUp),
            None
        );
    }
}

// Given: a ledger whose requests observed first-token times of 100, 300, 500, 700 and 900 ms (one
//        observed none), owned through the canonical run ownership
// When: the analysis is read whole and under a project
// Then: the percentiles rank the retained requests the filter counts, by nearest rank, for the
//       period and for each thread; the scatter has one point per request with a duration
#[test]
fn the_analysis_ranks_the_retained_requests_the_filter_counts() {
    use workbench_protocol::namespaces::diagnostics::{LatencyPoint, TtftQuantiles};
    let w = canonical_world_timed(|id| match id {
        "recent-1" => Some(100),
        "recent-2" => Some(300),
        "recent-3" => Some(500),
        "recent-5" => Some(700),
        "recent-6" => Some(900),
        _ => None,
    });
    let quantiles = |samples, p50_ms, p95_ms| TtftQuantiles {
        samples,
        p50_ms,
        p95_ms,
    };
    let all = analysed(&w, "latency-all", UsageFilter::default());
    assert_eq!(all.latency.period, Some(quantiles(5, 500, 900)));
    assert_eq!(all.totals.ttft_count, 5);
    assert_eq!(all.latency.scatter_population, 5);
    assert_eq!(all.latency.scatter.len(), 5);
    assert!(all.latency.scatter.iter().all(|p| p.1 == p.0 * 10));
    assert_eq!(all.latency.days.len(), 1);
    assert_eq!(all.latency.days[0].ttft, quantiles(5, 500, 900));
    assert_eq!(
        (all.latency.weeks.clone(), all.latency.months.clone()),
        (vec![Some(900)], vec![Some(900)]),
        "the one day is in one week and one month"
    );
    let thread = |name: &str| {
        let index = all
            .threads
            .groups
            .iter()
            .position(|group| group.key == UsageGroupKey::Value(name.to_owned()))
            .expect("thread listed");
        all.threads.ttft[index]
    };
    assert_eq!(thread("t"), Some(quantiles(2, 100, 300)));
    assert_eq!(thread("other"), Some(quantiles(2, 500, 700)));
    let unknown = all
        .threads
        .groups
        .iter()
        .position(|group| group.key == UsageGroupKey::Unknown)
        .unwrap();
    assert_eq!(
        all.threads.ttft[unknown],
        Some(quantiles(1, 900, 900)),
        "the request of no thread, the one that observed nothing left out"
    );
    all.validate().expect("the analysis is within its bounds");

    let under_p1 = analysed(
        &w,
        "latency-p1",
        only(|f| f.project = ProjectId::new("p1").ok()),
    );
    assert_eq!(under_p1.latency.period, Some(quantiles(2, 100, 300)));
    assert_eq!(
        under_p1.latency.scatter,
        [LatencyPoint(100, 1_000), LatencyPoint(300, 3_000)]
    );
    assert_eq!(under_p1.totals.ttft_count, 2);
}

mod measured_size {
    use super::*;
    use workbench_protocol::namespaces::diagnostics::UsageContextSource;

    /// A request of `run` at `at_ns`: `context` is what the provider reported as occupied,
    /// `input` the input it reported (placeholder zeros when `reported` is false).
    #[allow(clippy::too_many_arguments)]
    fn seen(
        id: &str,
        run: &str,
        at_ns: i64,
        status: UsageStatus,
        context: Option<u64>,
        input: u64,
        reported: bool,
        purpose: Option<&str>,
    ) -> UsageRequestRecord {
        let mut one = request_of(id, Some(run), Some(1.0), at_ns);
        one.status = status;
        one.context_tokens = context;
        one.input_tokens = if reported { input } else { 0 };
        one.usage_reported = reported;
        one.purpose = purpose.map(str::to_owned);
        one
    }

    fn measured_of(rows: Vec<UsageRequestRecord>, run: &str) -> RunUsage {
        let w = diagnostics_world();
        w.store.handle().record_usage_requests(rows).unwrap();
        w.read(|| ask_run_usage(&w, "measured", run))
            .data
            .expect("the run's usage is read")
    }

    /// One fixed instant in the last minute, `n` nanoseconds on: the order of the requests is
    /// the test's own, not the clock's.
    fn at(n: i64) -> i64 {
        static BASE: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
        *BASE.get_or_init(|| now_ns() - 1_000_000_000) + n
    }

    // Given: the newest 200 requests of a run are side requests and the conversation's own
    //        request is the 201st
    // Then: the core picks that request: the card does not depend on a page of the newest ones
    #[test]
    fn a_conversation_request_behind_two_hundred_side_requests_is_still_chosen() {
        let mut rows = vec![seen(
            "conversation",
            "m",
            at(0),
            UsageStatus::Ok,
            Some(777),
            1,
            true,
            Some("agent"),
        )];
        for n in 1..=200 {
            rows.push(seen(
                &format!("title-{n:03}"),
                "m",
                at(n),
                UsageStatus::Ok,
                Some(5),
                5,
                true,
                Some("title"),
            ));
        }
        let usage = measured_of(rows, "m");
        let measured = usage
            .measured
            .expect("the 201st request is the newest of the conversation");
        assert_eq!(measured.tokens, 777);
        assert_eq!(measured.source, UsageContextSource::ProviderContext);
        assert_eq!(measured.local_time.len(), 19, "{}", measured.local_time);
    }

    // Given: the newest request reported nothing, then a success that reported a placeholder
    //        zero, then a success that reported 80K
    // Then: nothing is measured: no older request stands in for the unreported ones
    #[test]
    fn an_unreported_success_is_not_walked_past_to_an_older_one() {
        let rows = vec![
            seen("c", "m", at(3), UsageStatus::Failed, None, 0, false, None),
            seen("b", "m", at(2), UsageStatus::Ok, None, 0, false, None),
            seen("a", "m", at(1), UsageStatus::Ok, None, 80_000, true, None),
        ];
        assert_eq!(measured_of(rows, "m").measured, None);
    }

    // Given: the same, but the middle success reported 55
    // Then: that input is the size, and the 80K before it is not
    #[test]
    fn the_newest_success_that_reported_input_is_the_size_when_the_newest_request_has_none() {
        let rows = vec![
            seen("c", "m", at(3), UsageStatus::Failed, None, 0, false, None),
            seen("b", "m", at(2), UsageStatus::Ok, None, 55, true, None),
            seen("a", "m", at(1), UsageStatus::Ok, None, 80_000, true, None),
        ];
        let measured = measured_of(rows, "m").measured.unwrap();
        assert_eq!(measured.tokens, 55);
        assert_eq!(measured.source, UsageContextSource::ReportedInput);
    }

    // Given: the newest request failed after the provider reported a context, flagged as
    //        reporting no usage
    // Then: that context is the size, and the run's latest figures are still the success's
    #[test]
    fn a_failed_attempts_context_is_the_size_and_the_latest_figures_stay_the_successs() {
        let rows = vec![
            seen(
                "c",
                "m",
                at(3),
                UsageStatus::Failed,
                Some(60_000),
                0,
                false,
                None,
            ),
            seen(
                "b",
                "m",
                at(2),
                UsageStatus::Ok,
                Some(50_000),
                80_000,
                true,
                None,
            ),
        ];
        let usage = measured_of(rows, "m");
        let measured = usage.measured.unwrap();
        assert_eq!(measured.tokens, 60_000);
        assert_eq!(measured.source, UsageContextSource::ProviderContext);
        assert_eq!(usage.latest.input_tokens, Some(80_000));
    }

    // Given: a newest request with no context, behind a success that has a context and an input
    // Then: the input is the size, as the cache-included input the provider reported
    #[test]
    fn the_input_of_the_success_is_chosen_over_its_own_context() {
        let rows = vec![
            seen("c", "m", at(3), UsageStatus::Failed, None, 0, false, None),
            seen(
                "b",
                "m",
                at(2),
                UsageStatus::Ok,
                Some(50_000),
                80_000,
                true,
                None,
            ),
        ];
        let measured = measured_of(rows, "m").measured.unwrap();
        assert_eq!(measured.tokens, 80_000);
        assert_eq!(measured.source, UsageContextSource::ReportedInput);
    }

    // Given: a success that reported an input of zero
    // Then: zero is a measurement, which is not the same as none
    #[test]
    fn a_reported_zero_is_a_size_and_not_the_absence_of_one() {
        let rows = vec![seen("a", "m", at(1), UsageStatus::Ok, None, 0, true, None)];
        let measured = measured_of(rows, "m").measured.expect("a reported zero");
        assert_eq!(measured.tokens, 0);
        assert_eq!(measured.source, UsageContextSource::ReportedInput);
        let rows = vec![seen("a", "m", at(1), UsageStatus::Ok, None, 0, false, None)];
        assert_eq!(measured_of(rows, "m").measured, None);
    }

    // Given: two requests that ended at the same instant
    // Then: the greater request id is the newest, as for the run's latest figures
    #[test]
    fn requests_that_ended_together_are_ordered_by_their_id() {
        let rows = vec![
            seen("b", "m", at(1), UsageStatus::Ok, Some(2), 2, true, None),
            seen("a", "m", at(1), UsageStatus::Ok, Some(1), 1, true, None),
        ];
        assert_eq!(measured_of(rows, "m").measured.unwrap().tokens, 2);
    }

    // Given: a newer request of another run
    // Then: it is not mixed into this run's size
    #[test]
    fn another_runs_newer_request_is_not_mixed_in() {
        let rows = vec![
            seen(
                "n",
                "other",
                at(9),
                UsageStatus::Ok,
                Some(999),
                999,
                true,
                None,
            ),
            seen("a", "m", at(1), UsageStatus::Ok, Some(1), 1, true, None),
        ];
        assert_eq!(measured_of(rows, "m").measured.unwrap().tokens, 1);
    }
}

mod message_bodies {
    use super::*;
    use providers::{ContentBlock, Message, Role, ToolResultContent};
    use workbench_protocol::namespaces::diagnostics::{
        ContextMessageBody, GetContextMessage, MAX_TEXT_BYTES, RunContextOverview,
    };

    fn message(role: Role, content: Vec<ContentBlock>) -> Message {
        Message { role, content }
    }

    fn text(role: Role, text: &str) -> Message {
        message(role, vec![ContentBlock::Text { text: text.into() }])
    }

    /// Saves `messages` as the checkpoint of run `id` and returns the run id.
    fn save(w: &World, id: u64, messages: &[Message]) -> String {
        let run = runtime::RunId::new(id).to_string();
        let mut record = run_row(&run, None, "fixture-thread");
        record.config_json = serde_json::json!({
            "role": "Worker", "interactive": false, "keep_alive": false,
            "load_skills": [], "restorable": false,
        })
        .to_string();
        record.messages_json = serde_json::to_string(messages).unwrap();
        record.updated_at_ns = i64::try_from(messages.len()).unwrap();
        w.store.handle().upsert_run_context(&record).unwrap();
        run
    }

    fn overview(w: &World, id: &str, run: &str) -> RunContextOverview {
        w.read(|| context(w, id, run, PageRequest::default()))
            .data
            .expect("the context is read")
            .overview
    }

    fn ask(
        w: &World,
        id: &str,
        run: &str,
        snapshot_ref: &str,
        index: u32,
    ) -> Result<ReadOutcome<ContextMessageBody>, WorkbenchError> {
        match w.query(Query::Diagnostics(DiagnosticsQuery::GetContextMessage(
            GetContextMessage {
                operation_id: operation(id),
                run: RunId::new(run).unwrap(),
                snapshot_ref: snapshot_ref.into(),
                index,
            },
        )))? {
            QueryReply::Diagnostics(DiagnosticsReply::ContextMessage(outcome)) => Ok(*outcome),
            other => panic!("{other:?}"),
        }
    }

    fn body(w: &World, id: &str, run: &str, snapshot_ref: &str, index: u32) -> ContextMessageBody {
        w.read(|| ask(w, id, run, snapshot_ref, index))
            .data
            .expect("the body is read")
    }

    fn failure(w: &World, id: &str, run: &str, snapshot_ref: &str, index: u32) -> ErrorCode {
        let outcome = w.read(|| ask(w, id, run, snapshot_ref, index));
        assert!(outcome.data.is_none(), "{outcome:?}");
        match outcome.operation.state {
            OperationState::Failed { code } => code,
            other => panic!("{other:?}"),
        }
    }

    // Given: a text of three-byte characters longer than the reply bound, so the bound falls inside a character
    // When: its body is read / Then: the cut is on a character boundary and the whole size is told
    #[test]
    fn a_body_is_cut_at_the_reply_bound_on_a_character_boundary() {
        let w = diagnostics_world();
        let long = "あ".repeat(30_000);
        let run = save(
            &w,
            101,
            &[text(Role::User, "short"), text(Role::Assistant, &long)],
        );
        let snapshot_ref = overview(&w, "o", &run).snapshot_ref;

        let short = body(&w, "b0", &run, &snapshot_ref, 0);
        assert_eq!(
            (short.text.text.as_str(), short.text.truncated),
            ("short", false)
        );
        assert_eq!((short.index, short.role), (0, ContextMessageRole::User));

        let cut = body(&w, "b1", &run, &snapshot_ref, 1);
        assert_eq!(cut.role, ContextMessageRole::Assistant);
        assert!(cut.text.truncated);
        assert_eq!(cut.text.total_bytes, 90_000);
        assert!(cut.text.text.len() <= MAX_TEXT_BYTES);
        assert_eq!(
            cut.text.text.len() % 3,
            0,
            "no character is split: {} bytes",
            cut.text.text.len()
        );
        assert!(long.starts_with(&cut.text.text));
        cut.validate().unwrap();
    }

    // Given: a credential-shaped string that straddles the reply bound
    // When: the body is read / Then: it is masked before it is cut, so the size is the masked whole
    //       and the kept prefix holds nothing of the credential
    #[test]
    fn a_credential_across_the_reply_bound_is_masked_before_the_cut() {
        let w = diagnostics_world();
        let secret = format!("ghp_{}", "D".repeat(36));
        let head = format!("{} ", "a".repeat(MAX_TEXT_BYTES - 10));
        let run = save(
            &w,
            105,
            &[
                text(Role::User, &secret),
                text(Role::User, &format!("{head}{secret} tail")),
            ],
        );
        let snapshot_ref = overview(&w, "o", &run).snapshot_ref;

        let masked_secret = body(&w, "alone", &run, &snapshot_ref, 0).text;
        assert!(!masked_secret.text.contains("DDDD"), "{masked_secret:?}");
        let cut = body(&w, "straddling", &run, &snapshot_ref, 1).text;
        assert_eq!(
            cut.total_bytes,
            (head.len() + masked_secret.text.len() + " tail".len()) as u64,
            "the size is that of the masked text"
        );
        assert!(cut.truncated && cut.text.len() <= MAX_TEXT_BYTES);
        assert!(cut.text.starts_with(&head));
        assert!(!cut.text.contains("ghp_") && !cut.text.contains("DDDD"));
    }

    // Given: a message that holds a credential-shaped string, a tool call, an image and a tool result with an image
    // When: the bodies are read / Then: no secret and no image payload is in any reply
    #[test]
    fn a_body_carries_no_secret_and_no_image_payload() {
        let w = diagnostics_world();
        let secret = format!("ghp_{}", "D".repeat(36));
        let payload = "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo=";
        let run = save(
            &w,
            102,
            &[
                text(Role::User, &format!("my token is {secret} please keep it")),
                message(
                    Role::Assistant,
                    vec![ContentBlock::ToolUse {
                        id: "call-1".into(),
                        name: "read".into(),
                        input: serde_json::json!({"path": "src/lib.rs"}),
                    }],
                ),
                message(
                    Role::User,
                    vec![ContentBlock::Image {
                        media_type: "image/png".into(),
                        data: payload.into(),
                    }],
                ),
                message(
                    Role::User,
                    vec![ContentBlock::ToolResult {
                        tool_call_id: "call-1".into(),
                        content: vec![
                            ToolResultContent::Text {
                                text: "file contents".into(),
                            },
                            ToolResultContent::Image {
                                media_type: "image/jpeg".into(),
                                data: payload.into(),
                                source: None,
                            },
                        ],
                        is_error: false,
                    }],
                ),
            ],
        );
        let snapshot_ref = overview(&w, "o", &run).snapshot_ref;
        let mut wire = String::new();
        let mut bodies = vec![];
        for index in 0..4 {
            let one = body(&w, &format!("b{index}"), &run, &snapshot_ref, index);
            wire.push_str(&serde_json::to_string(&one).unwrap());
            bodies.push(one);
        }
        assert!(
            bodies[0].text.text.starts_with("my token is "),
            "{:?}",
            bodies[0]
        );
        assert!(bodies[0].text.text.ends_with(" please keep it"));
        assert!(!wire.contains(&secret), "{wire}");
        assert!(!wire.contains(payload), "{wire}");
        assert!(
            bodies[1].text.text.starts_with("→ read "),
            "{:?}",
            bodies[1]
        );
        assert!(bodies[1].text.text.contains("src/lib.rs"));
        assert_eq!(bodies[2].text.text, "[image image/png]");
        assert_eq!(bodies[3].role, ContextMessageRole::ToolResult);
        assert_eq!(bodies[3].text.text, "file contents\n[image image/jpeg]");
    }

    // Given: opaque state between two messages of text / When: a body past the end and its body are asked
    // Then: both are refused as a bad request, the opaque message is not listed, and the others are read
    #[test]
    fn an_index_the_checkpoint_does_not_have_has_no_body() {
        let w = diagnostics_world();
        let run = save(
            &w,
            103,
            &[
                text(Role::User, "first"),
                message(
                    Role::Assistant,
                    vec![ContentBlock::Anthropic {
                        block: serde_json::json!({"type": "redacted_thinking", "data": "opaque-fixture"}),
                        prefix_hash: None,
                    }],
                ),
                text(Role::Assistant, "last"),
            ],
        );
        let snapshot_ref = overview(&w, "o", &run).snapshot_ref;
        assert_eq!(
            failure(&w, "past", &run, &snapshot_ref, 3),
            ErrorCode::InvalidRequest
        );
        assert_eq!(body(&w, "first", &run, &snapshot_ref, 0).text.text, "first");
        assert_eq!(body(&w, "last", &run, &snapshot_ref, 2).text.text, "last");
        // Opaque provider state is not a message to read: the list does not count it as listed and
        // its body is refused, so nothing of it reaches a reply.
        let listed: Vec<bool> = w
            .read(|| context(&w, "list", &run, PageRequest::default()))
            .data
            .expect("the context is read")
            .messages
            .items
            .iter()
            .map(|message| message.listed)
            .collect();
        assert_eq!(listed, [true, false, true]);
        assert_eq!(
            failure(&w, "opaque", &run, &snapshot_ref, 1),
            ErrorCode::InvalidRequest
        );
    }

    // Given: a list read from one checkpoint, and the run then saves another one
    // When: a body is asked with the old reference / Then: it is a Conflict, never another message's text,
    //       and the new list names the new reference
    #[test]
    fn a_body_asked_after_the_checkpoint_changed_is_a_conflict() {
        let w = diagnostics_world();
        let run = save(
            &w,
            104,
            &[
                text(Role::User, "question"),
                text(Role::Assistant, "answer one"),
            ],
        );
        let before = overview(&w, "o1", &run).snapshot_ref;
        assert_eq!(body(&w, "ok", &run, &before, 1).text.text, "answer one");

        // A compaction replaced the history: index 1 now holds other text.
        save(
            &w,
            104,
            &[
                text(Role::User, "summary of the work"),
                text(Role::Assistant, "answer two"),
            ],
        );
        assert_eq!(failure(&w, "old", &run, &before, 1), ErrorCode::Conflict);
        let after = overview(&w, "o2", &run).snapshot_ref;
        assert_ne!(before, after);
        assert_eq!(body(&w, "new", &run, &after, 1).text.text, "answer two");

        // The same messages saved later are a different checkpoint too.
        let mut record = run_row(&run, None, "fixture-thread");
        record.config_json = serde_json::json!({
            "role": "Worker", "interactive": false, "keep_alive": false,
            "load_skills": [], "restorable": false,
        })
        .to_string();
        record.messages_json = serde_json::to_string(&[
            text(Role::User, "summary of the work"),
            text(Role::Assistant, "answer two"),
        ])
        .unwrap();
        record.updated_at_ns = 99;
        w.store.handle().upsert_run_context(&record).unwrap();
        assert_eq!(failure(&w, "later", &run, &after, 1), ErrorCode::Conflict);
    }

    // Given: a body read under an id / When: the same request is sent again, and another request under that id
    // Then: the first is answered from the operation, the second is a Conflict
    #[test]
    fn the_same_body_request_joins_its_operation_and_another_one_under_the_id_conflicts() {
        let w = diagnostics_world();
        let run = save(&w, 105, &[text(Role::User, "a"), text(Role::User, "b")]);
        let snapshot_ref = overview(&w, "o", &run).snapshot_ref;
        let first = body(&w, "same", &run, &snapshot_ref, 0);
        let again = ask(&w, "same", &run, &snapshot_ref, 0).unwrap();
        assert_eq!(again.data, Some(first));
        assert_eq!(
            ask(&w, "same", &run, &snapshot_ref, 1).unwrap_err().code,
            ErrorCode::Conflict
        );
    }

    // Given: a run that has no saved context, one whose saved context cannot be read, and a good one
    // When: bodies are asked / Then: the first is NotFound, the broken one fails by itself and the good one is still read
    #[test]
    fn a_run_without_a_context_or_with_a_broken_one_does_not_stop_another_run() {
        let w = diagnostics_world();
        let good = save(&w, 106, &[text(Role::User, "readable")]);
        let snapshot_ref = overview(&w, "o", &good).snapshot_ref;

        let broken = runtime::RunId::new(107).to_string();
        let mut record = run_row(&broken, None, "fixture-thread");
        record.config_json = serde_json::json!({"role": "Worker", "interactive": false, "keep_alive": false, "load_skills": [], "restorable": false}).to_string();
        record.messages_json = r#"[{"role": "wizard", "content": []}]"#.into();
        w.store.handle().upsert_run_context(&record).unwrap();

        assert_eq!(
            failure(&w, "none", "run-9999", &snapshot_ref, 0),
            ErrorCode::NotFound
        );
        let broken_failure = failure(&w, "broken", &broken, &snapshot_ref, 0);
        assert!(
            matches!(
                broken_failure,
                ErrorCode::StorageUnavailable | ErrorCode::NotFound
            ),
            "{broken_failure:?}"
        );
        assert_eq!(
            body(&w, "good", &good, &snapshot_ref, 0).text.text,
            "readable"
        );
        assert_eq!(
            ask(&w, "bad-run", "not-a-run", &snapshot_ref, 0)
                .unwrap_err()
                .code,
            ErrorCode::InvalidRequest
        );
    }
}
