//! The Context tab as the whole window opens it: from the conversation's header, from a request
//! of the Usage tab and from the Usage tab's own Context view, and how it follows the selected
//! thread.
use super::*;
use egui_kittest::kittest::NodeT;
use workbench_protocol::{commands::Command, namespaces::ConversationCommand};
use workbench_protocol::{
    ids::OperationId,
    namespaces::diagnostics::{
        ContextCompaction, ContextMessage, ContextMessageRole, ContextSegment, ContextWindow,
        ContextWindowSource, DiagnosticsQuery, DiagnosticsReply, GetRunContext, GetRunUsage,
        GetUsageRequests, ReadOutcome, RunContext, RunContextObservation, RunContextOverview,
        RunUsage, UsageContextSource, UsageRange, UsageRequestEvent, UsageRequestPage, UsageValue,
    },
    operation::{OperationState, OperationView},
};

const SIZE: egui::Vec2 = egui::vec2(1440.0, 900.0);
const A_MESSAGE: &str = "user · 340 · Run the auth tests";
const B_MESSAGE: &str = "user · 120 · Rebuild the index from scratch";

fn ready(operation_id: OperationId) -> OperationView {
    OperationView {
        operation_id,
        state: OperationState::Ready,
        revision: Revision(1),
        result: None,
    }
}

/// Everything the Diagnostics feature asked since the last call, in order.
fn asked(screen: &mut Screen) -> Vec<(u64, DiagnosticsQuery)> {
    screen.harness.run_steps(2);
    let mut asked = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        if let Action::Feature(FeatureAction {
            feature: FeatureId::Diagnostics,
            tag,
            request: FeatureRequest::Query(Query::Diagnostics(query)),
        }) = action
        {
            asked.push((tag, query));
        }
    }
    asked
}

fn contexts(asked: &[(u64, DiagnosticsQuery)]) -> Vec<(u64, GetRunContext)> {
    asked
        .iter()
        .filter_map(|(tag, query)| match query {
            DiagnosticsQuery::GetRunContext(get) => Some((*tag, get.clone())),
            _ => None,
        })
        .collect()
}

fn has(screen: &Screen, text: &str) -> bool {
    screen
        .harness
        .query_all_by_label_contains(text)
        .next()
        .is_some()
}

fn one_context(asked: &[(u64, DiagnosticsQuery)]) -> (u64, GetRunContext) {
    let mut found = contexts(asked);
    assert_eq!(found.len(), 1, "one context read was expected: {asked:?}");
    found.remove(0)
}

fn trends(asked: &[(u64, DiagnosticsQuery)]) -> Vec<(u64, GetUsageRequests)> {
    asked
        .iter()
        .filter_map(|(tag, query)| match query {
            DiagnosticsQuery::ListUsageRequests(get) if get.run.is_some() => {
                Some((*tag, get.clone()))
            }
            _ => None,
        })
        .collect()
}

fn measures(asked: &[(u64, DiagnosticsQuery)]) -> Vec<(u64, GetRunUsage)> {
    asked
        .iter()
        .filter_map(|(tag, query)| match query {
            DiagnosticsQuery::GetRunUsage(get) => Some((*tag, get.clone())),
            _ => None,
        })
        .collect()
}

fn one_measure(asked: &[(u64, DiagnosticsQuery)]) -> (u64, GetRunUsage) {
    let mut found = measures(asked);
    assert_eq!(found.len(), 1, "one size read was expected: {asked:?}");
    found.remove(0)
}

/// The core's answer to the read of a run's measured size: the provider's context of the
/// request that ended at `time`, or none.
fn measure_reply(get: &GetRunUsage, measured: Option<(u64, &str)>) -> DiagnosticsReply {
    DiagnosticsReply::RunUsage(Box::new(ReadOutcome {
        operation: ready(get.operation_id.clone()),
        data: Some(RunUsage {
            run: get.run.clone(),
            total: UsageValue::default(),
            latest: Default::default(),
            average: Default::default(),
            measured: measured.map(|(tokens, time)| RunContextObservation {
                tokens,
                source: UsageContextSource::ProviderContext,
                local_time: time.to_owned(),
            }),
            wall_ms: 0,
            running: false,
        }),
    }))
}

fn answer_with(screen: &mut Screen, tag: u64, reply: DiagnosticsReply) {
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Diagnostics,
        tag,
        FeatureReply::Query(Ok(QueryReply::Diagnostics(reply))),
    );
    screen.harness.run_steps(2);
}

