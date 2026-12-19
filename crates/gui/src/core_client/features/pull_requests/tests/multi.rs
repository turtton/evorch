//! A thread that links several pull requests: the chips of the bar, which link a read, a
//! press and a dialog are about, and the list of the Pull requests tab.
use super::*;

const A: u64 = 4;
const B: u64 = 5;

fn merged_snapshot() -> SnapshotView {
    let mut snapshot = open_snapshot(false);
    snapshot.facts.as_mut().unwrap().state = PullRequestState::Merged;
    snapshot
}

/// An open pull request whose checks are not known.
fn no_checks_snapshot() -> SnapshotView {
    let mut snapshot = open_snapshot(false);
    snapshot.facts.as_mut().unwrap().checks.clear();
    snapshot
}

/// The thread's links, newest first, as (number, revision, stored snapshot), and the detail of
/// `focus`.
fn multi(links: &[(u64, u64, Option<SnapshotView>)], focus: u64) -> ThreadPullRequest {
    let mut view = view_of(THREAD, false);
    view.links = links
        .iter()
        .map(|(number, revision, snapshot)| {
            summary_of(link_view(*number, *revision), snapshot.as_ref())
        })
        .collect();
    let snapshot = links
        .iter()
        .find(|(_, revision, _)| *revision == focus)
        .and_then(|(_, _, snapshot)| snapshot.clone());
    view.focus = Some(detail(focus, snapshot));
    view
}

/// Link B (#8, not fetched yet) is the newest; link A (#7) is open and passing.
fn two_links(focus: u64) -> ThreadPullRequest {
    multi(&[(8, B, None), (7, A, Some(open_snapshot(false)))], focus)
}

fn focus_of(screen: &mut Harness<'static, Screen>, thread: &str) -> Option<Revision> {
    feature(screen)
        .view_of(&id(thread))
        .and_then(view::focus_revision)
}

fn labelled<S>(screen: &Harness<'static, S>, text: &str) -> usize {
    screen.query_all_by_label(text).count()
}

fn labelled_containing<S>(screen: &Harness<'static, S>, text: &str) -> usize {
    screen.query_all_by_label_contains(text).count()
}

// Given: a thread with one link, then with several / When: the row is drawn / Then: one link
// already has its chip, and every open pull request shows its CI glyph (a failing one too, the
// one that is neither the newest nor shown), then the "+" always
#[test]
fn the_row_draws_a_chip_from_one_link_with_the_ci_of_every_open_one_and_a_plus_always() {
    let one = drawn_bar(view(true), false);
    one.get_by_label("Link another PR");
    one.get_by_label("o/r#7: passing");

    let three = multi(
        &[
            (9, 6, Some(open_snapshot(true))),
            (8, B, Some(merged_snapshot())),
            (7, A, Some(open_snapshot(false))),
        ],
        A,
    );
    let harness = drawn_bar(three, false);
    harness.get_by_label("Link another PR");
    harness.get_by_label("o/r#9: failing");
    harness.get_by_label("o/r#8: merged");
    harness.get_by_label("o/r#7: passing");

    let four = multi(
        &[
            (10, 7, Some(open_snapshot(false))),
            (9, 6, Some(open_snapshot(true))),
            (8, B, Some(merged_snapshot())),
            (7, A, Some(open_snapshot(false))),
        ],
        A,
    );
    let harness = drawn_bar(four, false);
    harness.get_by_label("o/r#10: passing");
    harness.get_by_label("o/r#7: passing");
    harness.get_by_label("o/r#9: failing");
    let order: Vec<_> = harness
        .query_all_by_role(egui::accesskit::Role::Button)
        .filter_map(|node| node.accesskit_node().label().map(|label| label.to_string()))
        .filter(|label| label.starts_with("o/r#"))
        .collect();
    assert_eq!(
        order,
        [
            "o/r#10: passing",
            "o/r#9: failing",
            "o/r#8: merged",
            "o/r#7: passing"
        ],
        "newest first, a failing one is not moved to the front"
    );

    let not_fetched = multi(&[(8, B, None), (7, A, Some(open_snapshot(false)))], A);
    let harness = drawn_bar(not_fetched, false);
    harness.get_by_label("o/r#8");
    assert_eq!(
        labelled_containing(&harness, "o/r#8:"),
        0,
        "a pull request that was not fetched has no glyph to show"
    );
}

