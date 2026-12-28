//! The cost of the selected thread in the conversation's header and status line, and
//! the Usage tab's Live view, in the whole window.
use super::*;
use workbench_protocol::{
    namespaces::diagnostics::{
        DiagnosticsQuery, DiagnosticsReply, GetLiveUsage, LIVE_USAGE_MINUTES, LaneUsage, LiveUsage,
        ReadOutcome, ThreadUsage, UsageTotals, UsageValue,
    },
    namespaces::{ExecutionQuery, ExecutionReply, execution::RunRef},
    operation::{OperationState, OperationView},
};

fn ready(operation_id: workbench_protocol::ids::OperationId) -> OperationView {
    OperationView {
        operation_id,
        state: OperationState::Ready,
        revision: Revision(1),
        result: None,
    }
}

fn diagnostics_asked(actions: impl IntoIterator<Item = Action>) -> Vec<(u64, DiagnosticsQuery)> {
    actions
        .into_iter()
        .filter_map(|action| match action {
            Action::Feature(FeatureAction {
                feature: FeatureId::Diagnostics,
                tag,
                request: FeatureRequest::Query(Query::Diagnostics(query)),
            }) => Some((tag, query)),
            _ => None,
        })
        .collect()
}

fn drain(screen: &mut Screen) -> Vec<Action> {
    screen.harness.run_steps(2);
    let mut actions = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        actions.push(action);
    }
    actions
}

fn value(requests: u64, micro_usd: u64, incomplete: bool) -> UsageValue {
    UsageValue {
        totals: UsageTotals {
            requests,
            input_tokens: 1_000 * requests,
            recorded_cost_micro_usd: micro_usd,
            ..Default::default()
        },
        incomplete,
    }
}

fn reply(screen: &mut Screen, tag: u64, reply: DiagnosticsReply) {
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Diagnostics,
        tag,
        FeatureReply::Query(Ok(QueryReply::Diagnostics(reply))),
    );
    screen.harness.run_steps(2);
}

fn models_asked(actions: &[Action]) -> Vec<(u64, RunRef)> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Feature(FeatureAction {
                feature: FeatureId::Execution,
                tag,
                request: FeatureRequest::Query(Query::Execution(ExecutionQuery::GetRun(target))),
            }) => Some((*tag, target.clone())),
            _ => None,
        })
        .collect()
}

fn model_reply(screen: &mut Screen, tag: u64, target: &RunRef, model: Option<&str>) {
    let run = view(json!({
        "summary": {"id": target.run, "thread": target.thread, "role": "worker",
            "phase": "done", "revision": "4"},
        "name": "Agent",
        "model": model,
        "lifecycle": "terminal",
        "source": if model.is_some() { "live" } else { "history_only" },
        "child_count": 0, "revision": "4",
    }));
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Execution,
        tag,
        FeatureReply::Query(Ok(QueryReply::Execution(ExecutionReply::Run(run)))),
    );
    screen.harness.run_steps(2);
}

fn assert_model_left_of_cost(screen: &Screen, model: &str, cost: &str) -> egui::Rect {
    let model_rect = screen.harness.get_by_label(model).rect();
    let cost_rect = screen.harness.get_by_label(cost).rect();
    assert!(model_rect.right() <= cost_rect.left());
    assert!(model_rect.y_range().intersects(cost_rect.y_range()));
    let conversation = screen
        .harness
        .state()
        .dock
        .find_tab(&CoreTab::Conversation)
        .unwrap();
    let leaf = screen
        .harness
        .state()
        .dock
        .leaf(conversation.node_path())
        .unwrap();
    assert!(leaf.rect.contains_rect(cost_rect));
    model_rect
}

fn live() -> LiveUsage {
    let spent = |requests: u64, micro: u64| UsageTotals {
        requests,
        input_tokens: 4_000 * requests,
        output_tokens: 300 * requests,
        cache_read_tokens: 2_500 * requests,
        recorded_cost_micro_usd: micro,
        ..Default::default()
    };
    let mut minutes = vec![UsageTotals::default(); LIVE_USAGE_MINUTES];
    for (ago, requests, micro) in [
        (1, 2, 90_000),
        (3, 1, 40_000),
        (4, 3, 120_000),
        (9, 1, 35_000),
        (14, 2, 80_000),
        (22, 4, 190_000),
        (31, 1, 30_000),
        (47, 2, 85_000),
        (58, 3, 110_000),
        (96, 2, 70_000),
        (140, 1, 45_000),
    ] {
        minutes[LIVE_USAGE_MINUTES - ago] = spent(requests, micro);
    }
    let day_start_ms = 1_788_048_000_000;
    LiveUsage {
        as_of_ms: day_start_ms + 14 * 3_600_000,
        minutes,
        local_day: "2026-08-30".into(),
        day_start_ms,
        day_end_ms: day_start_ms + 24 * 3_600_000,
        today: spent(22, 895_000),
        month: spent(310, 12_400_000),
        quota_windows: Vec::new(),
    }
}