fn context_of(get: &GetRunContext, message: &str, tokens: u64) -> DiagnosticsReply {
    let (role, text) = message.split_once(" · ").unwrap();
    let text = text.rsplit(" · ").next().unwrap();
    DiagnosticsReply::Context(Box::new(ReadOutcome {
        operation: ready(get.operation_id.clone()),
        data: Some(RunContext {
            overview: RunContextOverview {
                run: get.run.clone(),
                role: "orchestrator".into(),
                category: None,
                phase: "after_tool_round".into(),
                selected_model: Some("claude-opus".into()),
                updated_at_ms: 0,
                tools: vec!["read_file".into()],
                tools_omitted: 0,
                message_count: 1,
                compaction_checkpoints: 0,
                segments: vec![ContextSegment {
                    label: "user".into(),
                    tokens,
                }],
                window: Some(ContextWindow {
                    tokens: 200_000,
                    source: ContextWindowSource::Catalog,
                }),
                compaction: ContextCompaction {
                    enabled: true,
                    threshold_percent: 75,
                },
                snapshot_ref: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                    .into(),
            },
            messages: Page {
                items: vec![ContextMessage {
                    index: 0,
                    role: if role == "user" {
                        ContextMessageRole::User
                    } else {
                        ContextMessageRole::Assistant
                    },
                    summary: text.into(),
                    tokens,
                    listed: true,
                }],
                next_cursor: None,
                snapshot_revision: Revision(1),
            },
        }),
    }))
}

fn request(id: &str, run: &str, thread: &str, context: Option<u64>) -> UsageRequestEvent {
    let mut value = json!({
        "request_id": id, "at_ms": 1_700_000_000_000u64,
        "local_time": format!("2026-01-07 12:00:{}", &id[id.len() - 2..]),
        "thread": thread, "run": run,
        "provider": "anthropic", "model": "claude-opus", "failed": false,
        "finish_reason": "stop", "usage_reported": true, "duration_ms": 4_000,
        "usage": {"requests": 1, "failed": 0, "input_tokens": 90_000, "output_tokens": 200,
            "cache_read_tokens": 80_000, "cache_write_tokens": 0, "reasoning_tokens": 0,
            "recorded_cost_micro_usd": 12_500, "unpriced_tokens": 0, "unreported_requests": 0}});
    if let Some(tokens) = context {
        value["context"] = json!({"tokens": tokens, "source": "provider_context"});
    }
    serde_json::from_value(value).unwrap()
}

fn trend_reply(get: &GetUsageRequests, items: Vec<UsageRequestEvent>) -> DiagnosticsReply {
    DiagnosticsReply::UsageRequests(Box::new(ReadOutcome {
        operation: ready(get.operation_id.clone()),
        data: Some(UsageRequestPage {
            items,
            next_cursor: None,
        }),
    }))
}

fn add_child_run(screen: &Screen) {
    let run: RunSummary = view(json!({
        "id": "run-1b", "thread": "thr-1", "parent_run": "run-1", "role": "worker",
        "phase": "running", "revision": "4",
    }));
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .insert("run-1b".into(), run);
}

fn context_tabs(screen: &Screen) -> usize {
    screen
        .harness
        .state()
        .dock
        .iter_all_tabs()
        .filter(|(_, tab)| **tab == CoreTab::Context)
        .count()
}

fn front(screen: &Screen) -> CoreTab {
    screen.front_of_leaf(CoreTab::Context)
}

/// The window on thr-1, which has a root and a subagent run, with the Context tab opened from
/// the conversation's header and its two reads answered.
fn opened_on_thr_1() -> Screen {
    let mut screen = screen(SIZE);
    screen.settle();
    asked(&mut screen);
    add_child_run(&screen);
    screen.harness.get_by_label("Agent context").click();
    let now = asked(&mut screen);
    let (tag, get) = one_context(&now);
    assert_eq!(get.run.as_str(), "run-1b");
    let [(trend_tag, trend)] = &trends(&now)[..] else {
        panic!("one trend read was expected: {now:?}");
    };
    assert_eq!(trend.run.as_ref().map(RunId::as_str), Some("run-1b"));
    // The tab has no Usage period or filter of its own: its read is the run's own.
    assert_eq!(trend.range, UsageRange::AllTime);
    assert!(trend.filter.is_empty());
    let (measure_tag, measure) = one_measure(&now);
    assert_eq!(measure.run.as_str(), "run-1b");
    answer_with(&mut screen, tag, context_of(&get, A_MESSAGE, 340));
    answer_with(
        &mut screen,
        measure_tag,
        measure_reply(&measure, Some((96_000, "2026-01-07 12:00:02"))),
    );
    answer_with(
        &mut screen,
        *trend_tag,
        trend_reply(
            trend,
            vec![
                request("req-02", "run-1b", "thr-1", Some(96_000)),
                request("req-01", "run-1b", "thr-1", Some(64_000)),
            ],
        ),
    );
    screen
}