// Given: the newest link is not fetched yet and the older one is open / When: read without a
// choice / Then: the older one is shown, and the sidebar badge is of the newest plus one more
#[test]
fn the_first_link_shown_is_the_newest_open_one_and_the_badge_counts_the_rest() {
    let mut screen = loaded(two_links(A));
    assert_eq!(focus_of(&mut screen, THREAD), Some(Revision(A)));
    let badge = feature(&mut screen).menu().badge(&thread()).unwrap();
    assert_eq!((badge.number, badge.more), (8, 1));
    assert_eq!(badge.glyph, PrGlyph::Unknown);
    let hover = feature(&mut screen).menu();
    let rows: Vec<_> = hover
        .hover(&thread())
        .iter()
        .map(|row| (row.label.as_str(), row.state.as_str(), row.origin))
        .collect();
    assert_eq!(
        rows,
        [
            ("o/r#8", "Waiting for the first fetch", "manual"),
            ("o/r#7", "Open", "manual")
        ]
    );
}

// Given: two links, the older one shown / When: the other is chosen / Then: the thread is read
// again with it as the focus, nothing about it can be sent before its detail comes, and then
// Unlink and Refresh name it
#[test]
fn a_chosen_link_is_read_as_the_focus_and_acted_on_only_once_its_detail_came() {
    let mut screen = loaded(two_links(A));
    let press = feature(&mut screen)
        .bar()
        .unwrap()
        .action(BarChoice::SelectLink(B));
    feature(&mut screen).enqueue_bar(press);
    let read = asked(&mut screen);
    assert_eq!(read.len(), 1);
    assert!(matches!(
        &read[0].request,
        FeatureRequest::Query(Query::PullRequests(
            PullRequestsQuery::GetThreadPullRequest {
                focus: Some(Revision(B)),
                ..
            }
        ))
    ));
    assert!(
        !feature(&mut screen).bar().unwrap().view.actions_enabled,
        "the detail of the chosen link is not here yet"
    );
    assert!(screen.get_by_label("Unlink").accesskit_node().is_disabled());

    answer(&mut screen, read[0].tag, thread_reply(two_links(B)));
    assert_eq!(focus_of(&mut screen, THREAD), Some(Revision(B)));
    screen.get_by_label("Unlink").click();
    let sent = asked(&mut screen);
    let PullRequestsCommand::UnlinkPullRequest(unlink) = pr_command(&sent[0]) else {
        panic!("an unlink was expected");
    };
    assert_eq!(unlink.link_revision, Some(Revision(B)));
    answer(
        &mut screen,
        sent[0].tag,
        command_reply(operation_view(
            &unlink.operation_id,
            PullRequestOperationKind::Unlink,
            OperationState::Failed {
                code: ErrorCode::Conflict,
            },
        )),
    );
    let _ = asked(&mut screen);
    screen.get_by_label("Refresh").click();
    let sent = asked(&mut screen);
    let PullRequestsCommand::RefreshPullRequest(refresh) = pr_command(&sent[0]) else {
        panic!("a refresh was expected");
    };
    assert_eq!(refresh.link_revision, Some(Revision(B)));
}

