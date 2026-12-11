//! The Analysis view of the Usage tab drawn headless: it reads one analysis while it is
//! drawn, shows the distribution, the trend and the Project x Model cells of that one answer,
//! and keeps the old Breakdown as its Table with the dimensions the summary does not carry.
use super::*;
use crate::model::local_day::LocalDay;
use workbench_protocol::namespaces::diagnostics::{
    LatencyPoint, TtftQuantiles, UsageAnalysis, UsageDayLatency, UsageGroup, UsageGroupKey,
    UsageGroups, UsageLatency, UsageMatrix, UsageModelDays, UsageModelGroups, UsageModelRef,
    span_starts,
};

/// A label that the ranking, the chart legends and the matrix may each draw.
fn shown(screen: &Harness<'_, Screen>, label: &str) {
    assert!(
        screen.query_all_by_label(label).next().is_some(),
        "{label} is drawn"
    );
}

/// The highest of the places a label is drawn at.
fn lowest(screen: &Harness<'_, Screen>, label: &str) -> f32 {
    screen
        .query_all_by_label(label)
        .map(|node| node.rect().top())
        .fold(f32::MAX, f32::min)
}

fn analysis_of(action: &FeatureAction) -> &GetUsageAnalysis {
    let Query::Diagnostics(DiagnosticsQuery::GetUsageAnalysis(get)) = query_of(action) else {
        panic!("a usage analysis was expected");
    };
    get
}

fn group(key: UsageGroupKey, totals: UsageTotals) -> UsageGroup {
    UsageGroup { key, totals }
}

fn sum(parts: &[&UsageTotals]) -> UsageTotals {
    let mut whole = UsageTotals::default();
    for part in parts {
        usage::add(&mut whole, part);
    }
    whole
}

fn quantiles(samples: u32, p50_ms: u32, p95_ms: u32) -> TtftQuantiles {
    TtftQuantiles {
        samples,
        p50_ms,
        p95_ms,
    }
}

/// The latency of the answer: the first two days are ranked, the others observed nothing.
fn latency_of(summary: &UsageSummary) -> UsageLatency {
    let (weeks, months) = span_starts(summary.days.iter().map(|day| day.day.as_str())).unwrap();
    UsageLatency {
        period: Some(quantiles(6, 400, 2_300)),
        days: summary
            .days
            .iter()
            .take(2)
            .map(|day| UsageDayLatency {
                day: day.day.clone(),
                ttft: quantiles(3, 300, 900),
            })
            .collect(),
        scatter_population: 3,
        scatter: vec![
            LatencyPoint(100, 900),
            LatencyPoint(500, 4_000),
            LatencyPoint(2_300, 9_000),
        ],
        weeks: vec![Some(900); weeks.len()],
        months: vec![Some(900); months.len()],
    }
}

