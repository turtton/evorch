//! The Request events view of the Usage tab drawn headless: its rows are read page by page,
//! never twice and never under another condition, and a row opens its details and its thread.
use super::*;
use crate::core_client::features::Navigation;
use crate::theme::icons;
use serde_json::json;
use workbench_protocol::{
    ids::ProjectId,
    namespaces::diagnostics::{
        GetUsageRequests, UsageChange, UsageFacets, UsageModelRef, UsageRequestEvent,
        UsageRequestPage, UsageRequestStatus,
    },
    views::ThreadSummary,
};

fn event(id: &str, model: &str, thread: Option<&str>) -> UsageRequestEvent {
    let mut value = json!({
        "request_id": id, "at_ms": 1_700_000_000_000u64,
        "local_time": format!("2026-01-07 12:00:{}", &id[id.len() - 2..]),
        "provider": "openai", "model": model, "failed": false, "finish_reason": "stop",
        "usage_reported": true, "duration_ms": 4_000, "ttft_ms": 800,
        "tokens_per_second_x10": 500,
        "context": {"tokens": 12_345, "source": "provider_context"},
        "usage": {"requests": 1, "failed": 0, "input_tokens": 1_000, "output_tokens": 200,
            "cache_read_tokens": 800, "cache_write_tokens": 100, "reasoning_tokens": 0,
            "recorded_cost_micro_usd": 12_500, "unpriced_tokens": 0, "unreported_requests": 0}});
    if let Some(thread) = thread {
        value["thread"] = json!(thread);
    }
    serde_json::from_value(value).unwrap()
}

fn failed(id: &str, model: &str) -> UsageRequestEvent {
    let mut one = event(id, model, None);
    one.failed = true;
    one.failure = Some("Timeout".into());
    one.finish_reason = None;
    one.context = None;
    one.usage_reported = false;
    one.usage.unreported_requests = 1;
    one.usage.recorded_cost_micro_usd = 0;
    one.usage.input_tokens = 0;
    one.usage.output_tokens = 0;
    one.usage.current = Some(workbench_protocol::namespaces::diagnostics::CurrentCost::default());
    one.tokens_per_second_x10 = None;
    one
}

fn lists(actions: &[FeatureAction]) -> Vec<(u64, GetUsageRequests)> {
    actions
        .iter()
        .filter_map(|action| match query_of(action) {
            Query::Diagnostics(DiagnosticsQuery::ListUsageRequests(get)) => {
                Some((action.tag, get.clone()))
            }
            _ => None,
        })
        .collect()
}

fn page_reply(
    get: &GetUsageRequests,
    items: Vec<UsageRequestEvent>,
    next: Option<&str>,
) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Diagnostics(
        DiagnosticsReply::UsageRequests(Box::new(ReadOutcome {
            operation: view(&get.operation_id, OperationState::Ready),
            data: Some(UsageRequestPage {
                items,
                next_cursor: next.map(|cursor| PageCursor::new(cursor).unwrap()),
            }),
        })),
    )))
}

fn refused(code: ErrorCode, message: &str) -> FeatureReply {
    FeatureReply::Query(Err(FeatureError::new(message).with_code(code)))
}

fn click(screen: &mut Harness<'_, Screen>, label: &str) {
    screen.get_by_role_and_label(Role::Button, label).click();
    steps(screen);
}

/// The tab on the Request events view, its first page asked and not yet answered.
fn on_requests() -> (Harness<'static, Screen>, (u64, GetUsageRequests)) {
    let mut screen = screen(Box::<DiagnosticsFeature>::default(), Some("t1"));
    let first = asked(&mut screen);
    assert!(
        lists(&first).is_empty(),
        "the Overview asks for no request page"
    );
    let get = summary_of(&first[1]).clone();
    let mut reply = usage(&get, OperationState::Ready, 0);
    if let FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::Usage(outcome)))) =
        &mut reply
    {
        outcome.data.as_mut().unwrap().facets = UsageFacets {
            models: vec![UsageModelRef {
                provider: "openai".into(),
                model: "gpt".into(),
            }],
            ..UsageFacets::default()
        };
    }
    answer(&mut screen, first[1].tag, reply);
    click(&mut screen, "Request events");
    let asks = lists(&asked(&mut screen));
    assert_eq!(asks.len(), 1, "one page is asked: {asks:?}");
    let ask = asks.into_iter().next().unwrap();
    (screen, ask)
}