// Given: B was chosen and then A again, and the read for B is still out / When: it lands /
// Then: it is dropped whole (the view and the choice stay), and the thread is read for A
#[test]
fn a_reply_for_a_link_the_person_has_left_is_dropped() {
    let mut screen = loaded(two_links(A));
    let choose = |screen: &mut Harness<'static, Screen>, revision: u64| {
        let press = feature(screen)
            .bar()
            .unwrap()
            .action(BarChoice::SelectLink(revision));
        feature(screen).enqueue_bar(press);
    };
    choose(&mut screen, B);
    let for_b = asked(&mut screen);
    choose(&mut screen, A);
    screen.run_steps(2);
    answer(&mut screen, for_b[0].tag, thread_reply(two_links(B)));
    assert_eq!(
        focus_of(&mut screen, THREAD),
        Some(Revision(A)),
        "the reply for B changes nothing"
    );
    let again = asked(&mut screen);
    assert_eq!(again.len(), 1);
    assert!(matches!(
        &again[0].request,
        FeatureRequest::Query(Query::PullRequests(
            PullRequestsQuery::GetThreadPullRequest {
                focus: Some(Revision(A)),
                ..
            }
        ))
    ));
}

// Given: B was chosen and ended meanwhile / When: the read for B returns another focus / Then:
// the choice is forgotten and the core's pick is shown
#[test]
fn a_chosen_link_that_ended_gives_the_choice_back_to_the_core() {
    let mut screen = loaded(two_links(A));
    let press = feature(&mut screen)
        .bar()
        .unwrap()
        .action(BarChoice::SelectLink(B));
    feature(&mut screen).enqueue_bar(press);
    let read = asked(&mut screen);
    answer(&mut screen, read[0].tag, thread_reply(view(true)));
    assert_eq!(focus_of(&mut screen, THREAD), Some(Revision(A)));
    screen.get_by_label("Unlink").click();
    assert_eq!(
        asked(&mut screen).len(),
        1,
        "the screen is not left waiting for B"
    );
}

// Given: a press drawn for A that is applied after B was chosen / Then: it is not sent
#[test]
fn a_press_made_for_one_link_is_not_sent_for_another() {
    let mut screen = loaded(two_links(A));
    let unlink = feature(&mut screen)
        .bar()
        .unwrap()
        .action(BarChoice::Unlink);
    let select = feature(&mut screen)
        .bar()
        .unwrap()
        .action(BarChoice::SelectLink(B));
    feature(&mut screen).enqueue_bar(select);
    let read = asked(&mut screen);
    answer(&mut screen, read[0].tag, thread_reply(two_links(B)));
    feature(&mut screen).enqueue_bar(unlink);
    assert!(asked(&mut screen).is_empty());
    screen.get_by_label(failure_label(ErrorCode::StaleRevision, false));
}

// Given: the confirmation of moving auto fix opened for A / When: B is chosen and its detail
// has come, and Move is pressed / Then: nothing is sent and the dialog is closed
#[test]
fn the_confirmation_of_a_move_is_not_sent_once_another_link_is_shown() {
    for reset in [false, true] {
        let moved = |mut view: ThreadPullRequest| {
            for focus in view.focus.iter_mut() {
                let auto = focus.auto_fix.as_mut().unwrap();
                auto.destination = Some(id("t-other"));
                auto.enabled = reset;
                auto.limit_reached = reset;
                auto.used = if reset { 3 } else { 1 };
            }
            view
        };
        let mut screen = loaded(moved(two_links(A)));
        screen
            .get_by_label(if reset { "Reset count" } else { "Auto fix" })
            .click();
        assert!(asked(&mut screen).is_empty(), "the move is confirmed first");
        feature(&mut screen).select_link(&thread(), Revision(B));
        let read = asked(&mut screen);
        answer(&mut screen, read[0].tag, thread_reply(moved(two_links(B))));
        screen.get_by_label(MOVE_LABEL).click();
        assert!(asked(&mut screen).is_empty(), "reset={reset}");
        screen.get_by_label(VIEW_CHANGED);
        assert!(screen.query_by_label(MOVE_LABEL).is_none());
    }
}

