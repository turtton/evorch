//! The filter of the Usage tab: chosen in a menu, shown as chips, sent to the core by id and
//! kept while the views are switched. A read made under another filter is never shown under
//! this one.
use super::*;
use workbench_protocol::{
    ids::ProjectId,
    namespaces::diagnostics::{
        CurrentCost, GetLiveUsage, LiveUsage, UsageChange, UsageFacets, UsageModelRef,
    },
};

fn facets() -> UsageFacets {
    UsageFacets {
        models: vec![
            UsageModelRef {
                provider: "anthropic".into(),
                model: "opus".into(),
            },
            UsageModelRef {
                provider: "openai".into(),
                model: "gpt".into(),
            },
        ],
        roles: vec!["reviewer".into(), "worker".into()],
        purposes: vec!["agent".into(), "title".into()],
        projects: vec![ProjectId::new("p").unwrap()],
    }
}

/// An answer to `get` that counts `requests` requests and lists the facets of the period.
fn summary_reply(get: &GetUsageSummary, requests: u64, excluded: u64) -> FeatureReply {
    summary_reply_older(get, requests, excluded, 0)
}

/// [`summary_reply`] that also left out `older` retained requests of more than 90 days.
fn summary_reply_older(
    get: &GetUsageSummary,
    requests: u64,
    excluded: u64,
    older: u64,
) -> FeatureReply {
    let FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::Usage(mut outcome)))) =
        usage(get, OperationState::Ready, 0)
    else {
        unreachable!("the fixture answers a usage summary");
    };
    let data = outcome.data.as_mut().expect("a ready summary");
    data.facets = facets();
    data.rolled_up_requests_excluded = excluded;
    data.older_requests_excluded = older;
    if requests == 0 {
        data.totals = UsageTotals::default();
        data.days.clear();
        data.models.clear();
    } else {
        data.totals.requests = requests;
    }
    FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::Usage(
        outcome,
    ))))
}

fn button(screen: &mut Harness<'_, Screen>, label: &str) {
    screen.get_by_role_and_label(Role::Button, label).click();
    steps(screen);
}

/// The tab drawn with the facets of a period that holds two models and a project.
fn with_facets() -> Harness<'static, Screen> {
    let mut screen = screen(Box::<DiagnosticsFeature>::default(), Some("t1"));
    let first = asked(&mut screen);
    assert!(
        summary_of(&first[0]).filter.is_empty() && summary_of(&first[1]).filter.is_empty(),
        "nothing is filtered at first"
    );
    let get = summary_of(&first[1]).clone();
    answer(&mut screen, first[1].tag, summary_reply(&get, 4, 0));
    screen
}

fn pick_model(screen: &mut Harness<'_, Screen>, model: &str) {
    button(screen, "Add a usage filter");
    button(screen, "Model");
    button(screen, model);
}

// Given: a period with two models / When: one is chosen in the menu
// Then: the question is asked again with that model by id, a chip says so and the cost of
//       today in the footer is neither asked again nor filtered
#[test]
fn a_chosen_model_is_asked_by_id_and_shown_as_a_chip_that_removes_it() {
    let mut screen = with_facets();
    let today_before = screen
        .state_mut()
        .feature
        .as_diagnostics()
        .unwrap()
        .today_cost();

    pick_model(&mut screen, "anthropic / opus");
    let now = asked(&mut screen);
    assert_eq!(now.len(), 1, "only the usage is asked again: {now:?}");
    let get = summary_of(&now[0]).clone();
    assert_eq!(get.filter.provider.as_deref(), Some("anthropic"));
    assert_eq!(get.filter.model.as_deref(), Some("opus"));
    assert!(get.filter.project.is_none() && get.filter.thread.is_none());
    screen.get_by_label("Loading usage…");
    screen.get_by_role_and_label(Role::Button, "Remove filter Model: anthropic / opus");

    answer(&mut screen, now[0].tag, summary_reply(&get, 2, 0));
    screen.get_by_label("2");
    assert_eq!(
        screen
            .state_mut()
            .feature
            .as_diagnostics()
            .unwrap()
            .today_cost(),
        today_before,
        "the footer's cost of today is not a filtered figure"
    );

    button(&mut screen, "Remove filter Model: anthropic / opus");
    let now = asked(&mut screen);
    assert_eq!(now.len(), 1);
    assert!(summary_of(&now[0]).filter.is_empty());
    assert!(
        screen
            .query_by_role_and_label(Role::Button, "Remove filter Model: anthropic / opus")
            .is_none()
    );
}