/// The analysis of the same ledger a summary describes: the first model belongs to one project
/// and thread, the second to a thread nobody owns, the others to rolled-up days.
fn analysis_from(summary: UsageSummary) -> UsageAnalysis {
    let models = &summary.models;
    let totals_of = |range: std::ops::Range<usize>| {
        sum(&models[range].iter().map(|m| &m.totals).collect::<Vec<_>>())
    };
    let by_provider = {
        let mut providers: BTreeMap<&str, UsageTotals> = BTreeMap::new();
        for model in models {
            usage::add(providers.entry(&model.provider).or_default(), &model.totals);
        }
        providers
            .into_iter()
            .map(|(name, totals)| group(UsageGroupKey::Value(name.into()), totals))
            .collect()
    };
    let width = models.len() + 1;
    let mut cells = vec![UsageTotals::default(); 2 * width];
    for (column, model) in models.iter().enumerate() {
        cells[if column == 0 { 0 } else { width + column }] = model.totals.clone();
    }
    UsageAnalysis {
        range: summary.range,
        from_day: summary.from_day.clone(),
        to_day: summary.to_day.clone(),
        totals: summary.totals.clone(),
        days: summary.days.clone(),
        days_omitted: 0,
        providers: UsageGroups {
            groups: by_provider,
            ..Default::default()
        },
        models: UsageModelGroups {
            models: summary.models.clone(),
            ttft: Vec::new(),
            omitted: 0,
            omitted_totals: UsageTotals::default(),
        },
        projects: UsageGroups {
            groups: vec![
                group(UsageGroupKey::Value("alpha".into()), totals_of(0..1)),
                group(UsageGroupKey::Unknown, totals_of(1..models.len())),
            ],
            ..Default::default()
        },
        threads: UsageGroups {
            groups: vec![
                group(UsageGroupKey::Value("thread-1".into()), totals_of(0..1)),
                group(UsageGroupKey::Unknown, totals_of(1..2)),
                group(UsageGroupKey::RolledUp, totals_of(2..models.len())),
            ],
            ..Default::default()
        },
        roles: UsageGroups::default(),
        purposes: UsageGroups::default(),
        model_days: models
            .iter()
            .map(|model| {
                let percent = model.totals.requests * 100 / summary.totals.requests.max(1);
                UsageModelDays {
                    model: UsageModelRef {
                        provider: model.provider.clone(),
                        model: model.model.clone(),
                    },
                    days: summary
                        .days
                        .iter()
                        .map(|day| UsageDay {
                            day: day.day.clone(),
                            totals: share_of(&day.totals, percent),
                        })
                        .collect(),
                }
            })
            .collect(),
        model_days_from: summary.from_day.clone(),
        matrix: UsageMatrix {
            projects: vec![UsageGroupKey::Value("alpha".into()), UsageGroupKey::Unknown],
            models: models
                .iter()
                .map(|model| UsageModelRef {
                    provider: model.provider.clone(),
                    model: model.model.clone(),
                })
                .collect(),
            cells,
            other_projects: Vec::new(),
            projects_omitted: 0,
            models_omitted: 0,
        },
        latency: latency_of(&summary),
        rolled_up_requests_excluded: 0,
        older_requests_excluded: 0,
    }
}

fn analysis_reply(get: &GetUsageAnalysis, summary: UsageSummary) -> FeatureReply {
    reply_with(get, analysis_from(summary))
}

fn reply_with(get: &GetUsageAnalysis, analysis: UsageAnalysis) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Diagnostics(
        DiagnosticsReply::UsageAnalysis(Box::new(ReadOutcome {
            operation: view(&get.operation_id, OperationState::Ready),
            data: Some(analysis),
        })),
    )))
}

fn open_analysis(
    mut screen: Harness<'static, Screen>,
) -> (Harness<'static, Screen>, Vec<FeatureAction>) {
    screen
        .get_by_role_and_label(Role::Button, "Analysis")
        .click();
    steps(&mut screen);
    let asks = asked(&mut screen);
    (screen, asks)
}

fn analysed(
    summary: fn(UsageRange) -> UsageSummary,
    mut screen: Harness<'static, Screen>,
) -> Harness<'static, Screen> {
    let first = asked(&mut screen);
    let get = summary_of(&first[1]).clone();
    let overview = FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::Usage(
        Box::new(ReadOutcome {
            operation: view(&get.operation_id, OperationState::Ready),
            data: Some(summary(get.range)),
        }),
    ))));
    answer(&mut screen, first[1].tag, overview);
    let (mut screen, asks) = open_analysis(screen);
    let get = analysis_of(&asks[0]).clone();
    answer(
        &mut screen,
        asks[0].tag,
        analysis_reply(&get, summary(get.range)),
    );
    screen
}

fn plain() -> Harness<'static, Screen> {
    screen(Box::<DiagnosticsFeature>::default(), None)
}

fn small_summary(range: UsageRange) -> UsageSummary {
    usage_summary(range, 110)
}

