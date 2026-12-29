//! The sidebar's lane list of a thread: open at a page of five by default, newest first with
//! the closed lanes after the others, five more per "See more" and five fewer per "Less".
use super::*;
use workbench_protocol::namespaces::{LanesQuery, lanes::ListLanes};

use crate::core_client::features::workspace::NarrowLine;
use crate::core_client::web_shell::{Route, WebShell};

/// Lanes thr-1 has besides thr-4, "Lane 1" to "Lane 7", each newer than the one before and
/// all newer than thr-4. Lanes 4 to 7 are closed.
const NEW_LANES: [(&str, u64, bool); 7] = [
    ("Lane 1", 1_793_800_001_000, false),
    ("Lane 2", 1_793_800_002_000, false),
    ("Lane 3", 1_793_800_003_000, false),
    ("Lane 4", 1_793_800_004_000, true),
    ("Lane 5", 1_793_800_005_000, true),
    ("Lane 6", 1_793_800_006_000, true),
    ("Lane 7", 1_793_800_007_000, true),
];

fn thread_id(title: &str) -> String {
    format!("thr-{}", title.to_lowercase().replace(' ', "-"))
}

fn lane_row(title: &str) -> String {
    format!("↳ {title}")
}

/// Adds `NEW_LANES` to the threads, as lanes of thr-1.
fn add_new_lanes(shared: &mut Shared) {
    for (title, updated, _) in NEW_LANES {
        let id = thread_id(title);
        let thread: ThreadSummary = view(json!({
            "id": id, "project": "proj-1", "title": title, "state": "idle",
            "lead_thread": "thr-1", "revision": "3", "updated_at": updated.to_string(),
        }));
        shared.cache.threads.insert(id, thread);
    }
}

/// The window with `NEW_LANES` under thr-1, whose lane list the person hid or not.
fn lanes_screen(hidden: bool) -> Screen {
    lanes_screen_sized(hidden, egui::vec2(1440.0, 900.0))
}

/// [`lanes_screen`] in a window of `size`; the sidebar is a quarter of its width.
fn lanes_screen_sized(hidden: bool, size: egui::Vec2) -> Screen {
    screen_from(
        size,
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            add_new_lanes(shared);
            if let Some(workspace) = shared.features.workspace_mut() {
                workspace.restore_closed_lanes(hidden.then(|| "thr-1".to_owned()));
            }
        },
    )
}

fn lane_summary(lane: &str, thread: &str, updated: u64, close: bool) -> serde_json::Value {
    lane_summary_of("thr-1", lane, thread, updated, close)
}

fn lane_summary_of(
    lead: &str,
    lane: &str,
    thread: &str,
    updated: u64,
    close: bool,
) -> serde_json::Value {
    let mut summary = json!({"lane_id": lane, "thread_id": thread, "lead_thread_id": lead,
        "policy": "attached", "management_revision": "5", "brief_revision": "2",
        "objective_preview": "An objective", "generation": "1", "start": "started",
        "last_activity_at": updated.to_string(), "revision": "1"});
    if close {
        summary["current_close"] =
            json!({"close_id": format!("close-{lane}"), "kind": "lead_closed"});
    }
    summary
}

/// What `ListLanes` of thr-1 answers: thr-4's lane, open, and `NEW_LANES`.
fn listed_lanes() -> Vec<serde_json::Value> {
    let mut items = vec![lane_summary("lane-4", "thr-4", 1_793_799_110_000, false)];
    for (title, updated, closed) in NEW_LANES {
        let id = thread_id(title);
        items.push(lane_summary(&format!("lane-{id}"), &id, updated, closed));
    }
    items
}

impl Screen {
    /// Settles, answering the lane lookups the rows ask with `listed_lanes`; returns how many
    /// lanes queries were asked.
    fn settle_with_listed_lanes(&mut self) -> usize {
        self.settle_answering(|list| {
            let items = if list.lead_thread.as_str() == "thr-1" {
                listed_lanes()
            } else {
                Vec::new()
            };
            (items, None)
        })
        .len()
    }