// Given: the selected thread, which the core knows
// When: the core answers its usage with a lower bound for the whole thread
// Then: the header reads the whole thread's cost, the status line the main agent's, and before
//       the answer both read a dash
#[test]
fn the_header_and_status_line_show_the_cost_of_the_selected_thread() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let asked = diagnostics_asked(screen.settle());
    let (tag, get) = asked
        .into_iter()
        .find_map(|(tag, query)| match query {
            DiagnosticsQuery::GetThreadUsage(get) => Some((tag, get)),
            _ => None,
        })
        .expect("the usage of the selected thread was asked");
    assert_eq!(get.thread.as_str(), "thr-1");
    screen.harness.get_by_label("Total cost $—");
    screen.harness.get_by_label("$—");

    reply(
        &mut screen,
        tag,
        DiagnosticsReply::ThreadUsage(Box::new(ReadOutcome {
            operation: ready(get.operation_id),
            data: Some(ThreadUsage {
                wall_ms: 0,
                running: false,
                thread: get.thread,
                total: value(14, 2_500_000, true),
                conversation: value(9, 750_000, false),
                current_root_latest: None,
                conversation_average: Default::default(),
                lanes: Default::default(),
            }),
        })),
    );
    screen.harness.get_by_label("Total cost $2.50*");
    screen.harness.get_by_label("$0.75");
    screen.capture("conversation-cost");
}

// Given: the selected thread, whose usage answer carries a closed-or-detached lane's cost
// When: the answer arrives
// Then: the header's total adds the lane to the thread, and its hover splits the thread, its
//       subagents and the lanes apart; no read of the lane thread itself is made
#[test]
fn the_header_total_adds_the_cost_of_the_lanes_the_thread_opened() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let actions = screen.settle();
    let [(root_tag, root)] = &models_asked(&actions)[..] else {
        panic!("expected one root read");
    };
    assert_eq!(root.run.as_str(), "run-1");
    model_reply(&mut screen, *root_tag, root, Some("work/gpt-5"));
    let asked = diagnostics_asked(actions);
    let (tag, get) = asked
        .iter()
        .find_map(|(tag, query)| match query {
            DiagnosticsQuery::GetThreadUsage(get) if get.thread.as_str() == "thr-1" => {
                Some((*tag, get.clone()))
            }
            _ => None,
        })
        .expect("the usage of the selected thread was asked");
    assert!(
        asked.iter().all(|(_, query)| !matches!(query,
            DiagnosticsQuery::GetThreadUsage(get) if get.thread.as_str() != "thr-1")),
        "the lanes come with the thread's answer, not with reads of their own"
    );
    reply(
        &mut screen,
        tag,
        DiagnosticsReply::ThreadUsage(Box::new(ReadOutcome {
            operation: ready(get.operation_id),
            data: Some(ThreadUsage {
                wall_ms: 0,
                running: false,
                thread: get.thread,
                total: value(3, 2_000_000, false),
                conversation: value(1, 1_500_000, false),
                current_root_latest: None,
                conversation_average: Default::default(),
                lanes: LaneUsage {
                    lanes: 2,
                    total: value(2, 500_000, false),
                },
            }),
        })),
    );
    assert_model_left_of_cost(&screen, "work/gpt-5", "Total cost $2.50");
    screen.harness.get_by_label("Total cost $2.50").hover();
    screen.harness.run_steps(4);
    screen.harness.get_by_label_contains("This thread: $1.50");
    screen.harness.get_by_label_contains("Subagents: $0.50");
    screen.harness.get_by_label_contains("Lanes (2): $0.50");
    screen.capture("lanes-hover");
}