// Given: nothing changed / When: Move is pressed / Then: the same command is sent
#[test]
fn the_confirmation_of_a_move_is_sent_while_the_view_is_the_one_it_was_asked_about() {
    let mut shown = two_links(A);
    shown
        .focus
        .as_mut()
        .unwrap()
        .auto_fix
        .as_mut()
        .unwrap()
        .destination = Some(id("t-other"));
    let mut screen = loaded(shown);
    screen.get_by_label("Auto fix").click();
    assert!(asked(&mut screen).is_empty());
    screen.get_by_label(MOVE_LABEL).click();
    let sent = asked(&mut screen);
    let PullRequestsCommand::ChangeAutoFixDestination(change) = pr_command(&sent[0]) else {
        panic!("a destination change was expected");
    };
    assert_eq!(change.link_revision, Revision(A));
}

// Given: four links (an open one that passes and is shown, one that fails, an open one without
// checks, one not fetched) / Then: every row has its title, a state word made from the stored
// state, and for every open one a CI mark apart from it; the not fetched one has none
#[test]
fn every_row_of_the_tab_says_its_state_and_every_open_one_its_ci() {
    let screen = loaded(multi(
        &[
            (10, 8, Some(open_snapshot(false))),
            (9, 7, Some(open_snapshot(true))),
            (8, 6, Some(no_checks_snapshot())),
            (7, 5, None),
        ],
        8,
    ));
    screen.get_by_label("Linked 4");
    screen.get_by_label("Waiting for the first fetch");
    assert_eq!(labelled_containing(&screen, "CI unknown"), 1);
    assert_eq!(labelled_containing(&screen, "CI failing"), 1);
    assert!(
        labelled_containing(&screen, "CI passing") >= 1,
        "the row, and the shown bar"
    );
    assert!(
        labelled(&screen, "Open") >= 3,
        "a state word for each open row, whatever its CI"
    );
    for label in ["o/r#10", "o/r#9", "o/r#8", "o/r#7"] {
        assert!(labelled(&screen, label) >= 1, "{label}");
        screen.get_by_label(&format!("Unlink {label}"));
    }
}

// Given: a fetch that failed for an open pull request and one for a pull request never fetched
// / Then: they are told apart
#[test]
fn a_failed_fetch_is_told_for_an_open_row_and_for_a_row_never_fetched() {
    let mut failed_open = open_snapshot(false);
    failed_open.last_failure = fetch_failure();
    let mut view = multi(&[(8, B, None), (7, A, Some(failed_open))], A);
    view.links[0].fetch_failed = true;
    let screen = loaded(view);
    screen.get_by_label("Not fetched");
    screen.get_by_label("Fetch failed");
}

// Given: a row other than the shown one / When: its Unlink is pressed / Then: that link is
// unlinked and the shown one stays
#[test]
fn the_tab_unlinks_the_row_that_was_pressed() {
    let mut screen = loaded(two_links(A));
    screen.get_by_label("Unlink o/r#8").click();
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let PullRequestsCommand::UnlinkPullRequest(unlink) = pr_command(&sent[0]) else {
        panic!("an unlink was expected");
    };
    assert_eq!(unlink.link_revision, Some(Revision(B)));
    assert_eq!(unlink.expected_revision, Revision(3));
    assert_eq!(focus_of(&mut screen, THREAD), Some(Revision(A)));
}

// Given: links the core did not list / Then: the tab counts them and says so, and the badge
// counts them
#[test]
fn links_the_core_left_out_are_counted_and_said() {
    let mut shown = two_links(A);
    shown.omitted_links = 5;
    let mut screen = loaded(shown);
    screen.get_by_label("Linked 7");
    screen.get_by_label("5 more linked pull requests are not listed here.");
    let badge = feature(&mut screen).menu().badge(&thread()).unwrap();
    assert_eq!(badge.more, 6);
}

// Given: a summary the core could not read in full / Then: the row says so
#[test]
fn a_row_the_core_could_not_read_says_so() {
    let mut shown = two_links(A);
    shown.links[0].unreadable = true;
    let screen = loaded(shown);
    screen.get_by_label("Some details could not be read");
}

// Given: the tab's "Link PR…" / When: pressed / Then: the dialog that links another one opens
#[test]
fn the_plus_and_the_tab_open_the_link_dialog() {
    let mut screen = loaded(two_links(A));
    screen.get_by_label("Link PR…").click();
    let _ = asked(&mut screen);
    screen.get_by_label("Link pull request");
}