    /// Settles, answering each lanes query with the items and the cursor of the next page
    /// `answer` gives for it; returns the queries asked.
    fn settle_answering(
        &mut self,
        mut answer: impl FnMut(&ListLanes) -> (Vec<serde_json::Value>, Option<&'static str>),
    ) -> Vec<ListLanes> {
        let mut asked = Vec::new();
        self.settle();
        loop {
            let held = HELD_LANE_QUERIES.take();
            if held.is_empty() {
                return asked;
            }
            for (tag, query) in held {
                let Query::Lanes(LanesQuery::ListLanes(list)) = query else {
                    panic!("only the lane list is asked for");
                };
                let (items, next) = answer(&list);
                let reply = view(json!({"type": "lanes", "payload": {"type": "lanes",
                    "payload": {"items": items, "next_cursor": next, "snapshot_revision": "1"}}}));
                let reply = FeatureReply::Query(Ok(reply));
                self.shared
                    .lock()
                    .unwrap()
                    .features
                    .reply(FeatureId::Lanes, tag, reply);
                asked.push(list);
            }
            self.settle();
        }
    }

    fn lane_titles(&self) -> Vec<String> {
        let mut shown: Vec<(f32, String)> = ["Auth regression tests"]
            .into_iter()
            .chain(NEW_LANES.iter().map(|(title, ..)| *title))
            .filter_map(|title| {
                let label = lane_row(title);
                let row = self.harness.query_by_label(&label)?;
                Some((row.rect().min.y, title.to_owned()))
            })
            .collect();
        shown.sort_by(|left, right| left.0.total_cmp(&right.0));
        shown.into_iter().map(|(_, title)| title).collect()
    }
}

// Given: thr-1 with eight lanes and nothing hidden
// When: the sidebar is drawn, then "See more" and "Less" are pressed
// Then: five lanes show at first with "See more (3)" and no "Less"; after "See more" all eight
//       with "Less"; "Less" goes back to five, and is then gone again
#[test]
fn less_takes_back_what_see_more_added() {
    let mut screen = lanes_screen(false);
    screen.settle_with_listed_lanes();
    assert_eq!(screen.lane_titles().len(), 5);
    assert!(screen.harness.query_by_label("Less").is_none());
    screen.harness.get_by_label("See more (3)").click();
    screen.harness.run_steps(2);
    screen.settle_with_listed_lanes();
    assert_eq!(screen.lane_titles().len(), 8);

    screen.harness.get_by_label("Less").click();
    screen.harness.run_steps(2);
    screen.settle_with_listed_lanes();
    assert_eq!(screen.lane_titles().len(), 5);
    screen.harness.get_by_label("See more (3)");
    assert!(screen.harness.query_by_label("Less").is_none());
}

// Given: thr-1 with eight lanes whose list was hidden before
// When: the sidebar is drawn, then "Show lanes" is pressed
// Then: the list stays hidden until then, the fork under thr-1 showing, and opens at five
#[test]
fn a_list_hidden_before_opens_again_at_a_page() {
    let mut screen = lanes_screen(true);
    screen.settle_with_listed_lanes();
    assert!(screen.lane_titles().is_empty());
    // The fork under it stays, the lanes are not what a fold hides.
    screen
        .harness
        .get_by_label("↳ Try a session-scoped redirect");
    screen.capture("lanes-hidden");

    screen.harness.get_by_label("Show lanes (8)").click();
    screen.harness.run_steps(2);
    screen.settle_with_listed_lanes();
    assert_eq!(screen.lane_titles().len(), 5);
    screen.harness.get_by_label("See more (3)");
}

// Given: thr-1 with eight lanes and a fork, its lane list open or hidden, in a window whose
//        sidebar is about 220px wide and in one whose sidebar is about 340px wide
// When: the sidebar is drawn
// Then: the lane controls are a row after the last lane and before the fork, and none of them
//       reaches past the sidebar's right edge
#[test]
fn the_lane_controls_sit_before_the_fork_and_inside_a_narrow_sidebar() {
    for width in [920.0, 1440.0] {
        let sidebar_right = width * crate::dock::MIN_SIDEBAR_FRACTION;
        for hidden in [false, true] {
            let mut screen = lanes_screen_sized(hidden, egui::vec2(width, 900.0));
            screen.settle_with_listed_lanes();
            let fork = screen
                .harness
                .get_by_label("↳ Try a session-scoped redirect")
                .rect();
            let controls: &[&str] = if hidden {
                &["Show lanes (8)"]
            } else {
                &["See more (3)"]
            };
            let last_lane = screen
                .lane_titles()
                .last()
                .map(|title| screen.harness.get_by_label(&lane_row(title)).rect());
            for label in controls {
                let control = screen.harness.get_by_label(label).rect();
                assert!(
                    control.max.y <= fork.min.y,
                    "{label} at {width}: after the fork"
                );
                assert!(
                    last_lane.is_none_or(|lane| lane.max.y <= control.min.y),
                    "{label} at {width}: above the last lane"
                );
                assert!(
                    control.max.x <= sidebar_right,
                    "{label} at {width}: past the sidebar"
                );
            }
            screen.capture(&format!(
                "lane-controls-{width}-{}",
                if hidden { "hidden" } else { "open" }
            ));
        }
    }
}

// Given: thr-1 with eight lanes whose list the person hid before
// When: the sidebar is drawn
// Then: no lane row shows and no lane is looked up
#[test]
fn a_hidden_lane_list_looks_up_no_lane() {
    let mut screen = lanes_screen(true);
    assert_eq!(screen.settle_with_listed_lanes(), 0);
    assert!(screen.lane_titles().is_empty());
    screen.harness.get_by_label("Show lanes (8)");
}

// Given: thr-1 with four open lanes (thr-4, Lane 1 to 3) and four closed ones (Lane 4 to 7),
//        every closed lane newer than every open one, and its lane list not hidden
// When: the lanes are read, then "See more" is pressed
// Then: the open lanes are listed newest first and the closed ones after them, newest first;
//       five rows show, the closed ones going first, with "See more (3)"; "See more" shows the
//       rest, as it asks for five more
#[test]
fn lanes_run_newest_first_with_the_closed_ones_last_and_the_oldest_left_out() {
    let mut screen = lanes_screen(false);
    screen.settle_with_listed_lanes();
    assert_eq!(
        screen.lane_titles(),
        [
            "Lane 3",
            "Lane 2",
            "Lane 1",
            "Auth regression tests",
            "Lane 7"
        ]
    );
    screen.harness.get_by_label("See more (3)");
    screen.capture("lanes-open");

    screen.harness.get_by_label("See more (3)").click();
    screen.harness.run_steps(2);
    screen.settle_with_listed_lanes();
    assert_eq!(
        screen.lane_titles(),
        [
            "Lane 3",
            "Lane 2",
            "Lane 1",
            "Auth regression tests",
            "Lane 7",
            "Lane 6",
            "Lane 5",
            "Lane 4"
        ]
    );
    assert!(
        screen
            .harness
            .query_by_label_contains("See more (")
            .is_none()
    );
    assert_eq!(
        screen
            .harness
            .query_all_by_label_contains("Lane close:")
            .count(),
        4
    );
}

// Given: a live handoff lane of thr-1 and an archived one of the archived thr-5, as the core
//        projects them: no lead, their own family, the source as display parent
// When: the sidebar is drawn and its Archived section is opened
// Then: each is a child row of its source that still offers its own controls: Pin and Archive
//       on the live one, Restore on the archived one
#[test]
fn a_nested_handoff_lane_keeps_its_own_row_controls() {
    let mut screen = screen_patched(|shared| {
        for (id, title, source, archived) in [
            ("thr-handoff", "Handed off", "thr-1", false),
            ("thr-old-handoff", "Old handoff", "thr-5", true),
        ] {
            let thread: ThreadSummary = view(json!({
                "id": id, "project": "proj-1", "title": title, "state": "idle",
                "lane": true, "archived": archived,
                "tree": {"parent_thread": source, "lineage": "escalation", "family": id},
                "revision": "3", "updated_at": "1793799000000",
            }));
            shared.cache.threads.insert(id.into(), thread);
        }
    });
    screen.settle_with_listed_lanes();
    screen.harness.get_by_label_contains("Archived (").click();
    screen.harness.run_steps(2);
    screen.settle_with_listed_lanes();
    for (title, controls) in [
        ("↳ Handed off", &["☆", "Archive"][..]),
        ("↳ Old handoff", &["Restore"][..]),
    ] {
        let row = screen.harness.get_by_label(title).rect();
        for control in controls {
            assert!(
                screen
                    .harness
                    .query_all_by_label(control)
                    .any(|node| row.y_range().contains(node.rect().center().y)),
                "{control} on {title}"
            );
        }
    }
}

/// Adds a lane thread `id` titled `title` that hangs under `lead`.
fn add_lane(shared: &mut Shared, id: &str, title: &str, lead: &str, updated: u64) {
    let thread: ThreadSummary = view(json!({
        "id": id, "project": "proj-1", "title": title, "state": "idle",
        "archived": shared.cache.threads[lead].archived, "tree": {"family": lead},
        "lead_thread": lead, "revision": "3", "updated_at": updated.to_string(),
    }));
    shared.cache.threads.insert(id.into(), thread);
}

fn screen_patched(patch: impl FnOnce(&mut Shared)) -> Screen {
    screen_from(
        egui::vec2(1440.0, 1800.0),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        patch,
    )
}

/// What a lane can wait on the user for, and so what the thread above it says in a note.
#[derive(Clone, Copy, Debug)]
enum Ask {
    Approval,
    Question,
}

impl Ask {
    /// Makes `thread` wait for this.
    fn add_to(self, shared: &mut Shared, thread: &str) {
        match self {
            Ask::Approval => {
                let approval: ApprovalView = view(json!({
                    "id": "ap-9", "core_epoch": "7", "revision": "2", "thread": thread,
                    "run": "run-9", "tool_name": "shell", "summary": "cargo test",
                    "summary_truncated": false, "input_bytes": "10", "state": "pending",
                }));
                shared.cache.approvals.insert("ap-9".into(), approval);
            }
            Ask::Question => {
                let question: QuestionView = view(json!({
                    "id": "q-9",
                    "requester": {"run": "run-9", "thread": thread, "root_run": "run-9"},
                    "target": {"type": "user"},
                    "management_revision": "1", "routing_revision": "1", "blocking": true,
                    "group": {"id": "qgroup-9", "title": "Which branch should the lane use?", "index": 0, "size": 1},
                    "heading": "Branch",
                    "body": "Which branch should the lane use?",
                    "options": ["main", "next"],
                    "revision": "2", "sequence": "1",
                    "raised_by": {"actor": "agent", "agent_run_id": "run-9", "surface": "none"},
                }));
                shared.cache.questions.insert("q-9".into(), question);
            }
        }
    }