// Given: the Overview is answered / When: the Analysis is opened
// Then: only the analysis is asked, once, under the same period and filter; the Overview is
//       not read again, and going back and forth asks nothing more
#[test]
fn the_analysis_is_asked_when_it_is_drawn_and_not_again_while_it_is_fresh() {
    let mut screen = plain();
    let first = asked(&mut screen);
    let get = summary_of(&first[1]).clone();
    answer(
        &mut screen,
        first[1].tag,
        usage(&get, OperationState::Ready, 110),
    );

    let (mut screen, asks) = open_analysis(screen);
    assert_eq!(asks.len(), 1, "one read for the whole view");
    let get = analysis_of(&asks[0]).clone();
    assert_eq!(get.range, UsageRange::Last7Days);
    assert!(get.filter.is_empty());
    screen.get_by_label("Loading usage…");

    answer(
        &mut screen,
        asks[0].tag,
        analysis_reply(&get, small_summary(get.range)),
    );
    screen.get_by_label("2026-10-14 to 2026-10-20");
    for title in [
        "Distribution",
        "Top models by day",
        "Cache hit rate",
        "Project × Model",
    ] {
        screen.get_by_label(title);
    }
    for share in ["66.7%", "20.0%", "13.3%"] {
        screen.get_by_label(share);
    }
    assert!(lowest(&screen, "opus") < lowest(&screen, "gpt"));
    assert!(lowest(&screen, "gpt") < lowest(&screen, "haiku"));
    assert_english(&screen);

    screen
        .get_by_role_and_label(Role::Button, "Overview")
        .click();
    steps(&mut screen);
    screen
        .get_by_role_and_label(Role::Button, "Analysis")
        .click();
    steps(&mut screen);
    assert!(
        asked(&mut screen).is_empty(),
        "a fresh analysis is not asked again"
    );
}

// Given: the Analysis / When: the distribution is switched to a provider, a project and a thread
// Then: a provider sums its models; what no project or thread owns is Unknown, what the roll-up
//       folded is Rolled up, and each says what it is
#[test]
fn the_distribution_splits_by_each_dimension_and_names_unknown_and_rolled_up() {
    let mut screen = analysed(small_summary, plain());
    pick(&mut screen, 1, "Provider");
    shown(&screen, "anthropic");
    screen.get_by_label("80.0%");
    shown(&screen, "openai");

    pick(&mut screen, 1, "Thread");
    shown(&screen, "thread-1");
    shown(&screen, "Unknown");
    shown(&screen, "Rolled up");
    screen
        .get_by_label_contains("requests whose run no thread owns")
        .hover();
    pick(&mut screen, 1, "Project");
    shown(&screen, "alpha");
    shown(&screen, "Unknown");
    assert!(screen.query_by_label("Rolled up").is_none());
    assert!(asked(&mut screen).is_empty());
}

// Given: the Analysis / When: the Table is opened and regrouped
// Then: days come newest first with a Total, weeks, providers, projects and threads group, and
//       Cost sorts in turn
#[test]
fn the_table_groups_by_day_week_provider_project_and_thread_and_sorts_by_a_column() {
    let mut screen = analysed(small_summary, plain());
    screen.get_by_role_and_label(Role::Button, "Table").click();
    steps(&mut screen);
    assert!(top(&screen, "2026-10-19") < top(&screen, "2026-10-15"));
    screen.get_by_role_and_label(Role::Label, "Total");
    assert_eq!(screen.query_all_by_label("$1.00").count(), 1);
    assert_eq!(screen.query_all_by_label("$1.50*").count(), 1);
    screen.get_by_label("$1.50*").hover();
    screen.run_steps(4);
    screen.get_by_label(crate::panes::usage_widgets::LOWER_BOUND_HINT);

    pick(&mut screen, 1, "Week");
    screen.get_by_label("Week of 2026-10-12");
    screen.get_by_label("Week of 2026-10-19");

    pick(&mut screen, 1, "Provider");
    assert!(screen.query_by_label("    └ opus").is_none());
    screen.get_by_label("Model breakdown").click();
    steps(&mut screen);
    screen.get_by_label("    └ opus");
    screen.get_by_label("    └ haiku");

    pick(&mut screen, 1, "Thread");
    for label in ["thread-1", "Unknown", "Rolled up"] {
        shown(&screen, label);
    }
    assert!(screen.query_by_label("Model breakdown").is_none());
    pick(&mut screen, 1, "Project");
    shown(&screen, "alpha");

    for marker in ["Cost ▼", "Cost ▲", "Cost"] {
        let header = screen
            .get_all_by_role(Role::Button)
            .find(|node| {
                node.accesskit_node()
                    .label()
                    .is_some_and(|label| label.starts_with("Cost"))
            })
            .expect("the Cost header");
        header.click();
        steps(&mut screen);
        screen.get_by_role_and_label(Role::Button, marker);
    }
    assert!(asked(&mut screen).is_empty());
    assert_english(&screen);
}

