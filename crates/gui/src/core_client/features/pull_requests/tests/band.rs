//! The pull requests in the progress band: their chips on the plan row (or a row of their own
//! without a plan), the drawer above it and the height of its description area.
use super::*;
use crate::panes::conversation_plan::PlanBand;
use crate::panes::goal_widgets::progress_band;
use egui::{Key, Modifiers};
use workbench_protocol::namespaces::execution::plan::{
    PlanProgress, PlanStatusValues, PlanSummary,
};

const SPLITTER: Role = Role::Splitter;

/// What the band is drawn from and what it was asked.
struct Band {
    shown: ThreadPullRequest,
    plan: Option<PlanSummary>,
    expanded: bool,
    tab: PrTab,
    room: f32,
    asked: Vec<BarChoice>,
}

/// A plan with two tasks, one done.
fn half_done() -> PlanSummary {
    PlanSummary {
        thread: id(THREAD),
        plan_id: Some("plan-1".into()),
        revision: Revision(1),
        progress: PlanProgress {
            node_count: 2,
            leaf_count: 2,
            leaf_counts: PlanStatusValues {
                completed: 1,
                pending: 1,
                ..PlanStatusValues::default()
            },
            weighted_ppm: PlanStatusValues {
                completed: 500_000,
                pending: 500_000,
                ..PlanStatusValues::default()
            },
        },
        updated_at_unix_ms: Some(1),
        lane_leaves: 0,
    }
}

fn band_of(
    shown: ThreadPullRequest,
    plan: Option<PlanSummary>,
    expanded: bool,
    size: egui::Vec2,
) -> Harness<'static, Band> {
    band_with_step(shown, plan, expanded, size, 1.0 / 4.0)
}

/// [`band_of`] with each step lasting `step_dt` seconds: two clicks are a double click only when
/// they are closer in time than egui allows.
fn band_with_step(
    shown: ThreadPullRequest,
    plan: Option<PlanSummary>,
    expanded: bool,
    size: egui::Vec2,
    step_dt: f32,
) -> Harness<'static, Band> {
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .with_step_dt(step_dt)
        .with_size(size)
        .build_ui_state(
            |ui, state: &mut Band| {
                crate::theme::install(ui.ctx());
                let bar = view::bar_view(
                    &state.shown,
                    view::BarShape {
                        expanded: state.expanded,
                        switch: true,
                        actions_enabled: true,
                        now_ns: now_ns(),
                        tab: state.tab,
                    },
                )
                .expect("a linked thread has a bar");
                let plan = state.plan.as_ref().map(|summary| PlanBand {
                    summary: Some(summary),
                });
                let out = progress_band::<()>(
                    ui,
                    "band",
                    None,
                    None::<fn(&mut egui::Ui) -> Option<()>>,
                    0.0,
                    plan,
                    Some(widgets::PullRequestBand {
                        view: &bar,
                        room: state.room,
                    }),
                );
                state.asked.extend(out.pull_request);
            },
            Band {
                shown,
                plan,
                expanded,
                tab: PrTab::Overview,
                room: 600.0,
                asked: Vec::new(),
            },
        );
    harness.run_steps(5);
    harness
}

fn description_height(harness: &Harness<'static, Band>) -> f32 {
    let (viewport, _): (egui::Rect, egui::Vec2) = harness
        .ctx
        .data(|data| data.get_temp(egui::Id::unique(VIEWPORT_PROBE)))
        .expect("the description area reports its viewport");
    viewport.height()
}

fn handle<'a>(harness: &'a Harness<'static, Band>) -> egui_kittest::Node<'a> {
    harness.get_by_role_and_label(SPLITTER, widgets::RESIZE_LABEL)
}

fn press(harness: &mut Harness<'static, Band>, modifiers: Modifiers, key: Key) {
    harness.key_press_modifiers(modifiers, key);
    harness.run_steps(3);
}

fn focus_handle(harness: &mut Harness<'static, Band>) {
    handle(harness).focus();
    harness.run_steps(2);
}

fn two_prs_one_failing() -> ThreadPullRequest {
    multi_for_band(vec![
        (8, 5, Some(open_snapshot(true))),
        (7, 4, Some(open_snapshot(false))),
    ])
}

fn multi_for_band(links: Vec<(u64, u64, Option<SnapshotView>)>) -> ThreadPullRequest {
    let mut shown = view_of(THREAD, false);
    shown.links = links
        .iter()
        .map(|(number, revision, snapshot)| {
            summary_of(link_view(*number, *revision), snapshot.as_ref())
        })
        .collect();
    let (_, revision, snapshot) = links.last().unwrap().clone();
    shown.focus = Some(detail(revision, snapshot));
    shown
}