    /// The label of the note a thread's row has while a collapsed child waits for this.
    fn hidden_note(self) -> String {
        let note = match self {
            Ask::Approval => crate::panes::sidebar_widgets::APPROVAL_HIDDEN_NOTE,
            Ask::Question => crate::panes::sidebar_widgets::QUESTION_HIDDEN_NOTE,
        };
        format!("Thread attention: {note}")
    }
}

fn assert_label_is_on_thr_7_row(screen: &Screen, label: &str) {
    let title = screen.harness.get_by_label("Migrate the lane table").rect();
    let label = screen.harness.get_by_label(label).rect();
    assert!(
        title.top() < label.center().y && label.center().y < title.bottom(),
        "label is not on thr-7's row: title={title:?}, label={label:?}"
    );
}

// Given: thr-7, whose children are folded, with lane "Lane 1" and, under that lane, "Lane 2"
//        that waits for an approval, or for an answer; Lane 1's list is hidden
// When: the sidebar is drawn
// Then: neither lane shows, and thr-7's row still says an approval or an answer waits below it,
//       though it is on a lane the limit left out under a lane that is itself folded away
#[test]
fn a_folded_thread_still_shows_what_a_limited_lane_below_its_child_asks() {
    for ask in [Ask::Approval, Ask::Question] {
        a_folded_thread_shows_what_a_limited_lane_below_its_child_asks(ask);
    }
}

fn a_folded_thread_shows_what_a_limited_lane_below_its_child_asks(ask: Ask) {
    let mut screen = screen_patched(|shared| {
        add_lane(shared, "thr-lane-1", "Lane 1", "thr-7", 1_793_800_001_000);
        add_lane(
            shared,
            "thr-lane-2",
            "Lane 2",
            "thr-lane-1",
            1_793_800_002_000,
        );
        ask.add_to(shared, "thr-lane-2");
        let workspace = shared.features.workspace_mut().unwrap();
        workspace.restore_closed_lanes(["thr-lane-1".to_owned()]);
        workspace.restore_folded_threads(["thr-7".to_owned()]);
    });
    screen.settle_with_listed_lanes();
    assert!(screen.harness.query_by_label("↳ Lane 1").is_none());
    assert!(screen.harness.query_by_label("↳ Lane 2").is_none());
    assert_label_is_on_thr_7_row(&screen, &ask.hidden_note());
}

// Given: the archived thr-5 with seven lanes and the lane list the person hid
// When: the Archived section is opened, "Show lanes" is pressed, and "See more" after it
// Then: the section shows no lane at first; then the five newest lanes with "See more (2)",
//       then all seven; the Archived section follows the same lane list as the live threads
#[test]
fn the_archived_section_collapses_and_limits_its_lanes_too() {
    let mut screen = screen_patched(|shared| {
        for number in 1..=7 {
            let id = format!("thr-alane-{number}");
            let title = format!("Archived lane {number}");
            add_lane(
                shared,
                &id,
                &title,
                "thr-5",
                1_793_700_000_000 + number * 1000,
            );
        }
        shared
            .features
            .workspace_mut()
            .unwrap()
            .restore_closed_lanes(["thr-5".to_owned()]);
    });
    screen.settle_with_listed_lanes();
    screen.harness.get_by_label("Archived (8)").click();
    screen.harness.run_steps(2);
    screen.settle_with_listed_lanes();
    let shown = |screen: &Screen| -> Vec<u64> {
        let mut rows: Vec<(f32, u64)> = (1..=7)
            .filter_map(|number| {
                let label = format!("↳ Archived lane {number}");
                let row = screen.harness.query_by_label(&label)?;
                Some((row.rect().min.y, number))
            })
            .collect();
        rows.sort_by(|left, right| left.0.total_cmp(&right.0));
        rows.into_iter().map(|(_, number)| number).collect()
    };
    assert!(shown(&screen).is_empty());
    screen.harness.get_by_label("Show lanes (7)").click();
    screen.harness.run_steps(2);
    screen.settle_with_listed_lanes();
    assert_eq!(shown(&screen), [7, 6, 5, 4, 3]);
    screen.harness.get_by_label("See more (2)").click();
    screen.harness.run_steps(2);
    screen.settle_with_listed_lanes();
    assert_eq!(shown(&screen), [7, 6, 5, 4, 3, 2, 1]);
    screen.capture("archived-lanes");
}

// Given: thr-1 with lanes and a fork (thr-3) that has a child of its own, the fork folded, so the
//        last row of thr-1's subtree is a thread the fold hides
// When: the lane list of thr-1 is hidden, then not
// Then: the controls of the lane list are still drawn: "Show lanes (8)", then "See more (3)"
#[test]
fn lane_controls_stay_when_a_child_below_the_last_row_is_folded() {
    for open in [false, true] {
        let mut screen = screen_patched(|shared| {
            for (title, updated, _) in NEW_LANES {
                add_lane(shared, &thread_id(title), title, "thr-1", updated);
            }
            let sub: ThreadSummary = view(json!({
                "id": "thr-sub-1", "project": "proj-1", "title": "Sub thread", "state": "idle",
                "tree": {"parent_thread": "thr-3", "lineage": "fork", "family": "thr-1"},
                "revision": "3", "updated_at": "1793799000000",
            }));
            shared.cache.threads.insert("thr-sub-1".into(), sub);
            let workspace = shared.features.workspace_mut().unwrap();
            workspace.restore_closed_lanes((!open).then(|| "thr-1".to_owned()));
            workspace.restore_folded_threads(["thr-3".to_owned()]);
        });
        screen.settle_with_listed_lanes();
        screen.harness.get_by_label("Expand children of thr-3");
        assert!(screen.harness.query_by_label("↳ Sub thread").is_none());
        if open {
            screen.harness.get_by_label("See more (3)");
        } else {
            screen.harness.get_by_label("Show lanes (8)");
        }
    }
}

/// Adds `count` lanes "Other lane 1" to "Other lane {count}" under thr-7, each newer than the
/// one before.
fn add_other_lanes(shared: &mut Shared, count: u64) {
    for number in 1..=count {
        let id = format!("thr-olane-{number}");
        let title = format!("Other lane {number}");
        add_lane(
            shared,
            &id,
            &title,
            "thr-7",
            1_793_600_000_000 + number * 1000,
        );
    }
}

/// The numbers of the "Other lane" rows on screen, top to bottom.
fn other_lanes(screen: &Screen, count: u64) -> Vec<u64> {
    rows_in_order(screen, "Other lane", count)
}

fn rows_in_order(screen: &Screen, name: &str, count: u64) -> Vec<u64> {
    let mut rows: Vec<(f32, u64)> = (1..=count)
        .filter_map(|number| {
            let label = format!("↳ {name} {number}");
            let row = screen.harness.query_by_label(&label)?;
            Some((row.rect().min.y, number))
        })
        .collect();
    rows.sort_by(|left, right| left.0.total_cmp(&right.0));
    rows.into_iter().map(|(_, number)| number).collect()
}

/// A tall window with thr-1's eight lanes and `count` "Other lane"s under thr-7.
fn two_leads_screen(count: u64) -> Screen {
    screen_from(
        egui::vec2(1440.0, 1800.0),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            for (title, updated, _) in NEW_LANES {
                add_lane(shared, &thread_id(title), title, "thr-1", updated);
            }
            add_other_lanes(shared, count);
        },
    )
}