// Given: a question under one filter that is still open / When: the filter changes and the old
//        answer arrives late
// Then: the late answer is dropped and the new one is shown
#[test]
fn an_answer_to_an_earlier_filter_is_never_shown_under_the_new_one() {
    let mut screen = with_facets();
    pick_model(&mut screen, "anthropic / opus");
    let first = asked(&mut screen);
    let opus = summary_of(&first[0]).clone();

    button(&mut screen, "Remove filter Model: anthropic / opus");
    pick_model(&mut screen, "openai / gpt");
    let rest = asked(&mut screen);
    let gpt = summary_of(rest.last().expect("the new question")).clone();
    assert_eq!(gpt.filter.model.as_deref(), Some("gpt"));
    assert_ne!(gpt.operation_id, opus.operation_id);

    answer(&mut screen, first[0].tag, summary_reply(&opus, 77, 0));
    screen.get_by_label("Loading usage…");
    assert!(screen.query_by_label("77").is_none());

    answer(
        &mut screen,
        rest.last().unwrap().tag,
        summary_reply(&gpt, 5, 0),
    );
    assert!(screen.query_by_label("Loading usage…").is_none());
    screen.get_by_label("5");
}

// Given: a filter / When: the Live view is opened, the Overview again, and the Context
// Then: Live asks under the same filter, the Overview keeps its answer and chips, and the
//       Context says the filter does not narrow a saved context
#[test]
fn the_filter_is_kept_across_the_views_and_does_not_narrow_the_context() {
    let mut screen = with_facets();
    pick_model(&mut screen, "openai / gpt");
    let asked_now = asked(&mut screen);
    let get = summary_of(&asked_now[0]).clone();
    answer(&mut screen, asked_now[0].tag, summary_reply(&get, 3, 0));

    button(&mut screen, "Live");
    let live = asked(&mut screen);
    let live_get = live
        .iter()
        .find_map(|action| match query_of(action) {
            Query::Diagnostics(DiagnosticsQuery::GetLiveUsage(get)) => Some(get.clone()),
            _ => None,
        })
        .expect("the Live view asks under the filter");
    assert_eq!(live_get.filter, get.filter);
    screen.get_by_role_and_label(Role::Button, "Remove filter Model: openai / gpt");

    button(&mut screen, "Overview");
    screen.get_by_role_and_label(Role::Button, "Remove filter Model: openai / gpt");
    screen.get_by_label("3");
    assert!(
        asked(&mut screen).is_empty(),
        "coming back asks nothing while the answer is fresh"
    );

    button(&mut screen, "Context");
    screen.get_by_label(filter::CONTEXT_NOTE);
    assert!(
        screen
            .query_by_role_and_label(Role::Button, "Add a usage filter")
            .is_none(),
        "the Context view has no filter of its own"
    );
    button(&mut screen, "Overview");
    screen.get_by_role_and_label(Role::Button, "Remove filter Model: openai / gpt");
}

// Given: threads in the cache / When: one is chosen
// Then: the question names it by id and the tab says that only retained requests are counted
//       and how many requests of rolled-up days are left out
#[test]
fn a_thread_filter_names_the_thread_by_id_and_says_what_it_leaves_out() {
    let mut screen = with_facets();
    for (id, title) in [("t1", "Fix login"), ("t2", "Refactor usage")] {
        let summary = serde_json::from_value(serde_json::json!({
            "id": id, "project": "p", "title": title, "state": "idle",
            "revision": "1", "updated_at": id.trim_start_matches('t'),
        }))
        .unwrap();
        screen.state_mut().cache.threads.insert(id.into(), summary);
    }
    button(&mut screen, "Add a usage filter");
    button(&mut screen, "Thread");
    screen.get_by_role_and_label(Role::Button, "Fix login (this thread)");
    button(&mut screen, "Refactor usage");

    let now = asked(&mut screen);
    let (ask, get) = now
        .iter()
        .find_map(|action| match query_of(action) {
            Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(get)) => {
                Some((action, get.clone()))
            }
            _ => None,
        })
        .expect("the usage is asked under the thread");
    assert_eq!(get.filter.thread.as_ref().map(ThreadId::as_str), Some("t2"));
    screen.get_by_label(
        "Thread filter counts retained requests of the last 90 days only: Rolled-up days keep no thread.",
    );
    answer(&mut screen, ask.tag, summary_reply_older(&get, 1, 12, 5));
    screen.get_by_role_and_label(Role::Button, "Remove filter Thread: Refactor usage");
    screen.get_by_label(
        "Thread filter counts retained requests of the last 90 days only: 5 retained requests older than that are left out. 12 requests from rolled-up days cannot be attributed to a thread and are left out.",
    );
}

// Given: a filter that matches nothing / When: its answer arrives
// Then: the tab says nothing matches, keeps the chips to remove it and still offers the choices
#[test]
fn a_filter_that_matches_nothing_says_so_and_can_be_cleared() {
    let mut screen = with_facets();
    pick_model(&mut screen, "anthropic / opus");
    let asked_now = asked(&mut screen);
    let get = summary_of(&asked_now[0]).clone();
    answer(&mut screen, asked_now[0].tag, summary_reply(&get, 0, 0));
    screen.get_by_label("No usage matches these filters.");
    assert!(
        screen
            .query_by_label("No usage recorded for this period.")
            .is_none()
    );
    screen.get_by_role_and_label(Role::Button, "Remove filter Model: anthropic / opus");

    button(&mut screen, "Clear all");
    let asked_now = asked(&mut screen);
    assert!(summary_of(&asked_now[0]).filter.is_empty());
}

