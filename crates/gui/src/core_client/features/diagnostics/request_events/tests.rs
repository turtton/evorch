//! What the request log says in words and in CSV, and how it holds the pages it reads.
use super::*;
use serde_json::json;
use workbench_protocol::{
    namespaces::diagnostics::{CurrentCost, UsageContextSource, UsageRequestContext},
    operation::OperationState,
    wire::Revision,
};

pub(super) fn event(id: &str, model: &str) -> UsageRequestEvent {
    serde_json::from_value(json!({
        "request_id": id, "at_ms": 1_700_000_000_000u64,
        "local_time": "2026-01-07 12:34:56", "provider": "openai", "model": model,
        "failed": false, "finish_reason": "stop", "usage_reported": true,
        "duration_ms": 4_000, "ttft_ms": 800, "tokens_per_second_x10": 500,
        "usage": {"requests": 1, "failed": 0, "input_tokens": 1_000, "output_tokens": 200,
            "cache_read_tokens": 800, "cache_write_tokens": 100, "reasoning_tokens": 0,
            "recorded_cost_micro_usd": 12_500, "unpriced_tokens": 0, "unreported_requests": 0,
            "current": {"cost_micro_usd": 14_000, "approx_cost_micro_usd": 0,
                "approx_requests": 0, "unpriced_tokens": 0, "partial_requests": 0,
                "priced_requests": 1}}}))
    .unwrap()
}

fn operation(id: &OperationId, state: OperationState) -> OperationView {
    OperationView {
        operation_id: id.clone(),
        state,
        revision: Revision(1),
        result: None,
    }
}

fn page(ids: &[&str], next: Option<&str>) -> UsageRequestPage {
    UsageRequestPage {
        items: ids.iter().map(|id| event(id, "gpt")).collect(),
        next_cursor: next.map(|cursor| PageCursor::new(cursor).unwrap()),
    }
}

use workbench_protocol::ids::OperationId;

/// The first page asked and answered.
fn first_page(log: &mut RequestLog, ids: &[&str], next: Option<&str>) -> Ask {
    let ask = log
        .next_ask(
            UsageRange::Last7Days,
            &UsageFilter::default(),
            Instant::now(),
        )
        .expect("the first page is due");
    log.adopt(
        ask.generation,
        &operation(&ask.request.operation_id, OperationState::Ready),
        Some(page(ids, next)),
    );
    ask
}

// Given: a request the provider priced, and one it did not / Then: a cost is a figure, a lower
//        bound or unknown, as the Overview writes it, on each basis
#[test]
fn a_cost_is_a_figure_a_lower_bound_or_unknown_on_each_basis() {
    let priced = event("a", "gpt");
    assert_eq!(cost_text(&priced.usage, CostBasis::Recorded), "$0.0125");
    assert_eq!(cost_text(&priced.usage, CostBasis::Current), "$0.0140");
    assert_eq!(cost_hint(&priced, CostBasis::Recorded), None);

    let mut unpriced = event("b", "gpt");
    unpriced.usage.recorded_cost_micro_usd = 0;
    unpriced.usage.unpriced_tokens = 1_100;
    unpriced.usage.current = Some(CurrentCost {
        unpriced_tokens: 1_100,
        ..CurrentCost::default()
    });
    assert_eq!(cost_text(&unpriced.usage, CostBasis::Recorded), NONE);
    assert_eq!(cost_text(&unpriced.usage, CostBasis::Current), NONE);
    assert_eq!(
        cost_hint(&unpriced, CostBasis::Current),
        Some("No price is known for this request.")
    );

    let mut silent = event("c", "gpt");
    silent.usage_reported = false;
    silent.usage.unreported_requests = 1;
    silent.usage.recorded_cost_micro_usd = 0;
    silent.usage.current = Some(CurrentCost::default());
    assert_eq!(cost_text(&silent.usage, CostBasis::Recorded), NONE);
    assert_eq!(
        cost_hint(&silent, CostBasis::Recorded),
        Some("The provider reported no usage for this request.")
    );
    assert_eq!(display(Column::Input, &silent, CostBasis::Recorded), NONE);
    assert_eq!(display(Column::Cache, &silent, CostBasis::Recorded), NONE);

    let mut partial = event("d", "gpt");
    partial.usage.current.as_mut().unwrap().partial_requests = 1;
    assert_eq!(cost_text(&partial.usage, CostBasis::Current), "$0.0140*");

    let mut free = event("e", "gpt");
    free.usage.recorded_cost_micro_usd = 0;
    free.usage.current.as_mut().unwrap().cost_micro_usd = 0;
    assert_eq!(
        cost_text(&free.usage, CostBasis::Recorded),
        "$0.0000",
        "a reported zero is a price"
    );
}