impl Screen {
    /// Settles, answering thr-7's lane lookups with its `shown` newest lanes and a cursor to
    /// the rest, as a core with more lanes than the page does, and the other leads' with
    /// nothing. Returns how many lookups asked for a page after the first: one more is asked
    /// only while a lane the answer did not list is still wanted.
    fn settle_paging_other_lanes(&mut self, count: u64, shown: u64) -> usize {
        let mut later_pages = 0;
        self.settle_answering(|list| {
            if list.lead_thread.as_str() != "thr-7" {
                return (Vec::new(), None);
            }
            if list.page.cursor.is_some() {
                later_pages += 1;
                return (Vec::new(), None);
            }
            let items = (count + 1 - shown..=count)
                .rev()
                .map(|number| {
                    let id = format!("thr-olane-{number}");
                    let updated = 1_793_600_000_000 + number * 1000;
                    lane_summary_of("thr-7", &format!("lane-{id}"), &id, updated, false)
                })
                .collect();
            (items, Some("next"))
        });
        later_pages
    }
}

// Given: thr-7 with twelve lanes and thr-1 with eight, nothing hidden, the core listing only the
//        lanes of the page the sidebar shows
// When: the sidebar is drawn, then thr-7's "See more" is pressed twice and "Less" twice
// Then: thr-7 shows its five newest lanes, then ten, then all twelve, the "See more" count going
//       7, 2 and away, then ten and five again; thr-1 stays at five throughout; no lane left out
//       is looked up, so the core is never asked for a page past the shown ones
#[test]
fn see_more_adds_five_lanes_to_that_thread_only_and_reads_no_lane_left_out() {
    let mut screen = two_leads_screen(12);
    assert_eq!(screen.settle_paging_other_lanes(12, 5), 0);
    assert_eq!(other_lanes(&screen, 12), [12, 11, 10, 9, 8]);
    assert_eq!(screen.lane_titles().len(), 5);
    screen.harness.get_by_label("See more (3)");
    screen.capture("lanes-five-of-twelve");

    screen.harness.get_by_label("See more (7)").click();
    screen.harness.run_steps(2);
    assert_eq!(screen.settle_paging_other_lanes(12, 10), 0);
    assert_eq!(other_lanes(&screen, 12), [12, 11, 10, 9, 8, 7, 6, 5, 4, 3]);
    assert_eq!(screen.lane_titles().len(), 5);
    screen.harness.get_by_label("See more (3)");

    screen.capture("lanes-ten-of-twelve");

    screen.harness.get_by_label("See more (2)").click();
    screen.harness.run_steps(2);
    assert_eq!(screen.settle_paging_other_lanes(12, 12), 0);
    assert_eq!(other_lanes(&screen, 12).len(), 12);
    assert_eq!(screen.lane_titles().len(), 5);
    assert_eq!(
        screen
            .harness
            .query_all_by_label_contains("See more (")
            .count(),
        1,
        "only thr-1 still has lanes left out"
    );
}