// Given: a thread with a plan and one with pull requests only
// When: the band is drawn collapsed
// Then: the plan row carries the chips between its progress and its open button, with the
// percentage while the row is wide; without a plan a row of its own says "Pull requests" and
// has neither the open button nor a plan to open; with no width the bar gives up its percentage
#[test]
fn the_chips_ride_the_plan_row_and_stand_alone_without_a_plan() {
    let with_plan = band_of(
        two_prs_one_failing(),
        Some(half_done()),
        false,
        egui::vec2(800.0, 300.0),
    );
    let open = with_plan.get_by_label("Open plan").rect();
    let plus = with_plan.get_by_label("Link another PR").rect();
    let chips = [
        with_plan.get_by_label("o/r#8: failing").rect(),
        with_plan.get_by_label("o/r#7: passing").rect(),
    ];
    assert!(plus.right() <= open.left(), "{plus:?} {open:?}");
    assert!(chips[1].right() <= plus.left(), "{chips:?} {plus:?}");
    assert!(
        chips[0].right() <= chips[1].left(),
        "newest first: {chips:?}"
    );
    assert!((chips[0].height() - 24.0).abs() < 0.5, "chips are 24 high");
    let percent = with_plan.get_by_label("50%").rect();
    assert!(
        percent.right() < chips[0].left(),
        "{percent:?} before the chips"
    );
    assert!(with_plan.query_by_label("Pull requests").is_none());

    let narrow = band_of(
        two_prs_one_failing(),
        Some(half_done()),
        false,
        egui::vec2(420.0, 300.0),
    );
    assert!(
        narrow.query_by_label("50%").is_none(),
        "no percentage in a narrow row"
    );
    narrow.get_by_label("Open plan");
    narrow.get_by_label("Link another PR");

    let alone = band_of(two_prs_one_failing(), None, false, egui::vec2(800.0, 300.0));
    alone.get_by_label("Pull requests");
    alone.get_by_label("o/r#8: failing");
    alone.get_by_label("Link another PR");
    assert!(alone.query_by_label("Open plan").is_none());
}

// Given: a failing and a passing pull request, the passing one shown / When: the shown chip
// and then the other are pressed / Then: the shown one toggles the drawer, the other asks to be
// shown (the feature opens its drawer when it applies the choice)
#[test]
fn the_shown_chip_toggles_the_drawer_and_another_asks_to_be_shown() {
    let mut harness = band_of(two_prs_one_failing(), None, false, egui::vec2(800.0, 300.0));
    harness.get_by_label("o/r#7: passing").click();
    harness.run_steps(2);
    harness.get_by_label("o/r#8: failing").click();
    harness.run_steps(2);
    assert_eq!(
        harness.state().asked,
        [BarChoice::ToggleExpanded, BarChoice::SelectLink(5)]
    );
}

// Given: the drawer open on a failing pull request, with a plan
// When: it is drawn
// Then: top to bottom it is the handle, the number and state, the repository and review, the
// controls with the tabs, the failed check names on a red line that points to the Checks tab,
// the checkout warning, the description, and then the plan row
#[test]
fn the_drawer_stacks_its_rows_in_order_above_the_plan_row() {
    let mut shown = failing(view(true));
    shown.focus.as_mut().unwrap().local_head = Some("bbbbbbbbbbbb".into());
    let harness = band_of(shown, Some(half_done()), true, egui::vec2(900.0, 700.0));
    let top = |rect: egui::Rect| rect.top();
    let rows = [
        top(handle(&harness).rect()),
        top(harness.get_by_label("#7").rect()),
        top(harness.get_by_label_contains("Review: None").rect()),
        top(harness.get_by_label("Auto fix").rect()),
        top(harness
            .get_by_label_contains("see the Checks tab for details")
            .rect()),
        top(harness
            .get_by_label_contains("differs from the pull request head")
            .rect()),
        top(harness.get_by_label("Honour the redirect target.").rect()),
        top(harness.get_by_label("Open plan").rect()),
    ];
    assert!(
        rows.windows(2).all(|pair| pair[0] < pair[1]),
        "the rows are out of order: {rows:?}"
    );
    let controls = harness.get_by_label("Unlink").rect();
    let tabs = harness.get_by_label("Checks").rect();
    assert!(
        controls.right() < tabs.left(),
        "tabs on the right: {controls:?} {tabs:?}"
    );
    assert!(
        (controls.center().y - tabs.center().y).abs() < 1.0,
        "tabs share the controls' row at 900 wide"
    );
    harness.get_by_label_contains("test failed");
    assert!((handle(&harness).rect().height() - 10.0).abs() < 0.5);
}