// Given: the facts of a request / Then: the details say each of them and where the context
//        comes from
#[test]
fn the_details_hold_what_the_row_leaves_out() {
    let mut one = event("req-1", "gpt");
    one.run = Some(workbench_protocol::ids::RunId::new("run-1").unwrap());
    one.profile = Some("work".into());
    one.service_tier = Some("priority".into());
    one.reasoning_tokens = Some(50);
    one.context = Some(UsageRequestContext {
        tokens: 12_345,
        source: UsageContextSource::ProviderContext,
    });
    let fields: std::collections::BTreeMap<_, _> = detail_fields(&one).into_iter().collect();
    assert_eq!(fields["Request"], "req-1");
    assert_eq!(fields["Run"], "run-1");
    assert_eq!(fields["Provider"], "openai · profile work");
    assert_eq!(fields["Model"], "gpt · priority tier");
    assert_eq!(fields["Outcome"], "Finished — stop");
    assert_eq!(
        fields["Input"],
        "1,000 tokens, cache read 800 / cache write 100"
    );
    assert_eq!(fields["Output"], "200 tokens, reasoning 50");
    assert_eq!(fields["Speed"], "50.0 tokens/s");
    assert_eq!(fields["Recorded cost"], "$0.0125");
    assert_eq!(fields["Cost at current prices"], "$0.0140");
    assert_eq!(
        fields["Context"],
        "12,345 tokens, context the provider reported at 2026-01-07 12:34:56"
    );

    one.context = Some(UsageRequestContext {
        tokens: 1_000,
        source: UsageContextSource::ReportedInput,
    });
    one.usage.current.as_mut().unwrap().approx_requests = 1;
    let fields: std::collections::BTreeMap<_, _> = detail_fields(&one).into_iter().collect();
    assert!(fields["Context"].contains("input the provider reported, cache included"));
    assert_eq!(fields["Cost at current prices"], "$0.0140 (approximate)");

    one.failed = true;
    one.failure = Some("Timeout".into());
    one.context = None;
    let fields: std::collections::BTreeMap<_, _> = detail_fields(&one).into_iter().collect();
    assert_eq!(fields["Outcome"], "Failed — Timeout");
    assert_eq!(fields["Context"], "Not reported");
    assert_eq!(plain(0), "0");
    assert_eq!(plain(1_234_567), "1,234,567");
}

// Given: rows whose text a spreadsheet could read as a formula or as several fields
// Then: the CSV holds the shown columns in order, quotes what needs it and never lets a text
//       start a formula
#[test]
fn the_csv_has_the_shown_columns_quoted_and_without_formulas() {
    let mut one = event("a", "=SUM(A1)");
    one.role = Some("work, \"er\"".into());
    let mut failed = event("b", "gpt");
    failed.failed = true;
    failed.failure = Some("Timeout".into());
    let visible = [
        Column::Time,
        Column::Model,
        Column::Role,
        Column::Status,
        Column::Cost,
    ];
    let text = csv(&[one, failed], &visible, CostBasis::Recorded);
    assert_eq!(
        text,
        "time,model,role,status,cost_usd\n\
         2026-01-07 12:34:56,'=SUM(A1),\"work, \"\"er\"\"\",stop,0.012500\n\
         2026-01-07 12:34:56,gpt,,Timeout,0.012500\n"
    );
    assert_eq!(csv(&[], &[Column::Time], CostBasis::Current), "time\n");
}

// Given: a first page and a next page that repeats a row / Then: a row is held once
#[test]
fn a_row_that_comes_twice_is_held_once_and_a_page_read_again_replaces_the_rows() {
    let mut log = RequestLog::default();
    first_page(&mut log, &["a", "b"], Some("next"));
    assert_eq!(log.rows.len(), 2);

    log.more_requested = true;
    let more = log
        .next_ask(
            UsageRange::Last7Days,
            &UsageFilter::default(),
            Instant::now(),
        )
        .expect("the next page is asked");
    assert_eq!(
        more.request.page.cursor.as_ref().map(PageCursor::as_str),
        Some("next")
    );
    let answer = operation(&more.request.operation_id, OperationState::Ready);
    log.adopt(more.generation, &answer, Some(page(&["b", "c"], None)));
    log.adopt(more.generation, &answer, Some(page(&["b", "c"], None)));
    let ids: Vec<_> = log.rows.iter().map(|row| row.request_id.as_str()).collect();
    assert_eq!(ids, ["a", "b", "c"]);
    assert!(log.next_cursor.is_none());

    log.due = true;
    let again = log
        .next_ask(
            UsageRange::Last7Days,
            &UsageFilter::default(),
            Instant::now(),
        )
        .unwrap();
    assert!(again.request.page.cursor.is_none());
    log.adopt(
        again.generation,
        &operation(&again.request.operation_id, OperationState::Ready),
        Some(page(&["z"], None)),
    );
    assert_eq!(
        log.rows.len(),
        1,
        "the first page read again replaces what was held"
    );
}