// Given: thr-7 with no lane, five, and six lanes
// When: the sidebar is drawn
// Then: with up to five it has no lane controls; with six it has "See more (1)", which shows
//       the sixth and leaves "Less", which leaves the sixth out again
#[test]
fn a_lane_list_of_up_to_a_page_needs_no_see_more() {
    for count in [0, 5, 6] {
        let mut screen = screen_patched(|shared| add_other_lanes(shared, count));
        screen.settle_with_listed_lanes();
        assert!(
            screen.harness.query_by_label("Less").is_none(),
            "{count} lanes"
        );
        let shown = other_lanes(&screen, 6);
        assert_eq!(shown.len() as u64, count.min(5), "{count} lanes");
        if count == 6 {
            screen.harness.get_by_label("See more (1)").click();
            screen.harness.run_steps(2);
            screen.settle_with_listed_lanes();
            assert_eq!(other_lanes(&screen, 6), [6, 5, 4, 3, 2, 1]);
            assert!(
                screen
                    .harness
                    .query_by_label_contains("See more (")
                    .is_none()
            );
            screen.harness.get_by_label("Less").click();
            screen.harness.run_steps(2);
            screen.settle_with_listed_lanes();
            assert_eq!(other_lanes(&screen, 6), [6, 5, 4, 3, 2]);
        } else {
            assert!(
                screen
                    .harness
                    .query_by_label_contains("See more (")
                    .is_none(),
                "{count} lanes"
            );
        }
    }
}