fn add_thread(screen: &mut Harness<'_, Screen>, id: &str, title: &str) {
    let thread: ThreadSummary = serde_json::from_value(json!({
        "id": id, "project": "proj-1", "title": title, "state": "idle",
        "revision": "3", "updated_at": "1"}))
    .unwrap();
    screen.state_mut().cache.threads.insert(id.into(), thread);
}

// Given: the Overview / When: the Request events view is chosen / Then: the first page is
//        asked once, with the period and an empty filter, newest first from no cursor
#[test]
fn the_first_page_is_asked_when_the_view_is_drawn_and_not_before() {
    let (mut screen, (_, get)) = on_requests();
    assert!(get.page.cursor.is_none());
    assert_eq!(get.status, UsageRequestStatus::All);
    assert!(get.filter.is_empty() && get.run.is_none());
    assert_eq!(get.range, UsageRange::Last7Days);
    screen.get_by_label("Loading…");
    assert!(
        asked(&mut screen).is_empty(),
        "drawing again while it waits asks nothing"
    );
}

// Given: the first page / When: it arrives, and a row is clicked / Then: the rows are listed
//        with their cost, and the details give the context with where it comes from
#[test]
fn a_row_opens_its_details_and_the_cost_follows_the_basis() {
    let (mut screen, (tag, get)) = on_requests();
    answer(
        &mut screen,
        tag,
        page_reply(
            &get,
            vec![
                event("req-00", "gpt-a", None),
                event("req-01", "gpt-b", None),
            ],
            None,
        ),
    );
    screen.get_by_label("gpt-a");
    screen.get_by_label("gpt-b");
    screen.get_by_label("2 requests read");
    screen.get_by_label("End of list");

    click(&mut screen, "Request 2026-01-07 12:00:00 gpt-a");
    screen.get_by_label("12,345 tokens, context the provider reported at 2026-01-07 12:00:00");
    screen.get_by_label("req-00");
    assert!(
        screen
            .query_by_label("12,345 tokens, context the provider reported at 2026-01-07 12:00:01")
            .is_none(),
        "only the opened row has details"
    );
    click(&mut screen, "Request 2026-01-07 12:00:00 gpt-a");
    assert!(screen.query_by_label("req-00").is_none());
}

// Given: a first page with a next cursor / When: the end of the rows is in view
// Then: the next page is asked once with that cursor, a repeated row is held once and the
//       end is told when it was the last
#[test]
fn the_next_page_is_asked_once_and_a_repeated_row_is_not_added_twice() {
    let (mut screen, (tag, get)) = on_requests();
    answer(
        &mut screen,
        tag,
        page_reply(
            &get,
            vec![
                event("req-00", "gpt-a", None),
                event("req-01", "gpt-a", None),
            ],
            Some("cursor-1"),
        ),
    );
    let now = lists(&asked(&mut screen));
    assert_eq!(now.len(), 1, "the end is in view: one more page: {now:?}");
    let (next_tag, next) = &now[0];
    assert_eq!(
        next.page.cursor.as_ref().map(PageCursor::as_str),
        Some("cursor-1")
    );
    assert_ne!(
        next.operation_id, get.operation_id,
        "a page is an operation"
    );
    assert!(
        asked(&mut screen).is_empty(),
        "not asked again while it waits"
    );

    answer(
        &mut screen,
        *next_tag,
        page_reply(
            next,
            vec![
                event("req-01", "gpt-a", None),
                event("req-02", "gpt-c", None),
            ],
            None,
        ),
    );
    screen.get_by_label("3 requests read");
    screen.get_by_label("gpt-c");
    screen.get_by_label("End of list");
    assert!(asked(&mut screen).is_empty());
}