// Given: two conditions / When: both are chosen
// Then: both are sent together, and removing one keeps the other
#[test]
fn conditions_are_sent_together_and_each_chip_removes_only_its_own() {
    let mut screen = with_facets();
    pick_model(&mut screen, "openai / gpt");
    button(&mut screen, "Add a usage filter");
    button(&mut screen, "Agent role");
    button(&mut screen, "reviewer");
    let asked_now = asked(&mut screen);
    let get = summary_of(asked_now.last().unwrap());
    assert_eq!(get.filter.model.as_deref(), Some("gpt"));
    assert_eq!(get.filter.role.as_deref(), Some("reviewer"));

    button(&mut screen, "Remove filter Agent role: reviewer");
    let asked_now = asked(&mut screen);
    let get = summary_of(asked_now.last().unwrap());
    assert_eq!(get.filter.model.as_deref(), Some("gpt"));
    assert!(get.filter.role.is_none());
}

fn live_asks(actions: &[FeatureAction]) -> Vec<(u64, GetLiveUsage)> {
    actions
        .iter()
        .filter_map(|action| match query_of(action) {
            Query::Diagnostics(DiagnosticsQuery::GetLiveUsage(get)) => {
                Some((action.tag, get.clone()))
            }
            _ => None,
        })
        .collect()
}

fn live_reply(get: &GetLiveUsage, today_requests: u64) -> FeatureReply {
    let day = UsageTotals::default();
    let live = LiveUsage {
        as_of_ms: 1_700_000_000_000,
        minutes: vec![day.clone(); workbench_protocol::namespaces::diagnostics::LIVE_USAGE_MINUTES],
        local_day: "2026-10-20".into(),
        day_start_ms: 1_699_999_000_000,
        day_end_ms: 1_700_085_400_000,
        today: UsageTotals {
            requests: today_requests,
            ..day.clone()
        },
        month: day,
        quota_windows: Vec::new(),
    };
    FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::LiveUsage(
        Box::new(ReadOutcome {
            operation: view(&get.operation_id, OperationState::Ready),
            data: Some(live),
        }),
    ))))
}

// Given: a Live read that is still open / When: a filter is chosen
// Then: the live usage is asked at once under the filter, without waiting out the gap between
//       two live reads, the answer to the old question is dropped and the account's quota
//       note says the filter does not apply to it
#[test]
fn a_filter_change_asks_the_live_usage_at_once_and_drops_the_old_answer() {
    let mut screen = with_facets();
    button(&mut screen, "Live");
    let opened = asked(&mut screen);
    let first = live_asks(&opened);
    assert_eq!(first.len(), 1, "{opened:?}");
    assert!(
        summaries(&opened)
            .iter()
            .all(|get| get.range == UsageRange::Today),
        "the Overview handed its choices over; only the footer's read of today is asked: {opened:?}"
    );
    assert!(first[0].1.filter.is_empty());

    pick_model(&mut screen, "openai / gpt");
    let changed = asked(&mut screen);
    assert!(
        summaries(&changed).is_empty(),
        "the choices are held for the period and a filter is no reason to read them: {changed:?}"
    );
    let second = live_asks(&changed);
    assert_eq!(second.len(), 1, "{changed:?}");
    let model = second[0].1.filter.model.as_deref();
    assert_eq!(model, Some("gpt"));
    assert_ne!(second[0].1.operation_id, first[0].1.operation_id);

    answer(&mut screen, first[0].0, live_reply(&first[0].1, 99));
    assert!(
        screen
            .state_mut()
            .feature
            .as_diagnostics()
            .unwrap()
            .live
            .is_none(),
        "the answer to the old filter is not shown under the new one"
    );
    answer(&mut screen, second[0].0, live_reply(&second[0].1, 7));
    assert!(
        screen
            .state_mut()
            .feature
            .as_diagnostics()
            .unwrap()
            .live
            .is_some()
    );
    screen.get_by_label(super::super::filter::ACCOUNT_WIDE_NOTE);
}

/// What a filter that keeps `percent` percent of the requests would answer for the synthetic
/// ledger of `priced_usage`: the figures cut down, one day without a request, the models
/// and the roles of the whole period as the choices.
fn filtered_priced(get: &GetUsageSummary, percent: u64) -> FeatureReply {
    let FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::Usage(mut outcome)))) =
        priced_usage(get)
    else {
        unreachable!("the fixture answers a usage summary");
    };
    let data = outcome.data.as_mut().expect("a ready summary");
    if percent < 100 {
        data.totals = share_of(&data.totals, percent);
        for day in &mut data.days {
            day.totals = share_of(&day.totals, percent);
        }
        data.models.truncate(1);
        data.models[0].totals = data.totals.clone();
    }
    data.days.retain(|day| day.day != "2026-10-16");
    for day in &mut data.days {
        if day.day == "2026-10-18" {
            day.totals.failed = day.totals.requests / 5;
        }
    }
    data.facets = UsageFacets {
        models: vec![
            UsageModelRef {
                provider: "anthropic".into(),
                model: "claude-opus".into(),
            },
            UsageModelRef {
                provider: "local".into(),
                model: "llama-3-70b".into(),
            },
            UsageModelRef {
                provider: "openai".into(),
                model: "gpt-5".into(),
            },
        ],
        roles: vec!["orchestrator".into(), "reviewer".into(), "worker".into()],
        purposes: vec!["agent".into(), "title".into()],
        projects: vec![ProjectId::new("p").unwrap()],
    };
    FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::Usage(
        outcome,
    ))))
}

