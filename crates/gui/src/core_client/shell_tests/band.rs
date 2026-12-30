//! The Subagents tab as the default dock draws it: the list, the band of finished
//! subagents and the stacked transcripts of those that work, measured on the rectangles
//! the dock gives them, and what they ask the core for.
use super::*;
use crate::core_client::subagent_panes::layout::{LIST_MIN_HEIGHT, MIN_BODY_LINES, SPLIT_FRACTION};
use crate::panes::tab_attention::PaneAttention;
use crate::theme::tokens::SP_1;
use egui::{Event, MouseWheelUnit, Pos2, Rect, TextStyle, vec2};
use egui_kittest::kittest::Queryable;

const TAB: &str = "Subagents tab content";

pub(super) fn summary(id: &str, phase: &str) -> RunSummary {
    view(json!({
        "id": id, "thread": "thr-1", "parent_run": "run-1", "role": "worker",
        "phase": phase, "revision": "4",
    }))
}

pub(super) fn name_of(id: &str) -> String {
    format!("agent {}", id.trim_start_matches("run-1-"))
}

fn detail(id: &str, phase: &str) -> serde_json::Value {
    json!({"summary": serde_json::to_value(summary(id, phase)).unwrap(),
        "name": name_of(id), "lifecycle": "active", "source": "live",
        "child_count": 0, "revision": "4"})
}

/// A window of `size` on thr-1 whose root has the subagents `kids` (id, phase), listed and
/// known to the cache.
pub(super) fn window(size: egui::Vec2, kids: &[(&str, &str)]) -> Screen {
    window_with_outbox(size, 256, kids)
}

fn window_with_outbox(size: egui::Vec2, capacity: usize, kids: &[(&str, &str)]) -> Screen {
    let mut screen = bare_window(size, capacity, kids);
    screen.list_kids(kids);
    screen
}

/// [`window`] before anything is drawn or listed, for a test that answers the first requests
/// itself.
pub(super) fn bare_window(size: egui::Vec2, capacity: usize, kids: &[(&str, &str)]) -> Screen {
    let local = super::super::local::LocalPanes::new(
        Arc::new(crate::diff::FixtureDiffSource::empty()),
        None,
    );
    screen_from_outbox(size, local, capacity, |shared| {
        for (id, phase) in kids {
            shared.cache.runs.insert((*id).into(), summary(id, phase));
        }
    })
}

impl Screen {
    /// Settles the window while the core lists `kids` as run-1's subagents.
    pub(super) fn list_kids(&mut self, kids: &[(&str, &str)]) -> Vec<Action> {
        let details: Vec<_> = kids.iter().map(|(id, phase)| detail(id, phase)).collect();
        self.settle_runs_with(&details)
    }

    pub(super) fn rect(&self, label: &str) -> Rect {
        self.harness.get_by_label(label).rect()
    }

    pub(super) fn body_font_size(&self) -> f32 {
        self.harness.ctx.global_style().text_styles[&TextStyle::Body].size
    }
}

pub(super) fn band_label(count: usize, unread: usize) -> String {
    match unread {
        0 => format!("Finished: {count}"),
        unread => format!("Finished: {count}, {unread} unread"),
    }
}

pub(super) fn transcript(id: &str) -> String {
    format!("Transcript of {}", name_of(id))
}

pub(super) const KIDS: [(&str, &str); 4] = [
    ("run-1-a", "running"),
    ("run-1-b", "waiting_for_user"),
    ("run-1-c", "running"),
    ("run-1-d", "done"),
];