// Given: the drawer in a window narrower than 640 / When: it is drawn
// Then: the tabs wrap under the controls
#[test]
fn the_tabs_wrap_under_the_controls_in_a_narrow_drawer() {
    let harness = band_of(failing(view(true)), None, true, egui::vec2(500.0, 700.0));
    let controls = harness.get_by_label("Unlink").rect();
    let tabs = harness.get_by_label("Checks").rect();
    assert!(
        tabs.top() >= controls.bottom() - 1.0,
        "{controls:?} {tabs:?}"
    );
}

// Given: a passing pull request / When: the drawer is drawn / Then: there is no red line
#[test]
fn a_passing_pull_request_has_no_failure_line() {
    let harness = band_of(view(true), None, true, egui::vec2(900.0, 700.0));
    assert!(
        harness
            .query_by_label_contains("see the Checks tab for details")
            .is_none()
    );
}

// Given: the drawer with its description area at the default
// When: keys are pressed on the focused handle
// Then: the arrows move it by 16 (48 with Shift), Home takes 64, End takes what the band
// leaves under its room (the log's 96 is kept by the room it is given), and no key goes past
// either end
#[test]
fn the_handles_keys_move_the_description_area_within_its_limits() {
    let mut harness = band_of(failing(view(true)), None, true, egui::vec2(900.0, 800.0));
    harness.state_mut().room = 400.0;
    harness.run_steps(3);
    assert_eq!(description_height(&harness), widgets::DESCRIPTION_DEFAULT);
    assert_eq!(
        handle(&harness).accesskit_node().numeric_value(),
        Some(f64::from(widgets::DESCRIPTION_DEFAULT))
    );
    focus_handle(&mut harness);
    press(&mut harness, Modifiers::NONE, Key::ArrowUp);
    assert_eq!(description_height(&harness), 136.0);
    press(&mut harness, Modifiers::SHIFT, Key::ArrowUp);
    assert_eq!(description_height(&harness), 184.0);
    press(&mut harness, Modifiers::NONE, Key::ArrowDown);
    assert_eq!(description_height(&harness), 168.0);
    press(&mut harness, Modifiers::SHIFT, Key::ArrowDown);
    assert_eq!(description_height(&harness), 120.0);

    press(&mut harness, Modifiers::NONE, Key::Home);
    assert_eq!(description_height(&harness), widgets::DESCRIPTION_MIN);
    press(&mut harness, Modifiers::SHIFT, Key::ArrowDown);
    assert_eq!(
        description_height(&harness),
        widgets::DESCRIPTION_MIN,
        "no less than the least"
    );

    press(&mut harness, Modifiers::NONE, Key::End);
    let most = description_height(&harness);
    assert!(
        most > 184.0,
        "End reaches further than the arrows did: {most}"
    );
    let band =
        harness.get_by_label("Pull requests").rect().bottom() - handle(&harness).rect().top();
    assert!(
        band <= 400.0 && 400.0 - band < 20.0,
        "the band takes the room it was given, not more: {band}"
    );
    press(&mut harness, Modifiers::SHIFT, Key::ArrowUp);
    assert_eq!(description_height(&harness), most, "no more than the most");
    assert_eq!(
        handle(&harness).accesskit_node().numeric_value(),
        Some(f64::from(most))
    );
}

// Given: a room too small for even the least description area
// When: it is drawn and End is pressed / Then: the area keeps its minimum
#[test]
fn a_room_that_is_too_small_still_leaves_the_minimum() {
    let mut harness = band_of(failing(view(true)), None, true, egui::vec2(900.0, 800.0));
    harness.state_mut().room = 10.0;
    harness.run_steps(3);
    assert_eq!(description_height(&harness), widgets::DESCRIPTION_MIN);
    focus_handle(&mut harness);
    press(&mut harness, Modifiers::NONE, Key::End);
    assert_eq!(description_height(&harness), widgets::DESCRIPTION_MIN);
}

// Given: the drawer open / When: the handle is dragged up by 40 and then double clicked
// Then: the area grows by 40, following the pointer, and a double click goes back to 120
#[test]
fn dragging_the_handle_up_grows_the_area_and_a_double_click_resets_it() {
    let mut harness = band_of(failing(view(true)), None, true, egui::vec2(900.0, 800.0));
    let from = handle(&harness).rect().center();
    harness.hover_at(from);
    harness.run_steps(2);
    harness.drag_at(from);
    harness.run_steps(2);
    let to = from - egui::vec2(0.0, 40.0);
    harness.hover_at(to);
    harness.run_steps(3);
    assert_eq!(
        description_height(&harness),
        widgets::DESCRIPTION_DEFAULT + 40.0
    );
    harness.drop_at(to);
    harness.run_steps(3);
    assert_eq!(
        description_height(&harness),
        widgets::DESCRIPTION_DEFAULT + 40.0
    );

    let mut quick = band_with_step(
        failing(view(true)),
        None,
        true,
        egui::vec2(900.0, 800.0),
        0.01,
    );
    focus_handle(&mut quick);
    press(&mut quick, Modifiers::SHIFT, Key::ArrowUp);
    assert_eq!(description_height(&quick), 168.0);
    handle(&quick).click();
    handle(&quick).click();
    quick.run_steps(3);
    assert_eq!(description_height(&quick), widgets::DESCRIPTION_DEFAULT);
}