/// A live read with a busy afternoon: requests every few minutes, a pause, a burst.
fn busy_live(get: &GetLiveUsage) -> FeatureReply {
    let minutes = workbench_protocol::namespaces::diagnostics::LIVE_USAGE_MINUTES;
    let spent = |requests: u64| UsageTotals {
        requests,
        failed: u64::from(requests > 4),
        input_tokens: 9_000 * requests,
        output_tokens: 700 * requests,
        cache_read_tokens: 6_000 * requests,
        recorded_cost_micro_usd: 90_000 * requests,
        ..Default::default()
    };
    let per_minute: Vec<UsageTotals> = (0..minutes)
        .map(|minute| match minute {
            0..=40 | 120..=139 => spent(0),
            150..=165 => spent(5 + (minute as u64 % 3)),
            _ => spent(minute as u64 % 3),
        })
        .collect();
    let mut today = UsageTotals::default();
    for minute in &per_minute {
        usage::add(&mut today, minute);
    }
    let day_start_ms = 1_792_454_400_000;
    let live = LiveUsage {
        as_of_ms: day_start_ms + 15 * 3_600_000,
        minutes: per_minute,
        local_day: "2026-10-20".into(),
        day_start_ms,
        day_end_ms: day_start_ms + 24 * 3_600_000,
        month: share_of(&today, 1_200),
        today,
        quota_windows: Vec::new(),
    };
    FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::LiveUsage(
        Box::new(ReadOutcome {
            operation: view(&get.operation_id, OperationState::Ready),
            data: Some(live),
        }),
    ))))
}

// Given: the synthetic ledger and a model and a role chosen in the filter menu
// When: the Overview and then Live are drawn at the two pane widths
// Then: both name the filter in chips, the cards and charts are those of the filtered answer,
//       and the frames are saved to `EVORCH_CORE_CLIENT_CAPTURE` when it is set
#[test]
fn the_filtered_overview_and_live_are_drawn_at_two_pane_widths() {
    for width in [1008.0, 720.0] {
        let mut screen = screen(Box::<DiagnosticsFeature>::default(), None);
        let first = asked(&mut screen);
        let get = summary_of(&first[1]).clone();
        screen.state_mut().in_pane = true;
        screen.set_size(egui::vec2(width, 1280.0));
        answer(&mut screen, first[1].tag, filtered_priced(&get, 100));

        pick_model(&mut screen, "anthropic / claude-opus");
        button(&mut screen, "Add a usage filter");
        button(&mut screen, "Agent role");
        button(&mut screen, "worker");
        let now = asked(&mut screen);
        let ask = now.last().expect("the question under the filter");
        let filtered = summary_of(ask).clone();
        assert_eq!(filtered.filter.model.as_deref(), Some("claude-opus"));
        assert_eq!(filtered.filter.role.as_deref(), Some("worker"));
        answer(&mut screen, ask.tag, filtered_priced(&filtered, 40));
        screen.get_by_role_and_label(Role::Button, "Remove filter Model: anthropic / claude-opus");
        screen.get_by_role_and_label(Role::Button, "Remove filter Agent role: worker");
        for title in ["Requests", "Tokens", "Latency", "Request health"] {
            screen.get_by_label(title);
        }
        capture(&mut screen, &format!("filtered-overview-{width}"));
        assert_english(&screen);

        button(&mut screen, "Live");
        let now = asked(&mut screen);
        let (tag, live) = live_asks(&now).pop().expect("Live asks under the filter");
        assert_eq!(live.filter, filtered.filter);
        answer(&mut screen, tag, busy_live(&live));
        screen.get_by_label(filter::ACCOUNT_WIDE_NOTE);
        screen.get_by_role_and_label(Role::Button, "Remove filter Model: anthropic / claude-opus");
        capture(&mut screen, &format!("filtered-live-{width}"));
        assert_english(&screen);
    }
}