fn select(screen: &mut Screen, title: &str) {
    screen.harness.get_by_label(title).click();
    screen.settle();
    screen.harness.run_steps(2);
}

// Given: thr-1, whose root run-1 started a subagent run-1b, in front of its conversation
// When: the header's Agent context is pressed
// Then: a single Context tab opens beside the conversation on the latest run, whatever its
//       kind, and asks for the run's saved context and its newest requests, once each; the
//       figures that say how full it is are told apart, with the window and the threshold
#[test]
fn the_header_opens_the_context_tab_on_the_threads_latest_run() {
    let mut screen = opened_on_thr_1();
    assert_eq!(context_tabs(&screen), 1);
    assert_eq!(front(&screen), CoreTab::Context);
    screen.harness.get_by_label(A_MESSAGE);
    for label in [
        "Provider-measured",
        "96.0K tokens",
        "Provider context · 2026-01-07 12:00:02",
        "Checkpoint estimate",
        "serialized bytes / 4, not a measurement",
        "Window",
        "200.0K tokens",
        "Compaction",
        "starts at 75%",
        "All 2 retained requests of this run, 2026-01-07 12:00:01 to 2026-01-07 12:00:02.",
    ] {
        assert!(has(&screen, label), "{label}");
    }
    assert!(
        asked(&mut screen).is_empty(),
        "drawing again asks nothing more"
    );
    screen.capture("context-run");
}

// Given: the Context tab open on the thread's latest run and the conversation in front again
// When: the header's Agent context is pressed once more
// Then: the one Context tab is in front again, with what was read of the run on it; nothing is
//       asked again, as a button pressed twice is not a Refresh
#[test]
fn pressing_the_header_again_focuses_the_one_context_tab_and_reads_nothing() {
    let mut screen = opened_on_thr_1();
    shell::focus(&mut screen.harness.state_mut().dock, CoreTab::Conversation);
    screen.harness.run_steps(2);
    assert_ne!(front(&screen), CoreTab::Context);

    screen.harness.get_by_label("Agent context").click();
    let now = asked(&mut screen);
    assert!(now.is_empty(), "nothing is read again: {now:?}");
    assert_eq!(context_tabs(&screen), 1);
    assert_eq!(front(&screen), CoreTab::Context);
    screen.harness.get_by_label(A_MESSAGE);
    assert!(has(&screen, "96.0K tokens"));
}

// Given: the Context tab following thr-6's run-6, and a newer run of thr-6 that started since
// When: the header's Agent context is pressed on thr-6
// Then: the target is another run than the one in hand, so that run is read, and the old one
//       and its message are gone
#[test]
fn pressing_the_header_on_another_target_reads_that_run() {
    let mut screen = opened_on_thr_1();
    select(&mut screen, "Rebuild the search index");
    let now = asked(&mut screen);
    let (tag, get) = one_context(&now);
    assert_eq!(get.run.as_str(), "run-6");
    answer_with(&mut screen, tag, context_of(&get, B_MESSAGE, 120));
    let newer: RunSummary = view(json!({
        "id": "run-6b", "thread": "thr-6", "parent_run": "run-6", "role": "worker",
        "phase": "running", "revision": "4",
    }));
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .insert("run-6b".into(), newer);
    shell::focus(&mut screen.harness.state_mut().dock, CoreTab::Conversation);
    screen.harness.run_steps(2);

    screen.harness.get_by_label("Agent context").click();
    let now = asked(&mut screen);
    let (_, get) = one_context(&now);
    assert_eq!(get.run.as_str(), "run-6b");
    assert_eq!(trends(&now).len(), 1);
    assert!(screen.harness.query_by_label(B_MESSAGE).is_none());
}

// Given: the Context tab on thr-1's latest run
// When: thr-6, which has a run, is selected
// Then: thr-1's run and its message are gone at once, thr-6's latest run is read, and what it
//       holds is shown; thr-1's run is not read again
#[test]
fn the_context_tab_follows_the_selected_thread_to_its_latest_run() {
    let mut screen = opened_on_thr_1();
    select(&mut screen, "Rebuild the search index");
    assert!(screen.harness.query_by_label(A_MESSAGE).is_none());

    let now = asked(&mut screen);
    let (tag, get) = one_context(&now);
    assert_eq!(get.run.as_str(), "run-6");
    assert_eq!(trends(&now).len(), 1);
    assert!(screen.harness.query_by_label(A_MESSAGE).is_none());
    answer_with(&mut screen, tag, context_of(&get, B_MESSAGE, 120));
    screen.harness.get_by_label(B_MESSAGE);
    assert!(screen.harness.query_by_label(A_MESSAGE).is_none());
    assert_eq!(front(&screen), CoreTab::Context);
}