#[test]
fn the_model_follows_the_selected_root_and_not_late_replies_or_subagents() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let child: RunSummary = view(json!({
        "id": "run-child", "thread": "thr-1", "parent_run": "run-1",
        "role": "worker", "phase": "running", "revision": "4",
    }));
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .insert(child.id.to_string(), child);
    let actions = screen.settle_with(&|_, reply| {
        if let WorkspaceReply::ThreadDetail(detail) = reply
            && detail.thread.as_str() == "thr-1"
        {
            detail.root_run = None;
        }
    });
    let reads = models_asked(&actions);
    let find = |id: &str| {
        reads
            .iter()
            .find(|(_, target)| target.run.as_str() == id)
            .unwrap()
    };
    let (root_tag, root) = find("run-1");
    let (child_tag, child) = find("run-child");
    model_reply(&mut screen, *child_tag, child, Some("other/child"));

    screen.harness.get_by_label("Shell jobs tab").click();
    screen.settle();
    let execution = CoreTab::Feature(FeatureId::Execution);
    assert_ne!(screen.front_of_leaf(execution), execution);
    assert!(screen.harness.query_by_label("other/child").is_none());
    screen.harness.get_by_label("Total cost $—");

    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    assert!(
        models_asked(&screen.settle()).is_empty(),
        "no root is known"
    );
    model_reply(&mut screen, *root_tag, root, Some("work/first-root"));
    assert!(screen.harness.query_by_label("work/first-root").is_none());
    screen.harness.get_by_label("Total cost $—");

    screen.harness.get_by_label("Fix login redirect").click();
    screen.harness.run_steps(2);
    assert!(
        models_asked(&screen.settle()).is_empty(),
        "the root is cached"
    );
    assert_model_left_of_cost(&screen, "work/first-root", "Total cost $—");

    // ThreadDetail names a different root that isn't in the summary cache.
    screen
        .harness
        .get_by_label("Rebuild the search index")
        .click();
    screen.harness.run_steps(2);
    let actions = screen.settle_with(&|_, reply| {
        if let WorkspaceReply::ThreadDetail(detail) = reply
            && detail.thread.as_str() == "thr-6"
        {
            detail.root_run = Some(RunId::new("run-replacement").unwrap());
        }
    });
    let reads = models_asked(&actions);
    let (tag, target) = reads
        .iter()
        .find(|(_, target)| target.run.as_str() == "run-replacement")
        .unwrap();
    assert!(screen.harness.query_by_label("work/first-root").is_none());
    model_reply(&mut screen, *tag, target, None);
    assert!(
        models_asked(&screen.settle()).is_empty(),
        "no repeated read for a history-only root"
    );
    screen.harness.get_by_label("Total cost $—");
}

#[test]
fn conversation_header_follows_fallback_without_reopening() {
    use workbench_protocol::{events::UiEvent, namespaces::ExecutionEvent};

    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let [(first, root)] = &models_asked(&screen.settle())[..] else {
        panic!("expected one root read");
    };
    let changed = |screen: &Screen, thread: &str| {
        screen
            .shared
            .lock()
            .unwrap()
            .features
            .event(&UiEvent::Execution(
                ExecutionEvent::ThreadExecutionChanged {
                    thread: ThreadId::new(thread).unwrap(),
                    goal: None,
                },
            ));
    };
    model_reply(&mut screen, *first, root, Some("personal/alpha"));
    changed(&screen, "other");
    assert!(models_asked(&drain(&mut screen)).is_empty());

    let refresh = |screen: &mut Screen| {
        let [(tag, target)] = &models_asked(&drain(screen))[..] else {
            panic!("expected a root model refresh");
        };
        assert_eq!(target, root);
        *tag
    };
    changed(&screen, root.thread.as_str());
    let second = refresh(&mut screen);
    assert_model_left_of_cost(&screen, "personal/alpha", "Total cost $—");
    // The provider changes while the model-only refresh is outstanding.
    changed(&screen, root.thread.as_str());
    assert!(models_asked(&drain(&mut screen)).is_empty());
    model_reply(&mut screen, second, root, Some("personal/beta"));
    assert_model_left_of_cost(&screen, "personal/beta", "Total cost $—");
    let third = refresh(&mut screen);
    model_reply(&mut screen, third, root, Some("backup/beta"));
    assert_model_left_of_cost(&screen, "backup/beta", "Total cost $—");
    assert!(models_asked(&drain(&mut screen)).is_empty());
}

#[test]
fn a_long_root_model_leaves_room_for_cost_and_can_be_read_on_hover() {
    let mut screen = screen(egui::vec2(960.0, 600.0));
    let [(tag, target)] = &models_asked(&screen.settle())[..] else {
        panic!("expected one root read");
    };
    let long = format!("work/{}", "wide-model-name-".repeat(12));
    let cost_y = screen
        .harness
        .get_by_label("Total cost $—")
        .rect()
        .y_range();
    model_reply(&mut screen, *tag, target, Some(&long));
    let rect = assert_model_left_of_cost(&screen, &long, "Total cost $—");
    assert_eq!(
        screen
            .harness
            .get_by_label("Total cost $—")
            .rect()
            .y_range(),
        cost_y
    );
    screen.capture("long-model");
    screen.harness.hover_at(rect.center());
    screen.harness.run_steps(4);
    assert_eq!(screen.harness.query_all_by_label(&long).count(), 2);
    screen.capture("long-model-hover");
}