fn priced_live(get: &GetLiveUsage) -> FeatureReply {
    let FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::LiveUsage(mut outcome)))) =
        live_reply(get, 0)
    else {
        unreachable!("the fixture answers a live usage");
    };
    let live = outcome.data.as_mut().expect("a ready live usage");
    let priced = |requests: u64, recorded: u64, current: u64| UsageTotals {
        requests,
        input_tokens: 1_000 * requests,
        recorded_cost_micro_usd: recorded,
        current: Some(CurrentCost {
            cost_micro_usd: current,
            priced_requests: requests,
            ..CurrentCost::default()
        }),
        ..UsageTotals::default()
    };
    let last = live.minutes.len() - 1;
    live.minutes[last] = priced(2, 2_000_000, 4_000_000);
    live.today = priced(3, 3_000_000, 5_000_000);
    live.month = priced(3, 30_000_000, 50_000_000);
    FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::LiveUsage(
        outcome,
    ))))
}

// Given: the Live view and a period / When: another period is picked
// Then: both the live usage and the summary of its choices are asked for that period at once,
//       and the period is shown beside the view as it is beside the Overview
#[test]
fn the_live_view_follows_the_period_of_the_tab() {
    let mut screen = with_facets();
    button(&mut screen, "Live");
    let opened = asked(&mut screen);
    let (tag, live) = live_asks(&opened).pop().expect("Live asks");
    assert_eq!(live.range, UsageRange::Last7Days);
    answer(&mut screen, tag, live_reply(&live, 3));
    assert_eq!(combo_values(&screen)[0], "Last 7 days");

    pick(&mut screen, 0, "Last 30 days");
    let now = asked(&mut screen);
    let lives = live_asks(&now);
    assert_eq!(lives.len(), 1, "{now:?}");
    assert_eq!(lives[0].1.range, UsageRange::Last30Days);
    let summary = now
        .iter()
        .find_map(|action| match query_of(action) {
            Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(get)) => Some(get.clone()),
            _ => None,
        })
        .expect("the choices of the period are asked too");
    assert_eq!(summary.range, UsageRange::Last30Days);
    assert!(
        screen
            .state_mut()
            .feature
            .as_diagnostics()
            .unwrap()
            .live
            .is_none(),
        "what was counted for the old period is not shown for the new one"
    );
}

// Given: the Live view with costs recorded and at current prices
// When: the cost basis is switched
// Then: the tiles show the other cost at once, nothing is asked again, and the minutes,
//       today and the month are read at the same basis
#[test]
fn the_live_view_reads_its_costs_at_the_chosen_cost_basis() {
    let mut screen = with_facets();
    button(&mut screen, "Live");
    let opened = asked(&mut screen);
    let (tag, live) = live_asks(&opened).pop().expect("Live asks");
    answer(&mut screen, tag, priced_live(&live));
    screen.get_by_label("$3.00");
    screen.get_by_label("$30.00");
    assert!(screen.query_by_label("$5.00").is_none());

    button(&mut screen, "Current price");
    screen.get_by_label("$5.00");
    screen.get_by_label("$50.00");
    screen.get_by_label("$4.00");
    assert!(screen.query_by_label("$30.00").is_none());
    assert!(
        live_asks(&asked(&mut screen)).is_empty(),
        "a switch is not a question"
    );

    button(&mut screen, "Recorded");
    screen.get_by_label("$3.00");
    assert_english(&screen);
}

// Given: the Live view whose connection was lost and made again (the tab forgets what it
//        read) / When: the core answers the summary the view asks for itself
// Then: the choices of the filter are back and one of them can be picked in the Live view
#[test]
fn a_reconnect_in_the_live_view_brings_the_filter_choices_back() {
    let mut screen = with_facets();
    button(&mut screen, "Live");
    let opened = asked(&mut screen);
    let (tag, live) = live_asks(&opened).pop().expect("Live asks");
    answer(&mut screen, tag, live_reply(&live, 3));

    screen.state_mut().feature.reset();
    steps(&mut screen);
    let after = asked(&mut screen);
    let summary = after
        .iter()
        .find(|action| {
            matches!(
                query_of(action),
                Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(get))
                    if get.range == UsageRange::Last7Days
            )
        })
        .expect("the Live view asks for its choices, with no other view drawn");
    let get = summary_of(summary).clone();
    answer(&mut screen, summary.tag, summary_reply(&get, 4, 0));

    pick_model(&mut screen, "anthropic / opus");
    let chosen = asked(&mut screen);
    let lives = live_asks(&chosen);
    assert_eq!(
        lives
            .last()
            .expect("Live asks again")
            .1
            .filter
            .model
            .as_deref(),
        Some("opus")
    );
    screen.get_by_role_and_label(Role::Button, "Remove filter Model: anthropic / opus");
}

/// The summaries asked in `actions` for the tab (not the footer's read of today).
fn summaries(actions: &[FeatureAction]) -> Vec<GetUsageSummary> {
    actions
        .iter()
        .filter_map(|action| match query_of(action) {
            Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(get))
                if get.range != UsageRange::Today =>
            {
                Some(get.clone())
            }
            _ => None,
        })
        .collect()
}

fn choices_roles(screen: &mut Harness<'_, Screen>) -> Vec<String> {
    screen
        .state_mut()
        .feature
        .as_diagnostics()
        .unwrap()
        .choices
        .facets()
        .roles
        .clone()
}