// Given: the Context tab on thr-1's latest run
// When: thr-2, which has no run, is selected
// Then: it says so, and none of thr-1's run, figures or messages stays; no read is made
#[test]
fn a_thread_without_a_run_shows_an_empty_context_and_nothing_of_the_last_one() {
    let mut screen = opened_on_thr_1();
    select(&mut screen, "Refactor storage writer");
    let now = asked(&mut screen);
    assert!(
        contexts(&now).is_empty() && trends(&now).is_empty(),
        "{now:?}"
    );
    screen.harness.get_by_label("No runs in this thread yet.");
    assert!(screen.harness.query_by_label(A_MESSAGE).is_none());
    assert!(!has(&screen, "96.0K tokens"));
    assert_eq!(context_tabs(&screen), 1);
}

// Given: the Context tab on thr-1, whose saved context cannot be read
// When: its requests are answered, and then thr-6 is selected and read fine
// Then: the failure is shown with its reason while the measured size of the run still is;
//       thr-6's context shows undisturbed
#[test]
fn an_unreadable_checkpoint_shows_its_reason_and_leaves_the_other_runs_alone() {
    let mut screen = screen(SIZE);
    screen.settle();
    asked(&mut screen);
    add_child_run(&screen);
    screen.harness.get_by_label("Agent context").click();
    let now = asked(&mut screen);
    let (tag, _unused) = one_context(&now);
    let [(trend_tag, trend)] = &trends(&now)[..] else {
        panic!("one trend read was expected: {now:?}");
    };
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Diagnostics,
        tag,
        FeatureReply::Query(Err(FeatureError::new(
            "The checkpoint could not be decoded.",
        )
        .with_code(workbench_protocol::errors::ErrorCode::StorageUnavailable))),
    );
    screen.harness.run_steps(2);
    let (measure_tag, measure) = one_measure(&now);
    answer_with(
        &mut screen,
        measure_tag,
        measure_reply(&measure, Some((64_000, "2026-01-07 12:00:01"))),
    );
    answer_with(
        &mut screen,
        *trend_tag,
        trend_reply(
            trend,
            vec![request("req-01", "run-1b", "thr-1", Some(64_000))],
        ),
    );
    assert!(has(&screen, "The checkpoint could not be decoded."));
    assert!(has(&screen, "64.0K tokens"));

    select(&mut screen, "Rebuild the search index");
    let now = asked(&mut screen);
    let (tag, get) = one_context(&now);
    answer_with(&mut screen, tag, context_of(&get, B_MESSAGE, 120));
    screen.harness.get_by_label(B_MESSAGE);
    assert!(!has(&screen, "The checkpoint could not be decoded."));
}

// Given: a request of thr-6's run in the Usage tab's Request events, the window on thr-1
// When: its details' Open context is pressed
// Then: the selection moves to thr-6 and the Context tab opens on that run, which is kept (read
//       once, not replaced by the thread's latest), and the Usage tab's own Context view shows
//       the same run without reading it again
#[test]
fn a_requests_open_context_opens_its_run_and_both_surfaces_share_one_read() {
    let mut screen = screen(SIZE);
    screen.settle();
    asked(&mut screen);
    screen.harness.get_by_label("Usage").click();
    asked(&mut screen);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Request events")
        .click();
    let now = asked(&mut screen);
    let page: Vec<_> = now
        .iter()
        .filter_map(|(tag, query)| match query {
            DiagnosticsQuery::ListUsageRequests(get) if get.run.is_none() => {
                Some((*tag, get.clone()))
            }
            _ => None,
        })
        .collect();
    let [(tag, get)] = &page[..] else {
        panic!("one page was expected: {now:?}");
    };
    assert_eq!(get.range, UsageRange::Last7Days);
    answer_with(
        &mut screen,
        *tag,
        trend_reply(get, vec![request("req-05", "run-6", "thr-6", Some(50_000))]),
    );
    screen
        .harness
        .get_by_role_and_label(
            egui::accesskit::Role::Button,
            "Request 2026-01-07 12:00:05 claude-opus",
        )
        .click();
    screen.harness.run_steps(2);
    screen
        .harness
        .query_all_by_label_contains("Open context")
        .next()
        .expect("Open context is drawn")
        .click();
    screen.settle();
    let now = asked(&mut screen);
    let (tag, get) = one_context(&now);
    assert_eq!(get.run.as_str(), "run-6");
    assert_eq!(trends(&now).len(), 1, "{now:?}");
    let (measure_tag, measure) = one_measure(&now);
    assert_eq!(measure.run.as_str(), "run-6");
    answer_with(
        &mut screen,
        measure_tag,
        measure_reply(&measure, Some((50_000, "2026-01-07 12:00:05"))),
    );
    assert_eq!(
        screen.harness.state().selected,
        Some(ThreadId::new("thr-6").unwrap())
    );
    assert_eq!(context_tabs(&screen), 1);
    assert_eq!(front(&screen), CoreTab::Context);
    answer_with(&mut screen, tag, context_of(&get, B_MESSAGE, 120));
    screen.harness.get_by_label(B_MESSAGE);

    // The Usage tab's Context view is the same state: it asks nothing to show the run.
    shell::focus(
        &mut screen.harness.state_mut().dock,
        CoreTab::Feature(FeatureId::Diagnostics),
    );
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Context")
        .click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label(B_MESSAGE);
    let now = asked(&mut screen);
    assert!(
        contexts(&now).is_empty() && measures(&now).is_empty(),
        "the saved context and the size are read once for both surfaces: {now:?}"
    );
}