// Given: the default dock at 1152×768 and at 1440×900, with three subagents running and one
//        done
// When: the Subagents tab is drawn
// Then: the first card of the list, the band and the first stacked pane's text follow from
//       the top without overlapping, the list keeps its least height, and the first pane's
//       text shows at least four lines of the body font inside the tab
#[test]
fn the_list_the_band_and_the_first_pane_keep_their_least_in_the_default_dock() {
    // Narrower than about 1040 the top right's tab bar scrolls and takes a row of its height;
    // that width has its own test below.
    for size in [vec2(1152.0, 768.0), vec2(1440.0, 900.0)] {
        let screen = window(size, &KIDS);
        let tab = screen.rect(TAB);
        let band = screen.rect(&band_label(1, 1));
        let card = screen
            .harness
            .get_all_by_label("Open pane")
            .next()
            .expect("a card of the list")
            .rect();
        let text = screen.rect(&transcript("run-1-a"));
        let shown = text.intersect(tab);

        assert!(
            band.top() - tab.top() >= LIST_MIN_HEIGHT - 2.0,
            "{size:?}: the list is {} tall",
            band.top() - tab.top()
        );
        let list = Rect::from_min_max(tab.min, Pos2::new(tab.right(), band.top() - SP_1));
        assert!(
            card.intersect(list).height() >= card.height() / 2.0,
            "{size:?}: card {card:?}, list {list:?}"
        );
        assert!(
            band.bottom() <= text.top() + 1.0,
            "{size:?}: {band:?} {text:?}"
        );
        let lines = MIN_BODY_LINES as f32 * screen.body_font_size();
        assert!(
            shown.height() >= lines,
            "{size:?}: {} of the first pane's text show, {lines} needed",
            shown.height()
        );
        let second = screen.rect(&transcript("run-1-b"));
        assert!(
            text.bottom() <= second.top() + 1.0,
            "{size:?}: panes overlap"
        );
    }
}

// Given: the default dock at 1024×768, where the four tabs of the right-hand top leaf are wider
//        than their column, with subagents running
// When: the tab bar is scrolled and each of the four tabs is pressed
// Then: each comes to the front, and the Agents tab still shows the band and the first pane's
//       text beside the conversation's composer
#[test]
fn a_narrow_default_dock_still_reaches_every_tab_of_the_top_right() {
    let mut screen = window(vec2(1024.0, 768.0), &KIDS);
    let agents = CoreTab::Feature(FeatureId::Execution);
    for (name, tab, scroll) in [
        ("Working note tab", CoreTab::WorkingNote, -10_000.0),
        ("Shell jobs tab", CoreTab::ShellJobs, -10_000.0),
        ("Decisions tab", CoreTab::Decisions, 0.0),
        ("Agents tab", agents, 0.0),
    ] {
        let dock = &mut screen.harness.state_mut().dock;
        let path = dock.find_tab(&agents).unwrap().node_path();
        dock.leaf_mut(path).unwrap().scroll = scroll;
        screen.harness.run_steps(3);
        screen.harness.get_by_label(name).click();
        screen.harness.run_steps(4);
        assert_eq!(screen.front_of_leaf(tab), tab, "{name}");
    }
    let tab = screen.rect(TAB);
    let band = screen.rect(&band_label(1, 1));
    let text = screen.rect(&transcript("run-1-a"));
    assert!(band.bottom() <= text.top() + 1.0, "{band:?} {text:?}");
    let lines = MIN_BODY_LINES as f32 * screen.body_font_size();
    assert!(text.intersect(tab).height() >= lines, "{text:?} in {tab:?}");
    screen.harness.get_by_label("Message");
}