// Given: thr-1 whose lane "Lane 7" has seven lanes of its own, nothing hidden
// When: the sidebar is drawn, then the nested list's "See more", then thr-1's
// Then: each list limits its own lanes: five of thr-1's eight and five of Lane 7's seven at
//       first; the nested "See more (2)" shows all seven without touching thr-1's five, and
//       thr-1's "See more (3)" then shows all its lanes without touching the nested list
#[test]
fn nested_lane_lists_are_limited_each_on_its_own() {
    let mut screen = screen_patched(|shared| {
        for (title, updated, _) in NEW_LANES {
            add_lane(shared, &thread_id(title), title, "thr-1", updated);
        }
        for number in 1..=7 {
            let id = format!("thr-nlane-{number}");
            let title = format!("Nested lane {number}");
            add_lane(
                shared,
                &id,
                &title,
                "thr-lane-7",
                1_793_500_000_000 + number * 1000,
            );
        }
    });
    screen.settle_with_listed_lanes();
    assert_eq!(rows_in_order(&screen, "Nested lane", 7), [7, 6, 5, 4, 3]);
    assert_eq!(screen.lane_titles().len(), 5);
    screen.harness.get_by_label("See more (2)");
    screen.harness.get_by_label("See more (3)");

    screen.harness.get_by_label("See more (2)").click();
    screen.harness.run_steps(2);
    screen.settle_with_listed_lanes();
    assert_eq!(
        rows_in_order(&screen, "Nested lane", 7),
        [7, 6, 5, 4, 3, 2, 1]
    );
    assert_eq!(screen.lane_titles().len(), 5);

    screen.harness.get_by_label("See more (3)").click();
    screen.harness.run_steps(2);
    screen.settle_with_listed_lanes();
    assert_eq!(rows_in_order(&screen, "Nested lane", 7).len(), 7);
    assert_eq!(screen.lane_titles().len(), 8);
}