// Given: rows read, and requests recorded since, again and again
// Then: the first page is read once the gap is over, one read at a time and once for all the
//       notices before it, and its answer replaces the rows, which stay until then
#[test]
fn recorded_requests_read_the_first_page_again_after_the_gap_and_once() {
    let mut log = RequestLog::default();
    let start = Instant::now();
    let next = |log: &mut RequestLog, now| {
        log.next_ask(UsageRange::Last7Days, &UsageFilter::default(), now)
    };
    let first = next(&mut log, start).expect("the first page is due");
    let ready = |ask: &Ask| operation(&ask.request.operation_id, OperationState::Ready);
    log.adopt(first.generation, &ready(&first), Some(page(&["a"], None)));

    log.notice();
    log.notice();
    let soon = start + LIVE_REASK_GAP / 2;
    assert!(next(&mut log, soon).is_none());
    assert_eq!(log.refresh_in(soon), Some(LIVE_REASK_GAP / 2));
    let then = start + LIVE_REASK_GAP;
    let again = next(&mut log, then).expect("the gap is over");
    assert!(again.request.page.cursor.is_none());
    assert_eq!(log.rows.len(), 1, "the rows stay until the answer");
    log.notice();
    assert!(next(&mut log, then + LIVE_REASK_GAP).is_none(), "in flight");
    log.adopt(
        again.generation,
        &ready(&again),
        Some(page(&["b", "a"], None)),
    );
    assert_eq!(log.rows[0].request_id, "b");
    assert!(
        next(&mut log, then + LIVE_REASK_GAP).is_some(),
        "what was recorded meanwhile is read as well"
    );
}

// Given: a row that is open, or a list scrolled down, when requests are recorded
// Then: nothing is read until the person is back at the top with no row open
#[test]
fn recorded_requests_wait_while_the_person_looks_through_the_rows() {
    let mut log = RequestLog::default();
    first_page(&mut log, &["a"], None);
    let later = Instant::now() + LIVE_REASK_GAP;
    let asked = |log: &mut RequestLog| {
        log.next_ask(UsageRange::Last7Days, &UsageFilter::default(), later)
            .is_some()
    };
    log.expanded.insert("a".into());
    log.notice();
    assert!(!asked(&mut log));
    assert!(log.refresh_in(later).is_none());
    log.expanded.clear();
    assert!(asked(&mut log));
}

// Given: a failed next page / Then: it is not asked again by drawing, a retry asks the same
//        cursor, and a cursor the core lost is answered by the first page
#[test]
fn a_failed_page_waits_for_a_retry_and_a_lost_cursor_starts_again() {
    let mut log = RequestLog::default();
    first_page(&mut log, &["a"], Some("next"));
    log.more_requested = true;
    let more = log
        .next_ask(
            UsageRange::Last7Days,
            &UsageFilter::default(),
            Instant::now(),
        )
        .unwrap();
    log.refused(more.generation, Some(ErrorCode::Busy), "busy".into());
    assert!(
        log.next_ask(
            UsageRange::Last7Days,
            &UsageFilter::default(),
            Instant::now()
        )
        .is_none(),
        "a failure is not asked again by itself"
    );

    log.retry();
    let again = log
        .next_ask(
            UsageRange::Last7Days,
            &UsageFilter::default(),
            Instant::now(),
        )
        .expect("the retry asks again");
    assert_eq!(
        again.request.page.cursor.as_ref().map(PageCursor::as_str),
        Some("next")
    );
    log.refused(again.generation, Some(ErrorCode::Conflict), "gone".into());
    log.retry();
    let first = log
        .next_ask(
            UsageRange::Last7Days,
            &UsageFilter::default(),
            Instant::now(),
        )
        .expect("the first page is asked");
    assert!(first.request.page.cursor.is_none());
}