// Given: three subagents running in the 1024×768 dock, more than the column shows at once
// When: the column is scrolled with the wheel, and a card's Open pane is pressed
// Then: the last pane comes into view while the list and the band stay where they were, no
//       tab is added to the dock until Open pane opens exactly one
#[test]
fn the_column_scrolls_while_the_list_stays_and_open_pane_still_opens_a_tab() {
    let mut screen = window(vec2(1024.0, 768.0), &KIDS);
    let band = screen.rect(&band_label(1, 1));
    let last = transcript("run-1-c");
    assert!(
        screen.harness.query_by_label(&last).is_none(),
        "the pane out of view is not drawn"
    );
    assert!(screen.run_tabs().is_empty());

    let at = screen.rect(&transcript("run-1-a")).center();
    screen.harness.hover_at(at);
    screen.harness.event(Event::MouseWheel {
        unit: MouseWheelUnit::Point,
        delta: vec2(0.0, -2000.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: Default::default(),
    });
    screen.harness.run_steps(30);
    let after = screen.rect(&last);
    assert!(
        screen.rect(TAB).bottom() >= after.bottom() - 1.0,
        "the last pane is in view: {after:?}"
    );
    assert_eq!(screen.rect(&band_label(1, 1)), band);
    assert!(screen.run_tabs().is_empty());

    screen
        .harness
        .get_all_by_label("Open pane")
        .next()
        .unwrap()
        .click();
    screen.settle_runs();
    assert_eq!(screen.run_tabs().len(), 1);
}

// Given: the 1440×900 dock with a pane running, the border at its start (40% of the tab)
// When: the border is dragged down a long way, then up a long way
// Then: the list follows the pointer and the column gives way, the list never gets less
//       than its least, and the first pane's text keeps its four lines at the lowest border
#[test]
fn the_border_between_the_list_and_the_column_is_dragged_within_its_limits() {
    let mut screen = window(vec2(1440.0, 900.0), &KIDS);
    let tab = screen.rect(TAB);
    let line = MIN_BODY_LINES as f32 * screen.body_font_size();
    let band_top = |screen: &Screen| screen.rect(&band_label(1, 1)).top();
    let start = band_top(&screen);
    let x = tab.center().x;
    let border = |top: f32| Pos2::new(x, top - SP_1 - 1.0);

    let drag = |screen: &mut Screen, from: f32, by: f32| {
        screen.harness.hover_at(border(from));
        screen.harness.run_steps(2);
        screen.harness.drag_at(border(from));
        screen.harness.run_steps(2);
        screen.harness.hover_at(border(from) + vec2(0.0, by));
        screen.harness.run_steps(2);
        screen.harness.drop_at(border(from) + vec2(0.0, by));
        screen.harness.run_steps(3);
    };

    drag(&mut screen, start, 30.0);
    let down = band_top(&screen);
    assert!(
        (down - start - 30.0).abs() <= 3.0,
        "the border went from {start} to {down}"
    );
    let text_down = screen.rect(&transcript("run-1-a")).intersect(tab).height();

    drag(&mut screen, down, 2000.0);
    let lowest = band_top(&screen);
    assert!(lowest > down);
    let text = screen.rect(&transcript("run-1-a")).intersect(tab);
    assert!(
        text.height() >= line,
        "{} of text at the lowest border",
        text.height()
    );
    assert!(
        text.height() <= text_down + 1.0,
        "the column did not shrink"
    );

    drag(&mut screen, lowest, -2000.0);
    let highest = band_top(&screen);
    assert!(highest < start);
    assert!(
        highest - tab.top() >= LIST_MIN_HEIGHT - 2.0,
        "the list shrank to {}",
        highest - tab.top()
    );
    let top_text = screen.rect(&transcript("run-1-a")).intersect(tab);
    assert!(
        top_text.height() >= line,
        "{} of text at the highest border",
        top_text.height()
    );
}

// Given: a thread whose subagents are all finished and whose band is closed
// When: the window is drawn, and then a subagent starts
// Then: first the list takes the tab but for the band's row; once a pane runs, the tab
//       splits with the list at its default share of the tab
#[test]
fn the_list_keeps_the_tab_without_a_pane_and_splits_when_one_runs() {
    let finished = [("run-1-a", "done"), ("run-1-b", "failed")];
    let mut screen = window(vec2(1440.0, 900.0), &finished);
    let tab = screen.rect(TAB);
    let band = screen.rect(&band_label(2, 2));
    assert!(
        tab.bottom() - band.bottom() <= 3.0 * SP_1,
        "the band is not the tab's last row: {band:?} in {tab:?}"
    );
    assert!(band.top() - tab.top() > tab.height() * 0.7);

    let kids = [finished[0], finished[1], ("run-1-c", "running")];
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .insert("run-1-c".into(), summary("run-1-c", "running"));
    screen.list_kids(&kids);
    let band = screen.rect(&band_label(2, 2));
    let list = band.top() - SP_1 - tab.top();
    let filter = screen.rect("Agents scope: All").height();
    assert!(
        list >= tab.height() * SPLIT_FRACTION + filter - 3.0
            && list <= tab.height() * SPLIT_FRACTION + 3.0 * filter,
        "the list is {list} of {}",
        tab.height()
    );
}

fn focus_window(screen: &mut Screen) {
    screen
        .harness
        .input_mut()
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .focused = Some(true);
    screen.harness.run_steps(3);
}

pub(super) fn candidate_name(
    id: &str,
    phase: crate::theme::tokens::ThreadRunPhase,
    unread: bool,
) -> String {
    let unread = if unread { ", unread" } else { "" };
    format!(
        "{}, {}{unread}",
        name_of(id),
        crate::theme::tokens::phase_hint(phase)
    )
}

impl Screen {
    /// Answers every first page the client asked for with `items`, as the connection does
    /// once the core has answered; returns how many were asked for.
    fn answer_first_pages(
        &mut self,
        kids: &[(&str, &str)],
        items: &dyn Fn(&str) -> Vec<CommittedMessage>,
    ) -> usize {
        let mut answered = 0;
        for _ in 0..8 {
            let sent = self.list_kids(kids);
            let mut more = false;
            for action in sent {
                let Action::History(_, Some((run, generation)), false) = action else {
                    continue;
                };
                more = true;
                let mut shared = self.shared.lock().unwrap();
                if shared.cache.run_is_current(run.as_str(), generation) {
                    let page = Page {
                        items: items(run.as_str()),
                        next_cursor: None,
                        snapshot_revision: Revision(1),
                    };
                    shared.cache.run_history_page(run.as_str(), page, false);
                    answered += 1;
                }
            }
            if !more {
                break;
            }
        }
        answered
    }
}

fn unfocus_window(screen: &mut Screen) {
    screen
        .harness
        .input_mut()
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .focused = Some(false);
    screen.harness.run_steps(3);
}

fn pick(screen: &mut Screen, count: usize, unread: usize, id: &str, phase: ThreadRunPhase) {
    screen
        .harness
        .get_by_label(&band_label(count, unread))
        .click();
    screen.harness.run_steps(3);
    let name = candidate_name(id, phase, true);
    screen.harness.get_by_label(&name).click();
    screen.harness.run_steps(4);
}

use crate::theme::tokens::ThreadRunPhase;

// Given: a band of a done, a failed and a cancelled subagent, all unread, the window focused
// When: the dropdown is opened and left, then candidates are picked while their histories
//       are still on their way
// Then: opening it clears nothing and each name says how it ended and that it is unread; a
//       pick is read as soon as its pane is shown, answered or not, and how it ended stays
#[test]
fn a_candidate_is_read_when_its_pane_is_shown_whether_or_not_its_history_is_in() {
    let kids = [
        ("run-1-a", "done"),
        ("run-1-b", "failed"),
        ("run-1-c", "cancelled"),
    ];
    let mut screen = window(vec2(1440.0, 900.0), &kids);
    focus_window(&mut screen);
    screen.harness.get_by_label(&band_label(3, 3)).click();
    screen.harness.run_steps(3);
    for (id, phase) in [
        ("run-1-a", ThreadRunPhase::Done),
        ("run-1-b", ThreadRunPhase::Error),
        ("run-1-c", ThreadRunPhase::Stopped),
    ] {
        screen
            .harness
            .get_by_label(&candidate_name(id, phase, true));
    }
    screen.harness.key_press(egui::Key::Escape);
    screen.harness.run_steps(3);
    screen.harness.get_by_label(&band_label(3, 3));

    pick(&mut screen, 3, 3, "run-1-b", ThreadRunPhase::Error);
    screen.harness.get_by_label(&transcript("run-1-b"));
    screen.harness.get_by_label(&band_label(3, 2));
    pick(&mut screen, 3, 2, "run-1-c", ThreadRunPhase::Stopped);
    screen.harness.get_by_label(&band_label(3, 1));
    screen.harness.get_by_label(&band_label(3, 1)).click();
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label(&candidate_name("run-1-b", ThreadRunPhase::Error, false));
}

// Given: a band of two unread finished subagents, the window not focused
// When: one is picked, and then the window gains the focus
// Then: nothing is read while the window is not focused; the focus reads the shown one
#[test]
fn an_unfocused_window_reads_nothing_until_it_is_focused() {
    let kids = [("run-1-a", "done"), ("run-1-b", "failed")];
    let mut screen = window(vec2(1440.0, 900.0), &kids);
    unfocus_window(&mut screen);
    pick(&mut screen, 2, 2, "run-1-b", ThreadRunPhase::Error);
    screen.harness.get_by_label(&transcript("run-1-b"));
    screen.harness.get_by_label(&band_label(2, 2));
    focus_window(&mut screen);
    screen.harness.get_by_label(&band_label(2, 1));
}

// Given: a Subagents tab so short that an opened text lies below the view, the window focused
// When: a finished subagent is picked, then the part under the band is scrolled to its text
// Then: out of the view its text is not shown and nothing is read; once it is in view, it is
#[test]
fn a_text_below_the_view_is_not_read_until_it_comes_into_view() {
    let kids = [("run-1-a", "running"), ("run-1-c", "done")];
    let mut screen = window(vec2(1440.0, 500.0), &kids);
    focus_window(&mut screen);
    let tab = screen.rect(TAB);
    pick(&mut screen, 1, 1, "run-1-c", ThreadRunPhase::Done);
    let text = screen.rect(&transcript("run-1-c"));
    assert!(
        text.top() >= tab.bottom(),
        "the text {text:?} is in view in {tab:?}"
    );
    screen.harness.get_by_label(&band_label(1, 1));

    let band = screen.rect(&band_label(1, 1));
    let at = Pos2::new(tab.center().x, band.bottom() + 8.0);
    for _ in 0..60 {
        if screen.rect(&transcript("run-1-c")).top() < tab.bottom() {
            break;
        }
        wheel(&screen, at, -30.0);
        screen.harness.run_steps(4);
    }
    screen.harness.run_steps(3);
    screen.harness.get_by_label(&band_label(1, 0));
}

// Given: a finished subagent opened as a tab with Open pane, behind the Subagents tab
// When: it is read in the band, then its tab is brought forward; and in another window, the
//       tab is in front and the window is focused
// Then: reading in the band leaves the tab's own mark; showing the tab reads its own mark
//       and the band's of the same run
#[test]
fn a_run_tab_and_the_band_read_each_other_only_one_way() {
    use crate::core_client::features::FeatureId;
    use crate::core_client::shell::{self, CoreTab};
    let kids = [("run-1-a", "failed")];
    let mut screen = window(vec2(1440.0, 900.0), &kids);
    unfocus_window(&mut screen);
    screen
        .harness
        .get_all_by_label("Open pane")
        .next()
        .unwrap()
        .click();
    screen.settle_runs();
    let [tab] = screen.run_tabs()[..] else {
        panic!("one run tab was expected");
    };
    let own = |screen: &Screen| screen.harness.state().attention.of(tab);
    shell::focus(
        &mut screen.harness.state_mut().dock,
        CoreTab::Feature(FeatureId::Execution),
    );
    screen.harness.run_steps(3);
    focus_window(&mut screen);
    screen.harness.get_by_label(&band_label(1, 1));
    assert_ne!(own(&screen), PaneAttention::None);

    pick(&mut screen, 1, 1, "run-1-a", ThreadRunPhase::Error);
    screen.harness.get_by_label(&band_label(1, 0));
    assert_ne!(
        own(&screen),
        PaneAttention::None,
        "the tab's own mark stays"
    );

    let mut other = window(vec2(1440.0, 900.0), &kids);
    unfocus_window(&mut other);
    other
        .harness
        .get_all_by_label("Open pane")
        .next()
        .unwrap()
        .click();
    other.settle_runs();
    let unread = |screen: &Screen| {
        screen
            .harness
            .state()
            .attention
            .finished("run-1-a")
            .map(|(_, unread)| unread)
    };
    assert_eq!(
        unread(&other),
        Some(true),
        "the tab shown unfocused reads nothing"
    );
    focus_window(&mut other);
    assert_eq!(
        unread(&other),
        Some(false),
        "the tab shown reads the band's mark too"
    );
}

fn crowd(count: usize) -> Vec<(String, &'static str)> {
    (0..count)
        .map(|index| (format!("run-1-{index:03}"), "running"))
        .collect()
}

fn body_of(run: &str) -> String {
    format!("body-{run}")
}

/// A run's first page: one reply held back as a body, which only a read of it fetches.
fn page_of_one_body(run: &str) -> Page<CommittedMessage> {
    Page {
        items: vec![view(json!({
            "thread": "thr-1", "run": run, "index": "0", "role": "assistant",
            "content": {"type": "body",
                "payload": {"body_id": body_of(run), "total_bytes": "20000"}},
        }))],
        next_cursor: None,
        snapshot_revision: Revision(1),
    }
}

/// What the client asked of the core while a window drew, as the connection would answer
/// the runs' first pages.
#[derive(Default)]
struct Asked {
    first_pages: std::collections::BTreeSet<String>,
    other_histories: usize,
    bodies: std::collections::BTreeSet<String>,
}

impl Screen {
    /// Draws and answers every first page of a run until the client asks for nothing
    /// more, recording what it asked.
    fn pump(&mut self, kids: &[(&str, &str)], asked: &mut Asked) {
        for _ in 0..64 {
            let sent = self.list_kids(kids);
            let mut more = false;
            for action in sent {
                match action {
                    Action::History(_, Some((run, generation)), false) => {
                        more = true;
                        asked.first_pages.insert(run.as_str().to_owned());
                        let mut shared = self.shared.lock().unwrap();
                        if shared.cache.run_is_current(run.as_str(), generation) {
                            let page = page_of_one_body(run.as_str());
                            shared.cache.run_history_page(run.as_str(), page, false);
                        }
                    }
                    Action::History(..) => asked.other_histories += 1,
                    Action::Body(body) => {
                        more = true;
                        asked.bodies.insert(body.to_string());
                    }
                    _ => {}
                }
            }
            if !more {
                return;
            }
        }
        panic!("the client kept asking");
    }
}

// Given: a window opened on DEFAULT_PAGE_SIZE + 1 running subagents, each with a reply held
//        back as a body over 16 KiB, over a client queue of 64
// When: every run's first page is answered
// Then: (a) all of them are read and the queue never fills; (b) a body is asked for only
//       by a pane in view; (c) a pane scrolled into view shows its text from the history
//       already kept, asking for its body alone and for no further page
#[test]
fn only_the_panes_in_view_ask_for_bodies_and_scrolling_in_reads_no_more_history() {
    let count = workbench_protocol::limits::DEFAULT_PAGE_SIZE as usize + 1;
    let crowd = crowd(count);
    let kids: Vec<(&str, &str)> = crowd
        .iter()
        .map(|(id, phase)| (id.as_str(), *phase))
        .collect();
    let mut screen = bare_window(vec2(1440.0, 900.0), 64, &kids);
    let mut asked = Asked::default();
    screen.pump(&kids, &mut asked);

    assert_eq!(
        asked.first_pages.len(),
        count,
        "every run's history is read"
    );
    assert_ne!(
        screen.shared.lock().unwrap().status,
        crate::core_client::QUEUE_FULL,
        "a request was refused"
    );
    let drawn: Vec<&str> = kids
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| screen.harness.query_by_label(&transcript(id)).is_some())
        .collect();
    assert!(
        !drawn.is_empty() && drawn.len() < count,
        "{} drawn",
        drawn.len()
    );
    let wanted: std::collections::BTreeSet<_> = drawn.iter().map(|id| body_of(id)).collect();
    assert_eq!(
        asked.bodies, wanted,
        "bodies of panes out of view were asked"
    );

    let (last, _) = kids[count - 1];
    let at = screen.rect(&transcript(kids[0].0)).center();
    screen.harness.hover_at(at);
    for _ in 0..64 {
        if screen.harness.query_by_label(&transcript(last)).is_some() {
            break;
        }
        screen.harness.event(Event::MouseWheel {
            unit: MouseWheelUnit::Point,
            delta: vec2(0.0, -4000.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Default::default(),
        });
        screen.harness.run_steps(4);
    }
    screen.harness.get_by_label(&transcript(last));
    let mut scrolled = Asked::default();
    screen.pump(&kids, &mut scrolled);
    assert!(
        scrolled.first_pages.is_empty(),
        "{:?}",
        scrolled.first_pages
    );
    assert_eq!(scrolled.other_histories, 0);
    assert!(scrolled.bodies.contains(&body_of(last)));

    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .body_read(&body_of(last), "the last pane's reply".into());
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label_contains("the last pane's reply");
}

fn wheel(screen: &Screen, at: Pos2, by: f32) {
    screen.harness.hover_at(at);
    screen.harness.event(Event::MouseWheel {
        unit: MouseWheelUnit::Point,
        delta: vec2(0.0, by),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: Default::default(),
    });
}

// Given: a Subagents tab about 200 points tall, two subagents running and a finished one
//        whose text is opened from the band
// When: the part under the band is scrolled down and back up
// Then: the list and the band do not move, and the scrolling brings the opened text and
//       each running pane's text in view with its four lines, in that order
#[test]
fn a_short_tab_scrolls_to_the_open_text_and_to_every_pane() {
    use crate::theme::tokens::ThreadRunPhase;
    let kids = [
        ("run-1-a", "running"),
        ("run-1-b", "running"),
        ("run-1-c", "done"),
    ];
    let mut screen = window(vec2(1440.0, 550.0), &kids);
    let tab = screen.rect(TAB);
    assert!(
        (180.0..=230.0).contains(&tab.height()),
        "the tab is {} tall",
        tab.height()
    );
    screen.harness.get_by_label(&band_label(1, 1)).click();
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label(&candidate_name("run-1-c", ThreadRunPhase::Done, true))
        .click();
    screen.answer_first_pages(&kids, &|_| Vec::new());
    screen.harness.run_steps(3);

    let band = screen.rect(&band_label(1, 1));
    assert!(band.top() - tab.top() >= LIST_MIN_HEIGHT - 2.0);
    let lines = MIN_BODY_LINES as f32 * screen.body_font_size();
    let in_reach = |screen: &Screen, id: &str| {
        screen
            .harness
            .query_by_label(&transcript(id))
            .is_some_and(|node| node.rect().intersect(tab).height() >= lines)
    };
    let at = Pos2::new(tab.center().x, band.bottom() + 12.0);
    let start = screen.rect(&transcript("run-1-c")).top();
    for id in ["run-1-c", "run-1-a", "run-1-b"] {
        for _ in 0..60 {
            if in_reach(&screen, id) {
                break;
            }
            wheel(&screen, at, -30.0);
            screen.harness.run_steps(4);
        }
        assert!(in_reach(&screen, id), "{id}'s four lines were not reached");
        assert_eq!(screen.rect(&band_label(1, 1)), band, "the band stayed");
    }
    let text_at_start = |screen: &Screen| {
        screen
            .harness
            .query_by_label(&transcript("run-1-c"))
            .is_some_and(|node| (node.rect().top() - start).abs() <= 1.0)
    };
    for _ in 0..60 {
        if text_at_start(&screen) {
            break;
        }
        wheel(&screen, at, 30.0);
        screen.harness.run_steps(4);
    }
    assert!(text_at_start(&screen), "the opened text is back in place");
}

fn card_tops(screen: &Screen) -> Vec<f32> {
    let mut tops: Vec<f32> = screen
        .harness
        .get_all_by_label("Open pane")
        .map(|node| node.rect().top())
        .collect();
    tops.sort_by(f32::total_cmp);
    tops
}

// Given: a list of twelve finished subagents scrolled down, the band closed
// When: a subagent starts (the tab splits), the band's text is opened and closed, and the
//       subagent ends again
// Then: the list is read at the same place after each change
#[test]
fn the_list_keeps_its_scroll_position_when_the_tab_splits_and_joins() {
    use crate::theme::tokens::ThreadRunPhase;
    let mut kids: Vec<(String, &str)> = (0..12)
        .map(|index| (format!("run-1-{index:03}"), "done"))
        .collect();
    let pairs = |kids: &[(String, &'static str)]| -> Vec<(String, &'static str)> { kids.to_vec() };
    let mut screen = {
        let borrowed: Vec<(&str, &str)> = kids
            .iter()
            .map(|(id, phase)| (id.as_str(), *phase))
            .collect();
        window(vec2(1440.0, 900.0), &borrowed)
    };
    let tab = screen.rect(TAB);
    wheel(&screen, Pos2::new(tab.center().x, tab.top() + 40.0), -150.0);
    screen.harness.run_steps(6);
    let before = card_tops(&screen);
    assert!(before[0] < tab.top(), "the list is scrolled: {before:?}");

    let relist = |screen: &mut Screen, kids: &[(String, &str)]| {
        for (id, phase) in kids {
            screen
                .shared
                .lock()
                .unwrap()
                .cache
                .runs
                .insert(id.as_str().into(), summary(id, phase));
        }
        let borrowed: Vec<(&str, &str)> = kids
            .iter()
            .map(|(id, phase)| (id.as_str(), *phase))
            .collect();
        screen.list_kids(&borrowed);
        screen.harness.run_steps(4);
    };
    kids.push(("run-1-100".to_owned(), "running"));
    relist(&mut screen, &pairs(&kids));
    assert_eq!(card_tops(&screen), before, "the tab split");

    screen.harness.get_by_label(&band_label(12, 12)).click();
    screen.harness.run_steps(3);
    let newest = candidate_name("run-1-011", ThreadRunPhase::Done, true);
    screen.harness.get_by_label(&newest).click();
    screen.harness.run_steps(4);
    assert_eq!(card_tops(&screen), before, "a text was opened");

    screen.harness.get_by_label(&band_label(12, 12)).click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label(&newest).click();
    screen.harness.run_steps(4);
    assert_eq!(card_tops(&screen), before, "the text was closed");

    kids.pop();
    kids.push(("run-1-100".to_owned(), "done"));
    relist(&mut screen, &pairs(&kids));
    let band = screen.rect(&band_label(13, 13));
    assert!(
        tab.bottom() - band.bottom() <= 3.0 * SP_1,
        "the tab is still split: {band:?} in {tab:?}"
    );
    assert_eq!(card_tops(&screen), before, "the tab joined");
}