// Given: a next page that fails / Then: its reason and a Retry are shown, drawing does not
//        ask again, Retry asks the same cursor, and a cursor the core lost starts from the top
#[test]
fn a_failed_page_shows_its_reason_and_waits_for_a_retry() {
    let (mut screen, (tag, get)) = on_requests();
    answer(
        &mut screen,
        tag,
        page_reply(&get, vec![event("req-00", "gpt-a", None)], Some("cursor-1")),
    );
    let next = lists(&asked(&mut screen)).remove(0);
    answer(
        &mut screen,
        next.0,
        refused(ErrorCode::Busy, "The core is busy."),
    );
    screen.get_by_label("The core is busy.");
    screen.get_by_label("gpt-a");
    assert!(
        asked(&mut screen).is_empty(),
        "a failure is not asked again by itself"
    );

    click(&mut screen, "Retry");
    let again = lists(&asked(&mut screen)).remove(0);
    assert_eq!(
        again.1.page.cursor.as_ref().map(PageCursor::as_str),
        Some("cursor-1")
    );
    answer(
        &mut screen,
        again.0,
        refused(ErrorCode::Conflict, "unknown page cursor or wrong query"),
    );
    click(&mut screen, "Retry");
    let top = lists(&asked(&mut screen)).remove(0);
    assert!(top.1.page.cursor.is_none(), "the first page is read again");
    answer(
        &mut screen,
        top.0,
        page_reply(&top.1, vec![event("req-09", "gpt-z", None)], None),
    );
    screen.get_by_label("gpt-z");
    assert!(screen.query_by_label("gpt-a").is_none());
}

// Given: rows read / When: Failed is chosen, and the earlier answer arrives late
// Then: the rows are dropped at once, the question is asked for Failed only and the late answer
//       is not shown
#[test]
fn a_changed_condition_drops_the_rows_and_a_late_answer() {
    let (mut screen, (tag, get)) = on_requests();
    answer(
        &mut screen,
        tag,
        page_reply(&get, vec![event("req-00", "gpt-a", None)], None),
    );
    click(&mut screen, "Failed");
    assert!(
        screen.query_by_label("gpt-a").is_none(),
        "no row under the old condition"
    );
    let ask = lists(&asked(&mut screen)).remove(0);
    assert_eq!(ask.1.status, UsageRequestStatus::Failed);
    answer(
        &mut screen,
        tag,
        page_reply(&get, vec![event("req-77", "late-model", None)], None),
    );
    assert!(screen.query_by_label("late-model").is_none());
    answer(
        &mut screen,
        ask.0,
        page_reply(&ask.1, vec![failed("req-05", "gpt-f")], None),
    );
    screen.get_by_label("gpt-f");
    screen.get_by_label("Timeout");

    pick_model_filter(&mut screen);
    let again = lists(&asked(&mut screen)).remove(0);
    assert_eq!(again.1.filter.model.as_deref(), Some("gpt"));
    assert_eq!(
        again.1.status,
        UsageRequestStatus::Failed,
        "the status is kept"
    );
}

fn pick_model_filter(screen: &mut Harness<'_, Screen>) {
    click(screen, "Add a usage filter");
    click(screen, "Model");
    click(screen, "openai / gpt");
}

// Given: a row of a thread the client knows and one of a thread it does not
// When: each thread is clicked / Then: only the known thread opens its conversation
#[test]
fn only_a_thread_the_client_knows_opens_its_conversation() {
    let (mut screen, (tag, get)) = on_requests();
    add_thread(&mut screen, "thr-known", "Known thread");
    answer(
        &mut screen,
        tag,
        page_reply(
            &get,
            vec![
                event("req-00", "gpt-a", Some("thr-known")),
                event("req-01", "gpt-b", Some("thr-gone")),
            ],
            None,
        ),
    );
    screen.get_by_label("thr-gone");
    screen.state_mut().frame.navigation.clear();
    screen.get_by_label("Known thread").click();
    steps(&mut screen);
    assert_eq!(
        screen.state().frame.navigation,
        [Navigation::SelectThread {
            project: ProjectId::new("proj-1").unwrap(),
            thread: ThreadId::new("thr-known").unwrap(),
        }]
    );
}