// Given: thr-7 with seven lanes, the oldest waiting for an approval, or for an answer, so the
//        page leaves it out
// When: the sidebar is drawn, "See more" is pressed, then "Less"
// Then: thr-7's row says it waits below it while the lane is left out, the lane's own row says
//       it once shown, and thr-7's row says it again once the lane is left out again
#[test]
fn what_a_lane_left_out_or_hidden_asks_shows_on_the_thread() {
    for ask in [Ask::Approval, Ask::Question] {
        a_lane_left_out_or_hidden_shows_what_it_asks_on_the_thread(ask);
    }
}

fn a_lane_left_out_or_hidden_shows_what_it_asks_on_the_thread(ask: Ask) {
    let hidden_note = ask.hidden_note();
    let mut screen = screen_patched(|shared| {
        add_other_lanes(shared, 7);
        ask.add_to(shared, "thr-olane-1");
    });
    screen.settle_with_listed_lanes();
    assert!(screen.harness.query_by_label("↳ Other lane 1").is_none());
    assert_label_is_on_thr_7_row(&screen, &hidden_note);

    screen.harness.get_by_label("See more (2)").click();
    screen.harness.run_steps(2);
    screen.settle_with_listed_lanes();
    screen.harness.get_by_label("↳ Other lane 1");
    assert!(screen.harness.query_by_label(&hidden_note).is_none());

    screen.harness.get_by_label("Less").click();
    screen.harness.run_steps(2);
    screen.settle_with_listed_lanes();
    assert!(screen.harness.query_by_label("↳ Other lane 1").is_none());
    assert_label_is_on_thr_7_row(&screen, &hidden_note);
}

/// The narrow Web's list of proj-1's threads, with `NEW_LANES` under thr-1.
fn narrow_screen() -> Screen {
    HELD_LANE_QUERIES.with_borrow_mut(Vec::clear);
    let route = Route::Threads(ProjectId::new("proj-1").unwrap());
    super::web_shell::web_screen_from(
        egui::vec2(390.0, 844.0),
        WebShell::default().with_route(route),
        |shared| {
            add_new_lanes(shared);
            // As the core marks them, so that a row says it is a lane's.
            for thread in shared.cache.threads.values_mut() {
                thread.lane = thread.lead_thread.is_some();
            }
        },
    )
}

impl Screen {
    /// The thread rows of the narrow list from the top, each with whether it is set in.
    fn narrow_rows(&self) -> Vec<(String, bool)> {
        let row = |title: &str| {
            let label = format!("{title}, ");
            Some(self.harness.query_by_label_contains(&label)?.rect())
        };
        let edge = row("Fix login redirect").expect("the lead's row").min.x;
        let mut shown: Vec<(f32, String, bool)> = [
            "Fix login redirect",
            "Auth regression tests",
            "Try a session-scoped redirect",
            "Rebuild the search index",
            "Migrate the lane table",
            "Refactor storage writer",
        ]
        .into_iter()
        .chain(NEW_LANES.iter().map(|(title, ..)| *title))
        .filter_map(|title| {
            let rect = row(title)?;
            Some((rect.min.y, title.to_owned(), rect.min.x > edge))
        })
        .collect();
        shown.sort_by(|left, right| left.0.total_cmp(&right.0));
        shown
            .into_iter()
            .map(|(_, title, nested)| (title, nested))
            .collect()
    }