// Given: the Context tab opened from the header
// When: its pane is drawn at the two widths the design is read at
// Then: the measured size, the estimate, the window and the threshold are all readable
#[test]
fn the_context_tab_reads_at_both_widths() {
    for width in [1008.0, 720.0, 2006.0, 1430.0] {
        let mut screen = screen(egui::vec2(width, 900.0));
        screen.settle();
        asked(&mut screen);
        add_child_run(&screen);
        screen.capture(&format!("header-{width}"));
        screen.harness.get_by_label("Agent context").click();
        let now = asked(&mut screen);
        let (tag, get) = one_context(&now);
        let [(trend_tag, trend)] = &trends(&now)[..] else {
            panic!("one trend read was expected: {now:?}");
        };
        let (measure_tag, measure) = one_measure(&now);
        answer_with(&mut screen, tag, context_of(&get, A_MESSAGE, 340));
        answer_with(
            &mut screen,
            measure_tag,
            measure_reply(&measure, Some((120_000, "2026-01-07 12:00:03"))),
        );
        answer_with(
            &mut screen,
            *trend_tag,
            trend_reply(
                trend,
                vec![
                    request("req-03", "run-1b", "thr-1", Some(120_000)),
                    request("req-02", "run-1b", "thr-1", Some(96_000)),
                    request("req-01", "run-1b", "thr-1", Some(64_000)),
                ],
            ),
        );
        for label in [
            "Provider-measured",
            "Checkpoint estimate",
            "Window",
            "Compaction",
        ] {
            screen.harness.get_by_label(label);
        }
        screen.capture(&format!("context-{width}"));
    }
}

// Given: a window so narrow that the header row has no room for another icon
// When: the header is drawn and More is opened
// Then: Agent context is offered in More, not in the row, and opens the one Context tab
#[test]
fn a_pane_too_narrow_for_the_icon_offers_agent_context_in_more() {
    let mut screen = screen(egui::vec2(520.0, 900.0));
    screen.settle();
    asked(&mut screen);
    assert!(!has(&screen, "Agent context"));
    screen.harness.get_by_label("More").click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Agent context").click();
    let now = asked(&mut screen);
    assert_eq!(one_context(&now).1.run.as_str(), "run-1");
    assert_eq!(context_tabs(&screen), 1);
    assert_eq!(front(&screen), CoreTab::Context);
}

// Given: the Context tab on thr-1's run, whose two reads are still on the way
// When: thr-6 is selected and its run is read and shown, and then thr-1's answers arrive
// Then: nothing of thr-1's run is drawn: what the tab shows is only what it asked last
#[test]
fn a_late_answer_for_the_thread_left_is_not_drawn() {
    let mut screen = screen(SIZE);
    screen.settle();
    asked(&mut screen);
    add_child_run(&screen);
    screen.harness.get_by_label("Agent context").click();
    let first = asked(&mut screen);
    let (late_tag, late_get) = one_context(&first);
    let late_trends = trends(&first);
    assert_eq!(late_trends.len(), 1);
    let (late_measure_tag, late_measure) = one_measure(&first);

    select(&mut screen, "Rebuild the search index");
    let now = asked(&mut screen);
    let (tag, get) = one_context(&now);
    assert_eq!(get.run.as_str(), "run-6");
    let (measure_tag, measure) = one_measure(&now);
    assert_eq!(measure.run.as_str(), "run-6");
    answer_with(&mut screen, tag, context_of(&get, B_MESSAGE, 120));
    answer_with(
        &mut screen,
        measure_tag,
        measure_reply(&measure, Some((50_000, "2026-01-07 12:00:05"))),
    );
    screen.harness.get_by_label(B_MESSAGE);
    assert!(has(&screen, "50.0K tokens"));

    answer_with(&mut screen, late_tag, context_of(&late_get, A_MESSAGE, 340));
    answer_with(
        &mut screen,
        late_measure_tag,
        measure_reply(&late_measure, Some((111_000, "2026-01-07 12:00:09"))),
    );
    answer_with(
        &mut screen,
        late_trends[0].0,
        trend_reply(
            &late_trends[0].1,
            vec![request("req-09", "run-1b", "thr-1", Some(111_000))],
        ),
    );
    screen.harness.get_by_label(B_MESSAGE);
    assert!(!has(&screen, A_MESSAGE));
    assert!(!has(&screen, "111.0K tokens"));
    assert!(
        has(&screen, "50.0K tokens"),
        "thr-6's size is still the one shown"
    );
}