// Given: a hover list of many rows / When: drawn in the sidebar's hover / Then: every listed row
// is reachable
#[test]
fn the_hover_lists_what_the_core_listed_and_counts_the_rest() {
    let links: Vec<_> = (0..256_u64).map(|n| (1000 - n, 500 - n, None)).collect();
    let mut shown = multi(&links, 500);
    shown.omitted_links = 10;
    let hover = view::hover_rows(&shown);
    assert_eq!(hover.len(), 256);
    let badge = view::badge(&shown).unwrap();
    assert_eq!(badge.more, 255 + 10);
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui(move |ui| {
            crate::theme::install(ui.ctx());
            widgets::pull_request_badge(ui, badge, &hover);
        });
    harness.run_steps(2);
    harness.get_by_label_contains("and 265 more");
    harness.get_by_label_contains("Pull request #1000").hover();
    harness.run_steps(4);
    harness.get_by_label_contains("o/r#1000 ·");
    harness.get_by_label_contains("and 10 more");
}

/// The height the bar left over, as the last frame saw it.
type Left = std::rc::Rc<std::cell::Cell<f32>>;
/// The choice the bar last gave.
type Pressed = std::rc::Rc<std::cell::Cell<Option<widgets::BarChoice>>>;

/// The bar over a `width` wide column of 600 high, and what it left of the height and what was
/// pressed.
fn bar_in_column(shown: ThreadPullRequest, width: f32) -> (Harness<'static>, Left, Pressed) {
    let left = std::rc::Rc::new(std::cell::Cell::new(0.0));
    let pressed = std::rc::Rc::new(std::cell::Cell::new(None));
    let (left_in, pressed_in) = (left.clone(), pressed.clone());
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(width, 600.0))
        .build_ui(move |ui| {
            crate::theme::install(ui.ctx());
            let bar = view::bar_view(
                &shown,
                view::BarShape {
                    expanded: false,
                    switch: true,
                    actions_enabled: true,
                    now_ns: now_ns(),
                    tab: PrTab::Checks,
                },
            )
            .expect("a linked thread has a bar");
            if let Some(choice) = band_bar(ui, &bar, 600.0) {
                pressed_in.set(Some(choice));
            }
            left_in.set(ui.available_height());
        });
    harness.run_steps(6);
    (harness, left, pressed)
}

/// `count` open links, newest first, the oldest one the focus.
fn many_links(count: u64) -> ThreadPullRequest {
    let links: Vec<_> = (0..count)
        .map(|i| (100 + count - i, 1 + count - i, Some(open_snapshot(false))))
        .collect();
    multi(&links, 1 + 1)
}

// Given: two links, then forty, in a narrow column / When: the row is drawn / Then: the row is as
// tall with forty chips as with two (the chips scroll sideways, none wraps into more rows), so
// the conversation keeps its height, and the "+" is still drawn and pressable
#[test]
fn many_chips_do_not_take_the_height_of_the_conversation() {
    let (_two, two_left, _) = bar_in_column(many_links(2), 360.0);
    let (many, many_left, pressed) = bar_in_column(many_links(40), 360.0);
    assert!(many_left.get() > 300.0, "the conversation keeps its room");
    assert_eq!(
        two_left.get(),
        many_left.get(),
        "forty chips take no more height than two"
    );
    let mut many = many;
    many.get_by_label("Link another PR").click();
    many.run_steps(2);
    assert_eq!(pressed.get(), Some(widgets::BarChoice::LinkAnother));
}