// Given: models that rank differently by recorded and by current cost
// When: the Table is regrouped by model under each basis
// Then: the table lists them by the cost of the chosen basis, with the approximation marked, and
//       nothing is asked for the switch
#[test]
fn the_table_and_the_distribution_follow_the_cost_basis() {
    let screen = priced_screen(1008.0);
    let mut screen = analysed_from_priced(screen);
    shown(&screen, "claude-opus");
    screen
        .get_by_role_and_label(Role::Button, "Current price")
        .click();
    steps(&mut screen);
    screen.get_by_label_contains("300 requests from rolled-up days are approximate");
    capture(&mut screen, "analysis-charts-current");

    screen.get_by_role_and_label(Role::Button, "Table").click();
    steps(&mut screen);
    pick(&mut screen, 1, "Model");
    screen.get_by_label("~$34.14");
    screen.get_by_label("~$17.07");
    screen.get_by_label("~$5.69*");
    assert!(lowest(&screen, "claude-opus") < lowest(&screen, "gpt-5"));
    capture(&mut screen, "analysis-table-current");
    assert!(asked(&mut screen).is_empty(), "a switch is not a question");
}

fn analysed_from_priced(mut screen: Harness<'static, Screen>) -> Harness<'static, Screen> {
    screen
        .get_by_role_and_label(Role::Button, "Analysis")
        .click();
    steps(&mut screen);
    let asks = asked(&mut screen);
    let get = analysis_of(&asks[0]).clone();
    answer(
        &mut screen,
        asks[0].tag,
        analysis_reply(&get, priced_summary(get.range)),
    );
    screen
}

// Given: an answered Analysis / When: another period is picked
// Then: the analysis of the last period is not drawn under the new one, and the new period is asked
#[test]
fn picking_another_period_drops_the_analysis_and_asks_for_the_new_one() {
    let mut screen = analysed(small_summary, plain());
    pick(&mut screen, 0, "Last 30 days");
    screen.get_by_label("Loading usage…");
    assert!(screen.query_by_label("Distribution").is_none());
    let asks = asked(&mut screen);
    let ranges: Vec<_> = asks
        .iter()
        .filter_map(|action| match query_of(action) {
            Query::Diagnostics(DiagnosticsQuery::GetUsageAnalysis(get)) => Some(get.range),
            _ => None,
        })
        .collect();
    assert_eq!(ranges, [UsageRange::Last30Days]);
}

// Given: the Analysis is asked / When: the core refuses
// Then: the refusal is shown and nothing is asked in a loop
#[test]
fn a_refused_analysis_is_shown_and_not_asked_in_a_loop() {
    let mut screen = plain();
    let first = asked(&mut screen);
    let get = summary_of(&first[1]).clone();
    answer(
        &mut screen,
        first[1].tag,
        usage(&get, OperationState::Ready, 0),
    );
    let (mut screen, asks) = open_analysis(screen);
    let refusal = FeatureReply::Query(Err(FeatureError::new("analysis unavailable")));
    answer(&mut screen, asks[0].tag, refusal);
    screen.get_by_label_contains("analysis unavailable");
    steps(&mut screen);
    assert!(asked(&mut screen).is_empty());
}

/// The priced ledger as an analysis whose cache hit rate moves from day to day, so that the
/// trend charts have something to show.
fn showcase(get: &GetUsageAnalysis) -> FeatureReply {
    let mut analysis = analysis_from(priced_summary(get.range));
    for (index, day) in analysis.days.iter_mut().enumerate() {
        let rate = [35, 52, 61, 48, 70, 82, 77][index % 7];
        day.totals.cache_read_tokens = day.totals.input_tokens * rate / 100;
    }
    ranked_latency(&mut analysis);
    reply_with(get, analysis)
}

fn showcase_screen(width: f32) -> Harness<'static, Screen> {
    let mut screen = priced_screen(width);
    screen
        .get_by_role_and_label(Role::Button, "Analysis")
        .click();
    steps(&mut screen);
    let asks = asked(&mut screen);
    let get = analysis_of(&asks[0]).clone();
    answer(&mut screen, asks[0].tag, showcase(&get));
    screen
}