// Given: the Usage tab, whose period is the last 7 days
// When: its Context view opens on thr-1's latest run and its reads are answered
// Then: the card says what the core measured of the run, whatever the period, while the chart is
//       the requests of the period and says it is; the standalone tab, not open here, is not asked
#[test]
fn the_usage_tabs_context_view_says_its_chart_is_under_the_usage_period() {
    let mut screen = screen(SIZE);
    screen.settle();
    asked(&mut screen);
    add_child_run(&screen);
    screen.harness.get_by_label("Usage").click();
    asked(&mut screen);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Context")
        .click();
    let now = asked(&mut screen);
    let (tag, get) = one_context(&now);
    assert_eq!(get.run.as_str(), "run-1b");
    let reads = trends(&now);
    let [(period_tag, period)] = &reads[..] else {
        panic!("one chart read was expected: {now:?}");
    };
    assert_eq!(period.range, UsageRange::Last7Days);
    let (measure_tag, measure) = one_measure(&now);
    assert_eq!(measure.run.as_str(), "run-1b");
    answer_with(&mut screen, tag, context_of(&get, A_MESSAGE, 340));
    answer_with(
        &mut screen,
        measure_tag,
        measure_reply(&measure, Some((120_000, "2026-01-07 12:00:03"))),
    );
    answer_with(
        &mut screen,
        *period_tag,
        trend_reply(
            period,
            vec![
                request("req-02", "run-1b", "thr-1", Some(96_000)),
                request("req-01", "run-1b", "thr-1", Some(64_000)),
            ],
        ),
    );
    assert!(has(&screen, "120.0K tokens"));
    assert!(has(
        &screen,
        "Under the Usage period and filters: Last 7 days."
    ));
    assert!(has(&screen, "All 2 retained matching requests of this run"));
    screen.capture("usage-context");
}

// Given: a run whose newest page of requests holds no request of the conversation at all (the
//        200 newest are side requests), and no saved checkpoint
// When: its Context tab is read
// Then: the chart has no point and asks for no older page, while the card says the size the core
//       chose among every retained request, with its source and time, and the checkpoint's
//       absence does not hide it
#[test]
fn the_size_is_shown_when_the_newest_page_holds_no_conversation_request() {
    let mut screen = opened_on_thr_1();
    select(&mut screen, "Rebuild the search index");
    let now = asked(&mut screen);
    let (tag, get) = one_context(&now);
    let [(trend_tag, trend)] = &trends(&now)[..] else {
        panic!("one chart read was expected: {now:?}");
    };
    let (measure_tag, measure) = one_measure(&now);
    let side = |n: usize| {
        let mut event = request(&format!("aux-{n:03}"), "run-6", "thr-6", Some(1_000));
        event.purpose = Some("title".into());
        event
    };
    answer_with(
        &mut screen,
        tag,
        DiagnosticsReply::Context(Box::new(ReadOutcome {
            operation: ready(get.operation_id.clone()),
            data: None,
        })),
    );
    answer_with(
        &mut screen,
        *trend_tag,
        DiagnosticsReply::UsageRequests(Box::new(ReadOutcome {
            operation: ready(trend.operation_id.clone()),
            data: Some(UsageRequestPage {
                items: (0..200).map(side).collect(),
                next_cursor: Some(workbench_protocol::ids::PageCursor::new("older").unwrap()),
            }),
        })),
    );
    answer_with(
        &mut screen,
        measure_tag,
        measure_reply(&measure, Some((88_000, "2025-12-01 09:00:00"))),
    );
    assert!(has(&screen, "88.0K tokens"));
    assert!(has(&screen, "Provider context · 2025-12-01 09:00:00"));
    assert!(has(&screen, "0 points drawn"));
    assert!(
        !has(&screen, "older ones are not loaded"),
        "the card does not depend on the page"
    );
    let now = asked(&mut screen);
    assert!(
        trends(&now).is_empty() && measures(&now).is_empty(),
        "no older page and no second read: {now:?}"
    );
}