// Given: forty links with the last (oldest) one shown, and with the newest shown / When: the
// bar is drawn in a narrow column / Then: the shown chip is scrolled into the visible row, and
// the "+" is inside the column in both
#[test]
fn the_shown_chip_and_the_plus_are_inside_the_narrow_row() {
    let width = 360.0;
    for (focus, number) in [(2, 101), (41, 140)] {
        let mut shown = many_links(40);
        shown.focus = Some(detail(focus, Some(open_snapshot(false))));
        let (harness, _, _) = bar_in_column(shown, width);
        let plus = harness.get_by_label("Link another PR").rect();
        assert!(plus.max.x <= width && plus.min.x >= 0.0, "plus at {plus:?}");
        let chip = harness
            .get_by_label_contains(&format!("o/r#{number}"))
            .rect();
        assert!(
            chip.min.x >= 0.0 && chip.max.x <= plus.min.x,
            "the shown chip {chip:?} is left of the plus {plus:?} and inside the column"
        );
    }
}

// Given: three links, the oldest one shown, failing and made by the core, so that its chip is
// wider than the row the "+" leaves in a narrow column
// When: the bar is drawn, and the row is then scrolled by hand toward its start, for a while
// Then: the row is where the person scrolled it and is not pulled back to the shown chip
#[test]
fn a_chip_wider_than_the_row_is_scrolled_to_once_and_the_row_then_stays_where_it_is_scrolled() {
    let mut shown = multi(
        &[
            (9, 3, Some(open_snapshot(false))),
            (8, 2, Some(open_snapshot(false))),
            (7, 1, Some(open_snapshot(true))),
        ],
        1,
    );
    let link = &mut shown.links[2].link;
    link.origin = LinkOrigin::Automatic;
    link.source = Some(LinkSource {
        run_id: RunId::new("r").unwrap(),
        call_id: "call-1".into(),
    });
    let (mut harness, _, _) = bar_in_column(shown, 300.0);
    let plus = harness.get_by_label("Link another PR").rect();
    let chip_left =
        |harness: &Harness<'static>| harness.get_by_label("o/r#7: failing, auto").rect().min.x;
    let first = chip_left(&harness);
    let row_start = harness.get_by_label("Pull requests").rect().max.x;
    assert!(
        first < row_start,
        "the chip, which ends at the row's end, begins before the row does ({first} < {row_start})"
    );
    harness.hover_at(egui::pos2(plus.min.x - 12.0, plus.center().y));
    harness.run_steps(2);
    harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(40.0, 0.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: egui::Modifiers::NONE,
    });
    harness.run_steps(4);
    let scrolled = chip_left(&harness);
    assert!(
        scrolled > first + 5.0,
        "the row moved toward its start: {first} to {scrolled}"
    );
    harness.run_steps(8);
    assert!(
        (chip_left(&harness) - scrolled).abs() < 0.5,
        "the row was pulled back: {scrolled} to {}",
        chip_left(&harness)
    );
}

/// `two_links` with the newest link (#8) made by the core from `call` of run `run`.
fn newest_made_by_the_core(run: &str, call: &str) -> ThreadPullRequest {
    let mut shown = two_links(A);
    let link = &mut shown.links[0].link;
    link.origin = LinkOrigin::Automatic;
    link.source = Some(LinkSource {
        run_id: RunId::new(run).unwrap(),
        call_id: call.into(),
    });
    shown
}

fn auto_text() -> String {
    crate::theme::icons::with_icon(crate::theme::icons::SPARKLE, "auto")
}

// Given: two links, the newest made by the core by itself / When: the bar and the tab are drawn
// Then: only that link's chip and tab row say `auto`; the other chip and row keep their words
#[test]
fn an_automatic_link_says_auto_on_its_chip_and_its_row() {
    let mut bar = drawn_bar(newest_made_by_the_core("r", "call-1"), false);
    capture(&mut bar, "pr-auto-chip");
    bar.get_by_label("o/r#8, auto");
    assert!(
        bar.query_by_label("o/r#7, auto").is_none(),
        "the other chip is not marked"
    );
    let mut screen = loaded(newest_made_by_the_core("r", "call-1"));
    capture(&mut screen, "pr-auto-tab");
    screen.get_by_label(&auto_text());
    screen.get_by_label("manual");
}