// Given: the priced ledger / When: the Analysis is drawn in a wide pane and the Table in a
//        narrow one / Then: the charts and the table are laid out for the width, and the screens
//        can be captured (`EVORCH_CORE_CLIENT_CAPTURE`)
#[test]
fn the_analysis_charts_and_the_table_fit_a_wide_and_a_narrow_pane() {
    let mut wide = showcase_screen(1008.0);
    shown(&wide, "Top models by day");
    shown(&wide, "Project × Model");
    capture(&mut wide, "analysis-wide");

    let mut narrow = showcase_screen(720.0);
    narrow.get_by_role_and_label(Role::Button, "Table").click();
    steps(&mut narrow);
    pick(&mut narrow, 1, "Thread");
    shown(&narrow, "Rolled up");
    capture(&mut narrow, "table-narrow");
    assert_english(&narrow);
}

// Given: the stacked cost per model / When: the pointer rests on the newest day, at the right edge
// Then: the label of that day and model is drawn complete, inside the pane
#[test]
fn the_hover_of_the_newest_day_fits_at_the_right_edge() {
    let mut screen = showcase_screen(720.0);
    let series = crate::panes::usage_widgets::SERIES[0];
    let newest = painted_rects(&screen)
        .into_iter()
        .filter(|rect| rect.stroke.color == series)
        .max_by(|a, b| a.rect.center().x.total_cmp(&b.rect.center().x))
        .expect("a bar of the cost chart")
        .rect;
    screen.hover_at(egui::pos2(newest.center().x, newest.center().y));
    steps(&mut screen);
    let expected = painted_texts(&screen)
        .into_iter()
        .find(|text| text.starts_with("2026-10-20 · "))
        .expect("the hover label of the newest day");
    let shape = screen
        .output()
        .shapes
        .iter()
        .find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == expected => {
                Some((text.visual_bounding_rect(), shape.clip_rect))
            }
            _ => None,
        })
        .unwrap();
    assert!(
        shape.1.contains_rect(shape.0),
        "{expected:?} fits {:?}",
        shape.1
    );
    capture(&mut screen, "hover-edge");
}

fn keep_analysis_at(feature: &mut DiagnosticsFeature, now: Instant) -> Vec<FeatureAction> {
    drive(feature, |feature, ctx| feature.keep_analysis(ctx, now))
}

// Given: an answered analysis / When: passes run before, at and after the refresh time
// Then: it is read anew at it, and neither asked again nor woken for while that read waits
#[test]
fn the_open_analysis_reads_its_period_again_every_thirty_seconds() {
    let mut feature = DiagnosticsFeature::default();
    let t0 = Instant::now();
    let first = keep_analysis_at(&mut feature, t0);
    assert_eq!(first.len(), 1);
    assert_eq!(feature.analysis_refresh_in(t0), None);
    let get = analysis_of(&first[0]).clone();
    feature.reply(first[0].tag, analysis_reply(&get, small_summary(get.range)));
    assert_eq!(feature.analysis_refresh_in(t0), Some(USAGE_REFRESH));

    let before = t0 + USAGE_REFRESH - Duration::from_millis(1);
    assert!(keep_analysis_at(&mut feature, before).is_empty());
    let refreshed = keep_analysis_at(&mut feature, t0 + USAGE_REFRESH);
    assert_eq!(refreshed.len(), 1);
    assert_ne!(analysis_of(&refreshed[0]).operation_id, get.operation_id);
    let late = t0 + USAGE_REFRESH * 3;
    assert!(keep_analysis_at(&mut feature, late).is_empty());
    assert_eq!(feature.analysis_refresh_in(late), None);
}

// Given: an analysis asked for one period / When: the period changes before the answer comes
// Then: the late answer is not drawn under the new period
#[test]
fn an_answer_of_an_earlier_question_is_not_drawn() {
    let mut feature = DiagnosticsFeature::default();
    let t0 = Instant::now();
    let old = keep_analysis_at(&mut feature, t0);
    let get = analysis_of(&old[0]).clone();
    feature.counting_changed();
    feature.reply(old[0].tag, analysis_reply(&get, small_summary(get.range)));
    assert!(
        feature.analysis.is_none(),
        "the old question's answer is dropped"
    );
    let again = keep_analysis_at(&mut feature, t0);
    assert_eq!(again.len(), 1, "the new question is asked once");
    assert_ne!(analysis_of(&again[0]).operation_id, get.operation_id);
}