// Given: rows read / When: Copy CSV is clicked, with a column hidden / Then: the shown columns
//        of the rows read so far reach the clipboard and no page is asked
#[test]
fn copy_csv_puts_the_shown_columns_of_the_rows_read_on_the_clipboard() {
    let (mut screen, (tag, get)) = on_requests();
    answer(
        &mut screen,
        tag,
        page_reply(
            &get,
            vec![
                event("req-00", "gpt-a", None),
                event("req-01", "gpt-b", None),
            ],
            None,
        ),
    );
    click(&mut screen, "Choose the columns");
    screen
        .get_by_role_and_label(Role::CheckBox, "Status")
        .click();
    steps(&mut screen);
    screen.key_press(egui::Key::Escape);
    steps(&mut screen);

    screen
        .get_by_label(&icons::with_icon(icons::COPY, "Copy CSV"))
        .click();
    let mut copied = Vec::new();
    for _ in 0..4 {
        screen.step();
        copied.extend(
            screen
                .output()
                .platform_output
                .commands
                .iter()
                .filter_map(|command| match command {
                    egui::OutputCommand::CopyText(text) => Some(text.clone()),
                    _ => None,
                }),
        );
    }
    let text = copied.pop().expect("the CSV was copied");
    assert_eq!(
        text,
        "time,thread,model,cost_usd,input_tokens,output_tokens,ttft_ms,duration_ms\n\
         2026-01-07 12:00:00,,gpt-a,0.012500,1000,200,800,4000\n\
         2026-01-07 12:00:01,,gpt-b,0.012500,1000,200,800,4000\n"
    );
    assert!(asked(&mut screen).is_empty(), "copying reads nothing");
}

// Given: rows read / When: a request is recorded / Then: the view says so and reads nothing by
//        itself, and Refresh reads the first page again and replaces the rows
#[test]
fn a_notice_of_new_requests_waits_for_a_refresh() {
    let (mut screen, (tag, get)) = on_requests();
    answer(
        &mut screen,
        tag,
        page_reply(&get, vec![event("req-00", "gpt-a", None)], None),
    );
    screen
        .state_mut()
        .feature
        .event(&UiEvent::Diagnostics(DiagnosticsEvent::UsageChanged {
            change: UsageChange {
                runs: Vec::new(),
                all_runs: true,
            },
        }));
    steps(&mut screen);
    screen.get_by_label("Requests were recorded since these were read. Refresh to see them.");
    assert!(asked(&mut screen).is_empty(), "nothing is read by itself");

    click(
        &mut screen,
        &icons::with_icon(icons::ARROWS_CLOCKWISE, "Refresh"),
    );
    let ask = lists(&asked(&mut screen)).remove(0);
    assert!(ask.1.page.cursor.is_none());
    answer(
        &mut screen,
        ask.0,
        page_reply(
            &ask.1,
            vec![
                event("req-03", "gpt-n", None),
                event("req-00", "gpt-a", None),
            ],
            None,
        ),
    );
    screen.get_by_label("2 requests read");
    assert!(
        screen
            .query_by_label("Requests were recorded since these were read. Refresh to see them.")
            .is_none()
    );
}

// Given: a period with no retained request / Then: the view says so, and that rolled-up days
//        are not listed
#[test]
fn an_empty_log_says_what_it_does_not_hold() {
    let (mut screen, (tag, get)) = on_requests();
    answer(&mut screen, tag, page_reply(&get, Vec::new(), None));
    screen.get_by_label("No individual requests are retained for this period.");
    screen.get_by_label("Rolled-up days are not listed.");
}

// Given: another view / Then: the request log is not read while it is not drawn
#[test]
fn no_page_is_asked_while_another_view_is_drawn() {
    let (mut screen, (tag, get)) = on_requests();
    answer(
        &mut screen,
        tag,
        page_reply(&get, vec![event("req-00", "gpt-a", None)], None),
    );
    click(&mut screen, "Live");
    click(&mut screen, "Overview");
    for _ in 0..3 {
        let now = asked(&mut screen);
        assert!(lists(&now).is_empty(), "{now:?}");
    }
    click(&mut screen, "Request events");
    screen.get_by_label("gpt-a");
    assert!(
        lists(&asked(&mut screen)).is_empty(),
        "coming back keeps the rows read"
    );
}