// Given: a run whose size read fails
// When: the failure is shown and Retry is pressed, and the new read says no request reported one
// Then: the card says the usage could not be read, then that nothing was reported; the saved
//       context and the chart of the run are not read again
#[test]
fn the_card_tells_a_missing_observation_from_a_failed_read() {
    let mut screen = opened_on_thr_1();
    select(&mut screen, "Rebuild the search index");
    let now = asked(&mut screen);
    let (measure_tag, _) = one_measure(&now);
    assert!(has(&screen, "Reading the run's usage…"));
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Diagnostics,
        measure_tag,
        FeatureReply::Query(Err(FeatureError::new("The storage could not be read.")
            .with_code(workbench_protocol::errors::ErrorCode::StorageUnavailable))),
    );
    screen.harness.run_steps(2);
    assert!(has(&screen, "The run's usage could not be read"));

    screen.harness.get_by_label("Retry the size").click();
    let now = asked(&mut screen);
    assert!(
        contexts(&now).is_empty() && trends(&now).is_empty(),
        "only the size is read again: {now:?}"
    );
    let (measure_tag, measure) = one_measure(&now);
    answer_with(&mut screen, measure_tag, measure_reply(&measure, None));
    assert!(has(
        &screen,
        "No retained request of the conversation reported a context size"
    ));
}

const SNAPSHOT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A run's saved context with a message of each role, the way a person reads one.
fn rich_context(get: &GetRunContext) -> DiagnosticsReply {
    let line = |index, role, summary: &str, tokens| ContextMessage {
        index,
        role,
        summary: summary.into(),
        tokens,
        listed: true,
    };
    DiagnosticsReply::Context(Box::new(ReadOutcome {
        operation: ready(get.operation_id.clone()),
        data: Some(RunContext {
            overview: RunContextOverview {
                run: get.run.clone(),
                role: "worker".into(),
                category: None,
                phase: "after_tool_round".into(),
                selected_model: Some("claude-opus".into()),
                updated_at_ms: 0,
                tools: vec!["read_file".into(), "bash".into()],
                tools_omitted: 0,
                message_count: 5,
                compaction_checkpoints: 0,
                segments: vec![
                    ContextSegment {
                        label: "system".into(),
                        tokens: 6_200,
                    },
                    ContextSegment {
                        label: "tool result".into(),
                        tokens: 2_100,
                    },
                    ContextSegment {
                        label: "user".into(),
                        tokens: 340,
                    },
                ],
                window: Some(ContextWindow {
                    tokens: 200_000,
                    source: ContextWindowSource::Catalog,
                }),
                compaction: ContextCompaction {
                    enabled: true,
                    threshold_percent: 75,
                },
                snapshot_ref: SNAPSHOT.into(),
            },
            messages: Page {
                items: vec![
                    line(
                        0,
                        ContextMessageRole::System,
                        "You are a worker agent.",
                        6_200,
                    ),
                    line(1, ContextMessageRole::User, "Run the auth tests", 340),
                    line(
                        2,
                        ContextMessageRole::Assistant,
                        "→ bash cargo test -p auth",
                        60,
                    ),
                    line(3, ContextMessageRole::ToolResult, "running 41 tests", 2_100),
                    line(4, ContextMessageRole::Assistant, "All 41 tests pass.", 30),
                ],
                next_cursor: None,
                snapshot_revision: Revision(1),
            },
        }),
    }))
}

/// A long, mixed English and Japanese body, cut as the core cuts it at the reply bound.
fn long_body(
    get: &workbench_protocol::namespaces::diagnostics::GetContextMessage,
) -> DiagnosticsReply {
    let text: String = (1..=60)
        .map(|n| format!("test auth::case_{n:02} ... ok (認証テストの結果 {n})\n"))
        .collect();
    DiagnosticsReply::ContextMessage(Box::new(ReadOutcome {
        operation: ready(get.operation_id.clone()),
        data: Some(
            workbench_protocol::namespaces::diagnostics::ContextMessageBody {
                snapshot_ref: get.snapshot_ref.clone(),
                index: get.index,
                role: ContextMessageRole::ToolResult,
                text: workbench_protocol::namespaces::diagnostics::BoundedText {
                    total_bytes: 3 * text.len() as u64,
                    text,
                    truncated: true,
                },
            },
        ),
    }))
}