// Given: the Usage tab opened from the footer
// When: Live is chosen and the core answers
// Then: the live usage is asked once, drawn with the pace and forecasts, and no Refresh is offered
#[test]
fn the_usage_tab_draws_the_live_view_and_offers_no_refresh_in_it() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.harness.get_by_label("Usage").click();
    drain(&mut screen);
    assert!(screen.harness.query_by_label("Refresh").is_none());
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Live")
        .click();
    let asked = diagnostics_asked(drain(&mut screen));
    let lives: Vec<(u64, GetLiveUsage)> = asked
        .into_iter()
        .filter_map(|(tag, query)| match query {
            DiagnosticsQuery::GetLiveUsage(get) => Some((tag, get)),
            _ => None,
        })
        .collect();
    let [(tag, get)] = lives.as_slice() else {
        panic!("one live read was expected, got {}", lives.len());
    };
    reply(
        &mut screen,
        *tag,
        DiagnosticsReply::LiveUsage(Box::new(ReadOutcome {
            operation: ready(get.operation_id.clone()),
            data: Some(live()),
        })),
    );
    for label in [
        "Burn rate",
        "Requests per minute",
        "Tokens per minute",
        "$12.40",
    ] {
        screen.harness.get_by_label(label);
    }
    assert!(screen.harness.query_by_label("Refresh").is_none());
    screen.capture("usage-live");
}

fn requested(
    actions: Vec<Action>,
) -> Vec<(
    u64,
    workbench_protocol::namespaces::diagnostics::GetUsageRequests,
)> {
    diagnostics_asked(actions)
        .into_iter()
        .filter_map(|(tag, query)| match query {
            DiagnosticsQuery::ListUsageRequests(get) => Some((tag, get)),
            _ => None,
        })
        .collect()
}

fn logged(
    id: &str,
    thread: &str,
) -> workbench_protocol::namespaces::diagnostics::UsageRequestEvent {
    serde_json::from_value(json!({
        "request_id": id, "at_ms": 1_700_000_000_000u64,
        "local_time": "2026-01-07 12:00:00", "thread": thread,
        "provider": "openai", "model": format!("model-of-{id}"), "failed": false,
        "finish_reason": "stop", "usage_reported": true, "duration_ms": 4_000,
        "usage": {"requests": 1, "failed": 0, "input_tokens": 100, "output_tokens": 10,
            "cache_read_tokens": 0, "cache_write_tokens": 0, "reasoning_tokens": 0,
            "recorded_cost_micro_usd": 1_000, "unpriced_tokens": 0, "unreported_requests": 0}}))
    .unwrap()
}

// Given: the Usage tab in front of the conversation, on Request events, with a row of a thread
//        that is open in this client and a row of one that is not
// When: the thread of the first row is followed, and then the one that is not open
// Then: the selection moves to the thread, its history is read, and the Conversation tab is in
//       front; the thread that is not open changes nothing
#[test]
fn following_the_thread_of_a_request_brings_its_conversation_to_the_front() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    let thr_4 = ThreadId::new("thr-4").unwrap();
    let title = screen
        .shared
        .lock()
        .unwrap()
        .cache
        .threads
        .get("thr-4")
        .expect("thr-4 is known")
        .title
        .clone();
    screen.harness.get_by_label("Usage").click();
    drain(&mut screen);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Request events")
        .click();
    let asks = requested(drain(&mut screen));
    let [(tag, get)] = asks.as_slice() else {
        panic!("one page was expected, got {}", asks.len());
    };
    reply(
        &mut screen,
        *tag,
        DiagnosticsReply::UsageRequests(Box::new(ReadOutcome {
            operation: ready(get.operation_id.clone()),
            data: Some(
                workbench_protocol::namespaces::diagnostics::UsageRequestPage {
                    items: vec![logged("known", "thr-4"), logged("gone", "thr-gone")],
                    next_cursor: None,
                },
            ),
        })),
    );
    assert_ne!(
        front_of_conversation_leaf(&screen),
        CoreTab::Conversation,
        "the Usage tab is in front"
    );
    let before = screen.harness.state().selected.clone();

    screen.harness.get_by_label("thr-gone");
    screen.harness.get_by_label("thr-gone").click();
    let actions = screen.settle();
    assert_ne!(front_of_conversation_leaf(&screen), CoreTab::Conversation);
    assert_eq!(screen.harness.state().selected, before);
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, Action::History(..))),
        "a thread that is not open reads no history"
    );

    screen.harness.get_by_label(&title).click();
    let actions = screen.settle();
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, Action::History(thread, None, _) if *thread == thr_4)),
        "the history of thr-4 is read"
    );
    assert_eq!(screen.harness.state().selected, Some(thr_4));
    assert_eq!(front_of_conversation_leaf(&screen), CoreTab::Conversation);
}