// Given: the choices of a period handed over by the Overview
// When: the Live view is opened, redrawn, filtered, switched to the other cost basis and
//       told that usage changed
// Then: no summary is read for them, whatever the reason; only the Live usage is asked
#[test]
fn the_live_view_reads_no_summary_while_the_choices_of_the_period_are_held() {
    let mut screen = with_facets();
    button(&mut screen, "Live");
    let opened = asked(&mut screen);
    assert!(summaries(&opened).is_empty(), "{opened:?}");
    let (tag, live) = live_asks(&opened).pop().expect("Live asks");
    answer(&mut screen, tag, live_reply(&live, 3));
    steps(&mut screen);

    pick_model(&mut screen, "anthropic / opus");
    button(&mut screen, "Current price");
    screen
        .state_mut()
        .feature
        .event(&UiEvent::Diagnostics(DiagnosticsEvent::UsageChanged {
            change: UsageChange {
                all_runs: true,
                runs: Vec::new(),
            },
        }));
    steps(&mut screen);
    let now = asked(&mut screen);
    assert!(summaries(&now).is_empty(), "{now:?}");
    assert!(!live_asks(&now).is_empty(), "the Live usage is asked again");
    assert_eq!(choices_roles(&mut screen), ["reviewer", "worker"]);
}

// Given: the choices of the last 7 days / When: the period is changed in the Live view
// Then: the choices of another period are not offered; they are asked once, without any
//       filter, while the Live usage shows at once; they are held after the answer, and the
//       way back to the first period asks them once more
#[test]
fn the_choices_follow_the_period_and_are_asked_once_for_each() {
    let mut screen = with_facets();
    button(&mut screen, "Live");
    asked(&mut screen);

    pick(&mut screen, 0, "Last 30 days");
    let now = asked(&mut screen);
    let ours = summaries(&now);
    assert_eq!(ours.len(), 1, "{now:?}");
    assert_eq!(ours[0].range, UsageRange::Last30Days);
    assert!(
        ours[0].filter.is_empty(),
        "the choices do not depend on a filter"
    );
    assert!(
        choices_roles(&mut screen).is_empty(),
        "no other period\'s choices"
    );
    let (live_tag, live) = live_asks(&now).pop().expect("Live asks at once");
    answer(&mut screen, live_tag, live_reply(&live, 5));
    screen.get_by_label("Burn rate");
    assert!(
        !choices_roles(&mut screen).is_empty() || summaries(&asked(&mut screen)).is_empty(),
        "the Live usage did not wait for the choices"
    );

    let tag = now
        .iter()
        .find(|action| {
            matches!(
                query_of(action),
                Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(_))
            )
        })
        .expect("the choices are asked")
        .tag;
    answer(&mut screen, tag, summary_reply(&ours[0], 4, 0));
    steps(&mut screen);
    assert_eq!(choices_roles(&mut screen), ["reviewer", "worker"]);
    assert!(
        summaries(&asked(&mut screen)).is_empty(),
        "held: not asked again"
    );

    pick(&mut screen, 0, "Last 7 days");
    let back = summaries(&asked(&mut screen));
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].range, UsageRange::Last7Days);
}

// Given: the Live view opened before any summary was answered, and an answer for the
//        choices that arrives after the Overview's summary did
// Then: the choices of the Overview are the ones held and the late answer replaces nothing
#[test]
fn a_late_answer_for_the_choices_never_replaces_the_choices_held() {
    let mut screen = screen(Box::<DiagnosticsFeature>::default(), Some("t1"));
    let first = asked(&mut screen);
    let overview = summary_of(&first[1]).clone();
    let overview_tag = first[1].tag;
    button(&mut screen, "Live");
    let now = asked(&mut screen);
    let ours = summaries(&now);
    assert_eq!(ours.len(), 1, "the choices are asked once: {now:?}");
    let choices_tag = now
        .iter()
        .find(|action| {
            matches!(
                query_of(action),
                Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(_))
            )
        })
        .unwrap()
        .tag;
    steps(&mut screen);
    assert!(
        summaries(&asked(&mut screen)).is_empty(),
        "not once per frame"
    );

    answer(&mut screen, overview_tag, summary_reply(&overview, 4, 0));
    let mut late = summary_reply(&ours[0], 99, 0);
    if let FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::Usage(outcome)))) =
        &mut late
    {
        outcome.data.as_mut().unwrap().facets.roles = vec!["late-role".into()];
    }
    answer(&mut screen, choices_tag, late);
    assert_eq!(choices_roles(&mut screen), ["reviewer", "worker"]);
}