fn bodies(
    asked: &[(u64, DiagnosticsQuery)],
) -> Vec<(
    u64,
    workbench_protocol::namespaces::diagnostics::GetContextMessage,
)> {
    asked
        .iter()
        .filter_map(|(tag, query)| match query {
            DiagnosticsQuery::GetContextMessage(get) => Some((*tag, get.clone())),
            _ => None,
        })
        .collect()
}

// Given: the Context tab on a run whose saved context has a message of each role
// When: a tool result's row is opened, and then the role filter is narrowed
// Then: the body is asked for once with the list's checkpoint and drawn cut with its size, the
//       filter keeps only the messages of the role, and nothing else is read from the core
#[test]
fn a_message_of_the_context_tab_opens_to_its_body_and_the_role_filter_narrows_the_list() {
    for width in [1008.0, 720.0] {
        // Tall enough to draw the open body in full: the pane scrolls to it in a window of the usual height.
        let mut screen = screen(egui::vec2(width, 1500.0));
        screen.settle();
        asked(&mut screen);
        add_child_run(&screen);
        screen.harness.get_by_label("Agent context").click();
        let now = asked(&mut screen);
        let (tag, get) = one_context(&now);
        answer_with(&mut screen, tag, rich_context(&get));
        let (measure_tag, measure) = one_measure(&now);
        answer_with(
            &mut screen,
            measure_tag,
            measure_reply(&measure, Some((96_000, "2026-01-07 12:00:02"))),
        );
        for label in [
            "system · 6.2K · You are a worker agent.",
            "user · 340 · Run the auth tests",
            "tool result · 2.1K · running 41 tests",
        ] {
            screen.harness.get_by_label(label);
        }

        screen.capture(&format!("context-list-{width}"));
        screen
            .harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "Tool result")
            .click();
        screen.harness.run_steps(2);
        assert!(!has(&screen, "user · 340"));
        screen
            .harness
            .get_by_label("tool result · 2.1K · running 41 tests")
            .click();
        let now = asked(&mut screen);
        let [(body_tag, ask)] = &bodies(&now)[..] else {
            panic!("one body read was expected: {now:?}");
        };
        assert_eq!((ask.index, ask.snapshot_ref.as_str()), (3, SNAPSHOT));
        assert_eq!(ask.run, get.run);
        answer_with(&mut screen, *body_tag, long_body(ask));
        screen.harness.get_by_label("Message 3");
        assert!(has(&screen, "test auth::case_01 ... ok"));
        assert!(has(&screen, "Showing the first"));
        assert!(
            asked(&mut screen).is_empty(),
            "drawing the body asks nothing"
        );
        screen.capture(&format!("context-body-{width}"));

        screen
            .harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "Assistant")
            .click();
        screen.harness.run_steps(2);
        screen
            .harness
            .get_by_label("assistant · 60 · → bash cargo test -p auth");
        screen
            .harness
            .get_by_label("assistant · 30 · All 41 tests pass.");
        assert!(!has(&screen, "user · 340"));
        assert!(!has(&screen, "system · 6.2K"));
        assert!(
            asked(&mut screen).is_empty(),
            "the filter is local: nothing is asked"
        );
        screen.capture(&format!("context-filter-{width}"));
    }
}

// Given: the More menu of the header
// Then: Send queued sooner has a short name and, apart from what it shows when hovered, the
//       description for assistive technology from the first frame; pressing it sends the one
//       delivery command for the selected thread and closes the menu
#[test]
fn send_queued_sooner_is_named_described_and_sends_one_command() {
    const ABOUT: &str = "Delivers queued messages at the next model request instead of when the agent stops. Doesn't interrupt the current reply.";
    let mut screen = screen(SIZE);
    screen.settle();
    asked(&mut screen);
    while screen.actions.try_recv().is_ok() {}
    screen.harness.get_by_label("More").click();
    screen.harness.run_steps(3);

    let item = screen.harness.get_by_label("Send queued sooner");
    assert_eq!(item.accesskit_node().description().as_deref(), Some(ABOUT));
    assert!(!has(&screen, ABOUT), "not shown before it is hovered");
    item.hover();
    screen.harness.run_steps(6);
    screen.harness.get_by_label(ABOUT);
    screen.capture("more-menu");

    screen.harness.get_by_label("Send queued sooner").click();
    screen.harness.run_steps(3);
    let mut sent = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        if let Action::Command { command, .. } = action {
            sent.push(command);
        }
    }
    assert!(
        matches!(
            sent.as_slice(),
            [Command::Conversation(
                ConversationCommand::DeliverFollowUpsNextTurn(target)
            )] if target.thread.as_str() == "thr-1"
        ),
        "{sent:?}"
    );
    assert!(!has(&screen, "Send queued sooner"), "the menu closed");
}