// Given: an ask whose condition then changes / Then: its late answer is dropped
#[test]
fn an_answer_to_an_earlier_condition_is_dropped() {
    let mut log = RequestLog::default();
    let ask = log
        .next_ask(
            UsageRange::Last7Days,
            &UsageFilter::default(),
            Instant::now(),
        )
        .unwrap();
    log.set_status(UsageRequestStatus::Failed);
    log.adopt(
        ask.generation,
        &operation(&ask.request.operation_id, OperationState::Ready),
        Some(page(&["old"], None)),
    );
    assert!(log.rows.is_empty());
    let now = log
        .next_ask(
            UsageRange::Last7Days,
            &UsageFilter::default(),
            Instant::now(),
        )
        .unwrap();
    assert_eq!(now.request.status, UsageRequestStatus::Failed);
}

// Given: a cost below the last decimal and a lower bound / Then: the first is not a zero, and
//        the CSV marks the second
#[test]
fn a_tiny_cost_is_not_a_zero_and_a_lower_bound_is_marked_in_the_csv() {
    let mut tiny = event("a", "gpt");
    tiny.usage.recorded_cost_micro_usd = 40;
    assert_eq!(cost_text(&tiny.usage, CostBasis::Recorded), "<$0.0001");
    let mut partial = event("b", "gpt");
    partial.usage.current.as_mut().unwrap().partial_requests = 1;
    let text = csv(&[tiny, partial], &[Column::Cost], CostBasis::Current);
    assert_eq!(text, "cost_usd\n0.014000\n>=0.014000\n");
}

// Given: a refusal of an earlier ask arriving after a newer ask was made / Then: it does not
//        change where Retry goes
#[test]
fn an_old_refusal_does_not_change_where_retry_goes() {
    let mut log = RequestLog::default();
    first_page(&mut log, &["a"], Some("next"));
    log.more_requested = true;
    let old = log
        .next_ask(
            UsageRange::Last7Days,
            &UsageFilter::default(),
            Instant::now(),
        )
        .unwrap();
    log.refused(old.generation, Some(ErrorCode::Busy), "busy".into());
    log.retry();
    let newer = log
        .next_ask(
            UsageRange::Last7Days,
            &UsageFilter::default(),
            Instant::now(),
        )
        .unwrap();
    log.refused(old.generation, Some(ErrorCode::Conflict), "late".into());
    log.refused(newer.generation, Some(ErrorCode::Busy), "busy".into());
    log.retry();
    let again = log
        .next_ask(
            UsageRange::Last7Days,
            &UsageFilter::default(),
            Instant::now(),
        )
        .unwrap();
    assert_eq!(
        again.request.page.cursor.as_ref().map(PageCursor::as_str),
        Some("next"),
        "the cursor is still the one that was asked"
    );
}

// Given: a failed attempt / Then: it shows no tokens and no cost, in the table, the details
//        and the CSV, and its reported context is kept
#[test]
fn a_failed_attempt_shows_no_usage_and_keeps_its_reported_context() {
    let mut failed = event("a", "gpt");
    failed.failed = true;
    failed.failure = Some("Timeout".into());
    failed.finish_reason = None;
    failed.usage_reported = false;
    failed.usage.unreported_requests = 1;
    failed.usage.recorded_cost_micro_usd = 0;
    failed.usage.input_tokens = 0;
    failed.usage.output_tokens = 0;
    failed.usage.current = Some(CurrentCost::default());
    failed.tokens_per_second_x10 = None;
    failed.context = Some(UsageRequestContext {
        tokens: 777,
        source: UsageContextSource::ProviderContext,
    });
    let basis = CostBasis::Recorded;
    for column in [
        Column::Input,
        Column::Output,
        Column::Cache,
        Column::Cost,
        Column::Speed,
    ] {
        assert_eq!(display(column, &failed, basis), NONE, "{column:?}");
    }
    let text = csv(
        std::slice::from_ref(&failed),
        &[Column::Input, Column::Output, Column::Cost, Column::Speed],
        basis,
    );
    assert_eq!(
        text,
        "input_tokens,output_tokens,cost_usd,tokens_per_second\n,,,\n"
    );
    let fields: std::collections::BTreeMap<_, _> = detail_fields(&failed).into_iter().collect();
    assert_eq!(fields["Tokens"], "The provider reported no usage.");
    assert_eq!(fields["Recorded cost"], NONE);
    assert_eq!(fields["Cost at current prices"], NONE);
    assert!(fields["Context"].starts_with("777 tokens"));

    let mut zero = event("b", "gpt");
    zero.usage.input_tokens = 0;
    zero.usage.output_tokens = 0;
    zero.usage.recorded_cost_micro_usd = 0;
    assert_eq!(display(Column::Input, &zero, basis), "0");
    assert_eq!(display(Column::Cost, &zero, basis), "$0.0000");
    let text = csv(&[zero], &[Column::Input, Column::Cost], basis);
    assert_eq!(text, "input_tokens,cost_usd\n0,0.000000\n");
}