// Given: a summary of the Overview still on its way / When: the filter changes in the Live view
//        and the old answer arrives
// Then: neither its figures nor its choices are adopted
#[test]
fn a_late_summary_of_an_earlier_filter_is_not_adopted() {
    let mut screen = with_facets();
    pick_model(&mut screen, "anthropic / opus");
    let first = asked(&mut screen);
    let opus = summaries(&first)
        .pop()
        .expect("the summary under the first filter");
    let tag = first.last().unwrap().tag;
    button(&mut screen, "Live");
    asked(&mut screen);
    button(&mut screen, "Remove filter Model: anthropic / opus");
    asked(&mut screen);

    let mut late = summary_reply(&opus, 99, 0);
    if let FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::Usage(outcome)))) =
        &mut late
    {
        outcome.data.as_mut().unwrap().facets.roles = vec!["late-role".into()];
    }
    answer(&mut screen, tag, late);
    assert!(
        screen
            .state_mut()
            .feature
            .as_diagnostics()
            .unwrap()
            .usage
            .is_none()
    );
    assert_eq!(choices_roles(&mut screen), ["reviewer", "worker"]);
}

// Given: the Live view whose choices are held for one local day / When: a Live answer names
//        the next day
// Then: the choices are asked once more, for the period of the new day
#[test]
fn the_choices_are_asked_again_when_the_ledgers_day_changes() {
    let mut screen = with_facets();
    button(&mut screen, "Live");
    let opened = asked(&mut screen);
    let (tag, live) = live_asks(&opened).pop().expect("Live asks");
    let mut next_day = live_reply(&live, 1);
    if let FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::LiveUsage(outcome)))) =
        &mut next_day
    {
        outcome.data.as_mut().unwrap().local_day = "2026-10-21".into();
    }
    answer(&mut screen, tag, next_day);
    steps(&mut screen);
    let now = asked(&mut screen);
    assert_eq!(summaries(&now).len(), 1, "{now:?}");
    steps(&mut screen);
    assert!(summaries(&asked(&mut screen)).is_empty());
}

// Given: the choices could not be read / When: the failure is shown and Retry is pressed
// Then: they are asked again once, not on every frame before
#[test]
fn a_failed_read_of_the_choices_is_shown_and_asked_again_only_on_retry() {
    let mut screen = screen(Box::<DiagnosticsFeature>::default(), Some("t1"));
    asked(&mut screen);
    button(&mut screen, "Live");
    let now = asked(&mut screen);
    let tag = now
        .iter()
        .find(|action| {
            matches!(
                query_of(action),
                Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(get)) if get.range != UsageRange::Today
            )
        })
        .expect("the choices are asked")
        .tag;
    screen.state_mut().feature.reply(
        tag,
        FeatureReply::Query(Err(FeatureError::new("no storage"))),
    );
    steps(&mut screen);
    screen.get_by_label_contains("Filter choices could not be read");
    steps(&mut screen);
    assert!(
        summaries(&asked(&mut screen)).is_empty(),
        "not on every frame"
    );
    button(&mut screen, "Retry");
    assert_eq!(summaries(&asked(&mut screen)).len(), 1);
}

fn request_row(
    id: &str,
    context: Option<u64>,
) -> workbench_protocol::namespaces::diagnostics::UsageRequestEvent {
    let mut value = serde_json::json!({
        "request_id": id, "at_ms": 1_700_000_000_000u64,
        "local_time": format!("2026-01-07 12:00:{}", &id[id.len() - 2..]),
        "run": "run-1", "provider": "openai", "model": "gpt", "failed": false,
        "finish_reason": "stop", "usage_reported": true, "duration_ms": 4_000,
        "usage": {"requests": 1, "failed": 0, "input_tokens": 1_000, "output_tokens": 200,
            "cache_read_tokens": 0, "cache_write_tokens": 0, "reasoning_tokens": 0,
            "recorded_cost_micro_usd": 1_000, "unpriced_tokens": 0, "unreported_requests": 0}});
    if let Some(tokens) = context {
        value["context"] = serde_json::json!({"tokens": tokens, "source": "provider_context"});
    }
    serde_json::from_value(value).unwrap()
}

/// What the Context view asked of the run's requests (a read that names a run).
fn run_requests(
    actions: &[FeatureAction],
) -> Vec<(
    u64,
    workbench_protocol::namespaces::diagnostics::GetUsageRequests,
)> {
    actions
        .iter()
        .filter_map(|action| match query_of(action) {
            Query::Diagnostics(DiagnosticsQuery::ListUsageRequests(get)) if get.run.is_some() => {
                Some((action.tag, get.clone()))
            }
            _ => None,
        })
        .collect()
}

fn requests_reply(
    get: &workbench_protocol::namespaces::diagnostics::GetUsageRequests,
    rows: Vec<workbench_protocol::namespaces::diagnostics::UsageRequestEvent>,
) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Diagnostics(
        DiagnosticsReply::UsageRequests(Box::new(ReadOutcome {
            operation: view(&get.operation_id, OperationState::Ready),
            data: Some(
                workbench_protocol::namespaces::diagnostics::UsageRequestPage {
                    items: rows,
                    next_cursor: None,
                },
            ),
        })),
    )))
}

/// What the Context view asked of the size the provider measured of a run.
fn measure_reads(
    actions: &[FeatureAction],
) -> Vec<(
    u64,
    workbench_protocol::namespaces::diagnostics::GetRunUsage,
)> {
    actions
        .iter()
        .filter_map(|action| match query_of(action) {
            Query::Diagnostics(DiagnosticsQuery::GetRunUsage(get)) => {
                Some((action.tag, get.clone()))
            }
            _ => None,
        })
        .collect()
}