// Given: choices held for one day / When: an analysis answers for the next day
// Then: the choices are asked again, and only they
#[test]
fn a_new_day_in_the_analysis_asks_the_filter_choices_again() {
    let mut feature = DiagnosticsFeature::default();
    feature
        .choices
        .adopt(UsageRange::Last7Days, "2026-10-20", &Default::default());
    let t0 = Instant::now();
    let asks = keep_analysis_at(&mut feature, t0);
    let get = analysis_of(&asks[0]).clone();
    assert!(drive(&mut feature, |feature, ctx| feature.keep_choices(ctx)).is_empty());
    let mut next = small_summary(get.range);
    next.to_day = "2026-10-21".into();
    feature.reply(asks[0].tag, analysis_reply(&get, next));
    let choices = drive(&mut feature, |feature, ctx| feature.keep_choices(ctx));
    assert_eq!(choices.len(), 1);
    assert_eq!(summary_of(&choices[0]).range, UsageRange::Last7Days);
    assert!(summary_of(&choices[0]).filter.is_empty());
}

// Given: a refused analysis / When: Retry is pressed
// Then: it is asked again at once
#[test]
fn a_failed_analysis_can_be_retried_by_hand() {
    let mut screen = plain();
    let first = asked(&mut screen);
    let get = summary_of(&first[1]).clone();
    answer(
        &mut screen,
        first[1].tag,
        usage(&get, OperationState::Ready, 0),
    );
    let (mut screen, asks) = open_analysis(screen);
    let refusal = FeatureReply::Query(Err(FeatureError::new("analysis unavailable")));
    answer(&mut screen, asks[0].tag, refusal);
    screen.get_by_role_and_label(Role::Button, "Retry").click();
    steps(&mut screen);
    let again = asked(&mut screen);
    assert_eq!(again.len(), 1);
    assert_ne!(
        analysis_of(&again[0]).operation_id,
        analysis_of(&asks[0]).operation_id
    );
}

// Given: an analysis that ranked six retained requests and drew three / When: the Charts and the
//        Table are opened
// Then: the Latency section states the percentiles with the number of requests they rank and
//       how many dots are drawn; the Table has the Avg TTFT and p95 TTFT columns; nothing more
//       is asked
#[test]
fn the_latency_section_and_the_table_columns_show_the_percentiles_and_their_sample() {
    let mut screen = analysed(small_summary, plain());
    for title in ["Latency", "TTFT by day", "TTFT vs duration"] {
        screen.get_by_label(title);
    }
    screen.get_by_label("p50 400ms · p95 2.3s over 6 retained requests");
    screen.get_by_label_contains("All 3 requests drawn.");
    assert_english(&screen);

    screen.get_by_role_and_label(Role::Button, "Table").click();
    steps(&mut screen);
    for column in ["Avg TTFT", "p95 TTFT"] {
        screen.get_by_role_and_label(Role::Button, column);
    }
    assert!(asked(&mut screen).is_empty());
    assert_english(&screen);
}