// Given: a manual link only / Then: nothing says `auto`
#[test]
fn a_manual_link_is_never_marked_auto() {
    let screen = loaded(two_links(A));
    assert_eq!(labelled_containing(&screen, "auto"), 0);
}

// Given: a hover over two rows, the first made by the core / Then: the automatic row says
// `auto` and where it came from; the other row reads as before
#[test]
fn the_hover_says_where_an_automatic_link_came_from() {
    let rows = vec![
        widgets::HoverRow {
            label: "o/r#8".into(),
            state: "Open".into(),
            origin: "auto",
            auto: true,
        },
        widgets::HoverRow {
            label: "o/r#7".into(),
            state: "Open".into(),
            origin: "manual",
            auto: false,
        },
    ];
    let badge = widgets::PullRequestBadge {
        number: 8,
        glyph: PrGlyph::Unknown,
        more: 1,
    };
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .build_ui(move |ui| {
            crate::theme::install(ui.ctx());
            widgets::pull_request_badge(ui, badge, &rows);
        });
    harness.run_steps(2);
    harness.get_by_label_contains("Pull request #8").hover();
    harness.run_steps(4);
    harness.get_by_label(&format!(
        "o/r#8 · Open {} gh pr create in this thread",
        auto_text()
    ));
    harness.get_by_label("o/r#7 · Open · manual");
    capture(&mut harness, "pr-auto-hover");
}

fn auto_row(label: &str) -> widgets::HoverRow {
    widgets::HoverRow {
        label: label.into(),
        state: "Open".into(),
        origin: "auto",
        auto: true,
    }
}

fn hovered_badge(rows: Vec<widgets::HoverRow>, more: u32, width: f32) -> Harness<'static> {
    let badge = widgets::PullRequestBadge {
        number: 8,
        glyph: PrGlyph::Unknown,
        more,
    };
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(width, 300.0))
        .build_ui(move |ui| {
            crate::theme::install(ui.ctx());
            widgets::pull_request_badge(ui, badge, &rows);
        });
    harness.run_steps(2);
    harness.get_by_label_contains("Pull request #8").hover();
    harness.run_steps(4);
    harness
}

// Given: an automatic row whose repository name is long, in a narrow window / When: hovered
// Then: the row wraps, so `auto` and where it came from stay inside the window
#[test]
fn a_long_automatic_row_wraps_and_keeps_auto_and_its_note_in_view() {
    let width = 260.0;
    let long = "some-organisation/a-very-long-repository-name-for-the-wrapping-check#8";
    let mut harness = hovered_badge(vec![auto_row(long), auto_row("o/r#7")], 1, width);
    capture(&mut harness, "pr-auto-hover-narrow");
    for part in [auto_text(), "gh pr create in this thread".to_owned()] {
        let node = harness
            .query_all_by_label_contains(&part)
            .next()
            .unwrap_or_else(|| panic!("{part} is drawn"));
        assert!(
            node.rect().right() <= width,
            "{part} ends at {}, past the window",
            node.rect().right()
        );
    }
}

// Given: a single link with an automatic row / When: hovered / Then: no list opens: the hover
// shows only the badge's own words, as before
#[test]
fn one_link_hovers_the_badge_words_and_no_list() {
    let harness = hovered_badge(vec![auto_row("o/r#8")], 0, 400.0);
    assert!(
        harness
            .query_by_label_contains("gh pr create in this thread")
            .is_none()
    );
    assert!(
        harness
            .query_all_by_label_contains("Pull request #8")
            .count()
            >= 2,
        "the badge and its hover"
    );
}

struct CardState {
    cache: crate::core_client::cache::Cache,
    requested: std::collections::BTreeSet<String>,
    effects: Vec<crate::core_client::shell::Effect>,
    shown: ThreadPullRequest,
}

fn tool_call(index: u64) -> workbench_protocol::views::CommittedMessage {
    serde_json::from_value(serde_json::json!({
        "thread": THREAD, "run": "r", "index": index.to_string(), "role": "tool",
        "content": {"type": "inline", "payload": {"text": "exit 0"}},
        "tool": {
            "tool_name": "shell", "call_id": format!("call-{index}"),
            "input_summary": "gh pr create", "status": "succeeded",
        },
    }))
    .unwrap()
}