/// The core's answer to the read of a run's measured size: `measured` tokens as the provider's
/// context of the request that ended at `time`, or no observation.
fn measure_reply(
    get: &workbench_protocol::namespaces::diagnostics::GetRunUsage,
    measured: Option<(u64, &str)>,
) -> FeatureReply {
    use workbench_protocol::namespaces::diagnostics::{
        RunContextObservation, RunUsage, UsageContextSource, UsageValue,
    };
    FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::RunUsage(
        Box::new(ReadOutcome {
            operation: view(&get.operation_id, OperationState::Ready),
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
        }),
    ))))
}

// Given: a model filter on the Usage tab, whose period is the last 7 days
// When: its Context view opens on a run
// Then: the chart reads the run's requests under the tab's period and filter and says so, the
//       size the card says is read apart (one read of the run, under no period or filter) and is
//       not narrowed. Leaving for the Overview, dropping the filter and coming back reads the
//       chart again under the new conditions, and the size not at all
#[test]
fn the_usage_tabs_context_chart_follows_its_period_and_filter_and_the_size_does_not() {
    let mut screen = with_facets();
    pick_model(&mut screen, "openai / gpt");
    let now = asked(&mut screen);
    let get = summary_of(&now[0]).clone();
    answer(&mut screen, now[0].tag, summary_reply(&get, 3, 0));
    add_run(&mut screen, "run-1", None, "orchestrator");

    button(&mut screen, "Context");
    let now = asked(&mut screen);
    let reads = run_requests(&now);
    assert_eq!(reads.len(), 1, "{now:?}");
    let (scoped_tag, scoped) = &reads[0];
    assert_eq!(scoped.range, UsageRange::Last7Days);
    assert_eq!(scoped.filter.model.as_deref(), Some("gpt"));
    assert_eq!(scoped.page.limit, 200);
    let measures = measure_reads(&now);
    assert_eq!(measures.len(), 1, "{now:?}");
    assert_eq!(measures[0].1.run, scoped.run.clone().unwrap());

    answer(
        &mut screen,
        *scoped_tag,
        requests_reply(scoped, vec![request_row("01", Some(40_000))]),
    );
    answer(
        &mut screen,
        measures[0].0,
        measure_reply(&measures[0].1, Some((150_000, "2026-01-02 10:00:00"))),
    );
    screen.get_by_label("150.0K tokens");
    screen.get_by_label_contains(
        "Under the Usage period and filters: Last 7 days · Model: openai / gpt.",
    );
    screen.get_by_label_contains("All 1 retained matching requests of this run");
    screen.get_by_label(filter::CONTEXT_NOTE);

    button(&mut screen, "Overview");
    asked(&mut screen);
    button(&mut screen, "Remove filter Model: openai / gpt");
    asked(&mut screen);
    button(&mut screen, "Context");
    let now = asked(&mut screen);
    assert!(
        context_reads(&now).is_empty() && measure_reads(&now).is_empty(),
        "the saved context and the size are not read again: {now:?}"
    );
    let again = run_requests(&now);
    assert_eq!(again.len(), 1, "{now:?}");
    assert_eq!(again[0].1.range, UsageRange::Last7Days);
    assert!(again[0].1.filter.is_empty());
    screen.get_by_label("150.0K tokens");
}

fn context_reads(actions: &[FeatureAction]) -> Vec<&FeatureAction> {
    actions
        .iter()
        .filter(|action| {
            matches!(
                query_of(action),
                Query::Diagnostics(DiagnosticsQuery::GetRunContext(_))
            )
        })
        .collect()
}

// Given: the Usage tab on All time with no filter
// When: its Context view opens on a run
// Then: nothing narrows the chart, so the run's own read of its newest requests serves it, with
//       no note of narrowing, next to the one read of the measured size
#[test]
fn without_a_period_or_filter_the_run_is_read_once_for_the_chart() {
    let mut screen = with_facets();
    pick(&mut screen, 0, "All time");
    asked(&mut screen);
    add_run(&mut screen, "run-1", None, "orchestrator");
    button(&mut screen, "Context");
    let now = asked(&mut screen);
    let reads = run_requests(&now);
    assert_eq!(reads.len(), 1, "{now:?}");
    assert_eq!(reads[0].1.range, UsageRange::AllTime);
    assert!(reads[0].1.filter.is_empty());
    assert_eq!(measure_reads(&now).len(), 1, "{now:?}");
    answer(
        &mut screen,
        reads[0].0,
        requests_reply(&reads[0].1, vec![request_row("01", Some(40_000))]),
    );
    screen.get_by_label_contains("All 1 retained requests of this run");
    assert!(
        screen
            .query_by_label_contains("Under the Usage period and filters")
            .is_none()
    );
    assert!(asked(&mut screen).is_empty());
}