    fn press_label(&mut self, label: &str) {
        self.harness.get_by_label(label).click();
        self.harness.run_steps(2);
        self.settle_with_listed_lanes();
    }
}

/// thr-1 with `lanes` set in under it, then proj-1's other threads as the flat list has them.
fn narrow_list(lanes: &[&str]) -> Vec<(String, bool)> {
    let row = |title: &&str, nested| ((*title).to_owned(), nested);
    std::iter::once(row(&"Fix login redirect", false))
        .chain(lanes.iter().map(|title| row(title, true)))
        .chain(
            [
                "Try a session-scoped redirect",
                "Rebuild the search index",
                "Migrate the lane table",
                // Pinned, which does not move a row of this list.
                "Refactor storage writer",
            ]
            .iter()
            .map(|title| row(title, false)),
        )
        .collect()
}

// Given: a phone on proj-1's threads, thr-1 with eight lanes of which four are closed
// When: the lanes are read, "See more" and "Less" are pressed, then the list is one hidden
//       before and "Show lanes" is pressed
// Then: the lanes are set in under thr-1 in the sidebar's order and page, the controls follow
//       them, the other threads stay flat, and what is hidden is what the sidebar keeps too
#[test]
fn the_narrow_web_list_groups_lanes_under_their_lead_as_the_sidebar_does() {
    let mut screen = narrow_screen();
    screen.settle_with_listed_lanes();
    assert_eq!(
        screen.narrow_rows(),
        narrow_list(&[
            "Lane 3",
            "Lane 2",
            "Lane 1",
            "Auth regression tests",
            "Lane 7"
        ])
    );
    let y = |screen: &Screen, label: &str| screen.harness.get_by_label_contains(label).rect().min.y;
    let controls = y(&screen, "See more (3)");
    assert!(y(&screen, "Lane 7, ") < controls);
    assert!(controls < y(&screen, "Try a session-scoped redirect, "));
    screen.capture("web-phone-lanes");

    screen.press_label("See more (3)");
    assert_eq!(
        screen.narrow_rows(),
        narrow_list(&[
            "Lane 3",
            "Lane 2",
            "Lane 1",
            "Auth regression tests",
            "Lane 7",
            "Lane 6",
            "Lane 5",
            "Lane 4",
        ])
    );

    screen.press_label("Less");
    assert_eq!(screen.narrow_rows().len(), narrow_list(&[]).len() + 5);
    screen.harness.get_by_label("See more (3)");

    // As a session file brings back a list hidden before.
    if let Some(workspace) = screen.shared.lock().unwrap().features.workspace_mut() {
        workspace.restore_closed_lanes(["thr-1".to_owned()]);
    }
    screen.harness.run_steps(2);
    screen.settle_with_listed_lanes();
    assert_eq!(screen.narrow_rows(), narrow_list(&[]));
    screen.capture("web-phone-lanes-hidden");
    {
        let shared = screen.shared.lock().unwrap();
        let workspace = shared.features.workspace().unwrap();
        // thr-4 waits for an approval: hidden, it still marks its lead's row.
        let [live, _] = workspace.narrow_threads(&screen.harness.ctx, &shared.cache, "proj-1");
        assert!(live.lines.iter().any(|line| matches!(
            line,
            NarrowLine::Thread { id, hidden, .. } if id.as_str() == "thr-1" && hidden.approval
        )));
    }

    screen.press_label("Show lanes (8)");
    assert_eq!(screen.narrow_rows().len(), narrow_list(&[]).len() + 5);
    screen.harness.get_by_label("See more (3)");
    let shared = screen.shared.lock().unwrap();
    assert!(
        shared
            .features
            .workspace()
            .unwrap()
            .closed_lanes()
            .is_empty()
    );
}

// Given: a phone on proj-1's threads with lanes grouped under thr-1
// When: a lane's row, the lead's row or another thread's row is pressed
// Then: that conversation is opened
#[test]
fn a_row_of_the_grouped_narrow_list_opens_its_conversation() {
    for (title, thread) in [
        ("Lane 2", "thr-lane-2"),
        ("Fix login redirect", "thr-1"),
        ("Rebuild the search index", "thr-6"),
    ] {
        let mut screen = narrow_screen();
        screen.settle_with_listed_lanes();
        screen
            .harness
            .get_by_label_contains(&format!("{title}, "))
            .click();
        screen.harness.run_steps(2);
        screen.settle();
        let selected = screen.harness.state().selected.as_ref();
        assert_eq!(selected.map(ThreadId::as_str), Some(thread), "{title}");
        screen.harness.get_by_label("Message");
    }
}