/// Latency a reader would see: 2,000 drawn requests out of 5,816, a median that drifts, a p95
/// with a long tail, one day nothing was ranked on (a gap), and percentiles for every group.
fn ranked_latency(analysis: &mut UsageAnalysis) {
    // A seeded generator, so the picture is the same every time: log-normal first-token times
    // and a duration that grows with the length of the answer.
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut uniform = move || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 11) as f64 / (1_u64 << 53) as f64
    };
    let mut normal = move || (0..6).map(|_| uniform()).sum::<f64>() - 3.0;
    let mut points = (0..2_000)
        .map(|_| {
            let ttft = (440.0 * (0.55 * normal()).exp()).max(60.0);
            let answer = 3_500.0 * (0.9 * normal()).exp();
            LatencyPoint(ttft as u32, (ttft + answer) as u32)
        })
        .collect::<Vec<_>>();
    points.sort_by_key(|point| (point.0, point.1));
    let days: Vec<UsageDayLatency> = analysis
        .days
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != 3)
        .map(|(index, day)| UsageDayLatency {
            day: day.day.clone(),
            ttft: quantiles(
                700 + index as u32 * 90,
                430 + index as u32 * 35,
                1_700 + index as u32 * 240,
            ),
        })
        .collect();
    // A week or a month ranks its own requests together; here its figure is only made to look
    // like one: the highest p95 of its days, in the order the host lists the spans.
    let (week_starts, month_starts) =
        span_starts(analysis.days.iter().map(|day| day.day.as_str())).unwrap();
    let spans = |starts: &[String], of: fn(LocalDay) -> LocalDay| -> Vec<Option<u32>> {
        starts
            .iter()
            .map(|start| {
                days.iter()
                    .filter(|day| of(LocalDay::parse(&day.day).unwrap()).to_string() == *start)
                    .map(|day| day.ttft.p95_ms)
                    .max()
            })
            .collect()
    };
    analysis.latency = UsageLatency {
        period: Some(quantiles(5_816, 520, 2_480)),
        weeks: spans(&week_starts, LocalDay::week_start),
        months: spans(&month_starts, LocalDay::month_start),
        days,
        scatter_population: 5_816,
        scatter: points,
    };
    let listed = |len: usize| {
        (0..len)
            .map(|i| {
                Some(quantiles(
                    900 - i as u32 * 60,
                    380 + i as u32 * 70,
                    1_500 + i as u32 * 420,
                ))
            })
            .collect::<Vec<_>>()
    };
    analysis.providers.ttft = listed(analysis.providers.groups.len());
    analysis.models.ttft = listed(analysis.models.models.len());
    analysis.projects.ttft = listed(analysis.projects.groups.len());
    analysis.threads.ttft = listed(analysis.threads.groups.len());
}

// Given: the showcase ledger with 2,000 drawn requests / When: the Charts page is drawn at the
//        pane widths 1008 and 720, the pointer rests on a dot near the right edge, and the Table
//        shows the day rows / Then: the Latency section, the dot's label (complete, inside the
//        pane) and the TTFT columns can be captured (`EVORCH_CORE_CLIENT_CAPTURE`)
#[test]
fn the_latency_section_the_scatter_hover_and_the_ttft_columns_are_drawn_at_both_widths() {
    for width in [1008.0, 720.0] {
        let mut screen = showcase_screen(width);
        screen.set_size(egui::vec2(width, 1700.0));
        steps(&mut screen);
        shown(&screen, "Latency");
        shown(&screen, "TTFT by day");
        shown(&screen, "TTFT vs duration");
        screen.get_by_label("p50 520ms · p95 2.5s over 5816 retained requests");
        capture(&mut screen, &format!("latency-{width}"));

        let slowest = screen
            .output()
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Circle(circle) if circle.radius < 3.0 => Some(circle.center),
                _ => None,
            })
            .max_by(|a, b| a.x.total_cmp(&b.x))
            .expect("the dots of the scatter");
        screen.hover_at(slowest);
        steps(&mut screen);
        let label = painted_texts(&screen)
            .into_iter()
            .find(|text| text.starts_with("TTFT ") && text.contains(" · duration "))
            .expect("the label of the dot under the pointer");
        let shape = screen
            .output()
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    Some((text.visual_bounding_rect(), shape.clip_rect))
                }
                _ => None,
            })
            .unwrap();
        assert!(
            shape.1.contains_rect(shape.0),
            "{label:?} fits {:?} at width {width}",
            shape.1
        );
        capture(&mut screen, &format!("latency-hover-{width}"));

        screen.remove_cursor();
        screen.get_by_role_and_label(Role::Button, "Table").click();
        steps(&mut screen);
        capture(&mut screen, &format!("table-latency-{width}"));

        pick(&mut screen, 1, "Week");
        steps(&mut screen);
        capture(&mut screen, &format!("table-latency-week-{width}"));
        pick(&mut screen, 1, "Month");
        steps(&mut screen);
        capture(&mut screen, &format!("table-latency-month-{width}"));
        assert_english(&screen);
    }
}