// Given: the failed requests of the synthetic ledger, one of a thread the client knows
// When: Failed is chosen and a row is opened, at the two pane widths
// Then: the rows, the reason and the details are drawn in English, and the frames are saved to
//       `EVORCH_CORE_CLIENT_CAPTURE` when it is set
#[test]
fn the_failed_requests_and_an_open_row_are_drawn_at_two_pane_widths() {
    for width in [1008.0, 720.0] {
        let (mut screen, (tag, get)) = on_requests();
        screen.state_mut().in_pane = true;
        screen.set_size(egui::vec2(width, 760.0));
        add_thread(&mut screen, "thr-known", "Refactor the usage tab");
        answer(
            &mut screen,
            tag,
            page_reply(
                &get,
                vec![
                    event("req-00", "claude-opus", Some("thr-known")),
                    failed("req-01", "claude-opus"),
                    event("req-02", "gpt-5", None),
                    failed("req-03", "gpt-5"),
                    event("req-04", "claude-sonnet", Some("thr-known")),
                ],
                None,
            ),
        );
        click(&mut screen, "Failed");
        let ask = lists(&asked(&mut screen)).remove(0);
        answer(
            &mut screen,
            ask.0,
            page_reply(
                &ask.1,
                vec![
                    {
                        let mut one = failed("req-11", "claude-opus");
                        one.thread = Some(ThreadId::new("thr-known").unwrap());
                        one.role = Some("worker".into());
                        one.purpose = Some("agent".into());
                        one.provider = "anthropic".into();
                        one.profile = Some("work".into());
                        one.usage.output_tokens = 0;
                        one.tokens_per_second_x10 = None;
                        one.context = Some(workbench_protocol::namespaces::diagnostics::UsageRequestContext {
                            tokens: 48_210,
                            source: workbench_protocol::namespaces::diagnostics::UsageContextSource::ProviderContext,
                        });
                        one
                    },
                    failed("req-10", "gpt-5"),
                    failed("req-09", "claude-sonnet"),
                    failed("req-08", "gpt-5"),
                ],
                None,
            ),
        );
        click(&mut screen, "Request 2026-01-07 12:00:11 claude-opus");
        screen.get_by_label("Failed — Timeout");
        capture(&mut screen, &format!("request-events-failed-{width}"));
        assert_english(&screen);
    }
}

fn wheel(screen: &mut Harness<'_, Screen>, delta: egui::Vec2) {
    screen.hover_at(egui::pos2(200.0, 300.0));
    screen.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: egui::Modifiers::NONE,
    });
    steps(screen);
}

// Given: a pane too narrow for the table, scrolled to the right, and a list with older rows
// When: the list is scrolled down to its end / Then: the next page is asked once, and what
//       the end says (Loading…) is in view though the table is scrolled sideways
#[test]
fn the_next_page_is_asked_once_when_the_table_is_scrolled_sideways() {
    let (mut screen, (tag, get)) = on_requests();
    screen.state_mut().in_pane = true;
    screen.set_size(egui::vec2(420.0, 500.0));
    let rows: Vec<_> = (0..60)
        .map(|n| event(&format!("req-{n:02}"), &format!("model-{n:02}"), None))
        .collect();
    answer(&mut screen, tag, page_reply(&get, rows, Some("cursor-1")));
    assert!(
        lists(&asked(&mut screen)).is_empty(),
        "the end of the rows is out of view"
    );
    wheel(&mut screen, egui::vec2(-300.0, 0.0));
    assert!(
        screen.get_by_label("Time").rect().left() < 0.0,
        "the table is scrolled to the right"
    );
    let mut asks = Vec::new();
    for _ in 0..40 {
        wheel(&mut screen, egui::vec2(0.0, -400.0));
        asks.extend(lists(&asked(&mut screen)));
        if !asks.is_empty() {
            break;
        }
    }
    assert_eq!(asks.len(), 1, "the next page is asked once: {asks:?}");
    assert_eq!(
        asks[0].1.page.cursor.as_ref().map(PageCursor::as_str),
        Some("cursor-1")
    );
    let loading = screen.get_by_label("Loading…").rect();
    assert!(
        loading.left() >= 0.0 && loading.right() <= 420.0,
        "Loading… is in view: {loading:?}"
    );
    wheel(&mut screen, egui::vec2(0.0, -400.0));
    assert!(
        lists(&asked(&mut screen)).is_empty(),
        "not asked again while it waits"
    );
}