// Given: a height chosen on the handle
// When: the shown pull request, then the whole thread, change
// Then: the same height stays: it is one value of the window, held in memory, never saved
#[test]
fn the_chosen_height_stays_across_pull_request_and_thread_switches() {
    let mut harness = band_of(two_prs_one_failing(), None, true, egui::vec2(900.0, 800.0));
    focus_handle(&mut harness);
    press(&mut harness, Modifiers::SHIFT, Key::ArrowUp);
    assert_eq!(description_height(&harness), 168.0);
    assert_eq!(
        widgets::chosen_description_height(&harness.ctx),
        Some(168.0)
    );

    harness.state_mut().shown = multi_for_band(vec![
        (8, 5, Some(open_snapshot(true))),
        (7, 4, Some(open_snapshot(false))),
    ]);
    harness.state_mut().shown.focus = Some(detail(5, Some(open_snapshot(true))));
    harness.run_steps(3);
    assert_eq!(description_height(&harness), 168.0, "another pull request");

    harness.state_mut().shown = view_of("another-thread", true);
    harness.state_mut().expanded = false;
    harness.run_steps(3);
    harness.state_mut().expanded = true;
    harness.run_steps(3);
    assert_eq!(
        description_height(&harness),
        168.0,
        "another thread, closed and opened"
    );
}

// Given: a chosen height and a band that then has less room
// When: the room shrinks and grows back
// Then: the area is held to the room while it is small and is what was chosen again after
#[test]
fn the_height_is_held_to_the_room_when_the_window_shrinks() {
    let mut harness = band_of(failing(view(true)), None, true, egui::vec2(900.0, 800.0));
    focus_handle(&mut harness);
    press(&mut harness, Modifiers::SHIFT, Key::ArrowUp);
    press(&mut harness, Modifiers::SHIFT, Key::ArrowUp);
    assert_eq!(description_height(&harness), 216.0);
    harness.state_mut().room = 300.0;
    harness.run_steps(4);
    let held = description_height(&harness);
    assert!((widgets::DESCRIPTION_MIN..216.0).contains(&held), "{held}");
    harness.state_mut().room = 600.0;
    harness.run_steps(4);
    assert_eq!(description_height(&harness), 216.0);
}

// Given: assistive technology that increments and decrements the splitter
// Then: each step moves the area by 16
#[test]
fn assistive_technology_steps_the_height() {
    let mut harness = band_of(failing(view(true)), None, true, egui::vec2(900.0, 800.0));
    handle(&harness).increment_accesskit();
    harness.run_steps(3);
    assert_eq!(description_height(&harness), 136.0);
    handle(&harness).decrement_accesskit();
    harness.run_steps(3);
    assert_eq!(description_height(&harness), 120.0);
}

// Given: a pull request with diff totals, with totals that could not be read, and without any
// When: the drawer is drawn
// Then: the totals are on the header row, or the row says they could not be read, or neither is
// drawn; the title is drawn each time
#[test]
fn the_drawer_shows_the_diff_totals_on_its_header_row() {
    const TOTALS: &str = "12 files +340 \u{2212}56";
    const UNREADABLE: &str = "Diff totals could not be read";
    for totals in [
        Some(DiffTotalsView::Counts {
            changed_files: 12,
            additions: 340,
            deletions: 56,
        }),
        Some(DiffTotalsView::Unreadable {}),
        None,
    ] {
        let shown = changed_snapshot(|snapshot| snapshot.diff_totals = totals);
        let harness = band_of(shown, None, true, egui::vec2(900.0, 700.0));
        let number = harness.get_by_label("#7").rect();
        harness.get_by_label("Fix the redirect");
        let on_the_header_row = |label: &str| {
            let rect = harness.get_by_label(label).rect();
            assert!(
                (rect.center().y - number.center().y).abs() < 1.0,
                "{rect:?} {number:?}"
            );
        };
        match totals {
            Some(DiffTotalsView::Counts { .. }) => on_the_header_row(TOTALS),
            Some(DiffTotalsView::Unreadable {}) => {
                on_the_header_row(UNREADABLE);
                assert!(harness.query_by_label_contains(" files +").is_none());
            }
            None => {
                assert!(harness.query_by_label_contains(" files +").is_none());
                assert!(harness.query_by_label(UNREADABLE).is_none());
            }
        }
    }
}