/// The cards of two calls (`call-1`, `call-2`) of run `r`, drawn with `shown`'s chips.
fn cards_of(shown: ThreadPullRequest) -> Harness<'static, CardState> {
    use crate::core_client::transcript::{Scope, TranscriptView, transcript};
    let mut cache = crate::core_client::cache::Cache::default();
    cache
        .history
        .insert(THREAD.into(), vec![tool_call(1), tool_call(2)]);
    let state = CardState {
        cache,
        requested: Default::default(),
        effects: Vec::new(),
        shown,
    };
    let mut harness = Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(700.0, 600.0))
        .build_ui_state(
            |ui, state: &mut CardState| {
                crate::theme::install(ui.ctx());
                let thread = thread();
                let chips = PullRequestChips::of(&thread, &state.shown, true);
                transcript(
                    ui,
                    &mut state.requested,
                    TranscriptView {
                        cache: &state.cache,
                        scope: Scope::Thread(&thread),
                        base: None,
                        chips: chips.as_ref(),
                        branch: None,
                        find: None,
                        inline: None,
                    },
                    |_| {},
                    |_, _| {},
                    &mut state.effects,
                );
            },
            state,
        );
    harness.run_steps(4);
    harness
}

// Given: a link the core made from call-1, and a suggestion from call-2
// When: the cards are drawn and Unlink is pressed on call-1's card
// Then: call-1's card says Linked, `auto` and offers Unlink, call-2's keeps Link PR / Ignore,
//       and the press unlinks that link at the revision read
#[test]
fn a_card_shows_the_link_its_call_made_and_unlinks_only_that_one() {
    let mut shown = newest_made_by_the_core("r", "call-1");
    shown.candidates = vec![candidate(5, CandidateState::Presented, "r", "call-2")];
    let harness = cards_of(shown.clone());
    harness.get_by_label_contains("Linked o/r#8");
    harness.get_by_label(&auto_text());
    harness.get_by_label("Unlink o/r#8");
    harness.get_by_label("Link PR o/r#105");
    harness.get_by_label("Ignore");
    let mut harness = harness;
    capture(&mut harness, "pr-auto-card");
    harness.get_by_label("Unlink o/r#8").click();
    harness.run_steps(2);
    let effects = std::mem::take(&mut harness.state_mut().effects);
    let [crate::core_client::shell::Effect::PullRequestChip(action)] = &effects[..] else {
        panic!("one press on a card was expected");
    };
    let mut screen = loaded(shown);
    feature(&mut screen).enqueue_chip(action.clone());
    let sent = asked(&mut screen);
    let PullRequestsCommand::UnlinkPullRequest(unlink) = pr_command(&sent[0]) else {
        panic!("an unlink was expected");
    };
    assert_eq!(unlink.link_revision, Some(Revision(B)));
    assert_eq!(unlink.expected_revision, Revision(3));
}

// Given: the core no longer lists the link / Then: its card shows nothing of it
#[test]
fn a_card_of_a_link_the_core_no_longer_lists_shows_nothing() {
    let mut shown = newest_made_by_the_core("r", "call-1");
    shown.links.remove(0);
    shown.candidates = vec![candidate(5, CandidateState::Presented, "r", "call-2")];
    let harness = cards_of(shown);
    assert!(harness.query_by_label("Unlink o/r#8").is_none());
    harness.get_by_label("Link PR o/r#105");
}

/// Saves what is drawn when `EVORCH_GUI_CAPTURE_DIR` names a directory (for review).
fn capture<S>(harness: &mut Harness<'_, S>, name: &str) {
    if let Ok(dir) = std::env::var("EVORCH_GUI_CAPTURE_DIR") {
        let path = std::path::Path::new(&dir).join(format!("{name}.png"));
        harness.render().unwrap().save(path).unwrap();
    }
}
