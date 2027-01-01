//! Decisions on the screen: what it lists for the selected thread, when it reads what a
//! question refers to, and what a jump to a lane says. Time is moved by hand.

use super::*;
use crate::core_client::cache::QuestionContext;
use crate::core_client::decisions::Target;
use crate::core_client::features::lanes::BOARD_TICK;
use crate::core_client::tool_activity::Clock;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use workbench_protocol::commands::Command;
use workbench_protocol::events::{EventCursor, EventEnvelope, UiEvent};
use workbench_protocol::ids::QuestionGroupId;
use workbench_protocol::lane_attention::LaneId;
use workbench_protocol::namespaces::{LanesCommand, LanesQuery};
use workbench_protocol::views::{LegacyPendingQuestionsEntry, QuestionGroupContextView};

const SIZE: egui::Vec2 = egui::vec2(1440.0, 1500.0);

/// A question group of one, asked to the person by `thread`.
pub(super) fn asked(id: &str, thread: &str, sequence: u64) -> QuestionView {
    view(json!({
        "id": id,
        "requester": {"run": "run-9", "thread": thread, "root_run": "run-9"},
        "target": {"type": "user"},
        "management_revision": "1", "routing_revision": "1", "blocking": true,
        "group": {"id": format!("qgroup-{id}"), "title": format!("About {id}"),
            "index": 0, "size": 1},
        "heading": "Question", "body": format!("What about {id}?"), "options": [],
        "revision": "1", "sequence": sequence.to_string(),
        "raised_by": {"actor": "agent", "agent_run_id": "run-9", "surface": "none"},
    }))
}

/// A desktop window on thr-1 with Decisions in front, whose questions are `questions` and
/// which has no approval.
pub(super) fn decisions(questions: Vec<QuestionView>) -> Screen {
    let mut screen = screen_from(
        SIZE,
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            shared.cache.at(EventCursor {
                core_epoch: workbench_protocol::wire::InstanceEpoch(1),
                sequence: workbench_protocol::wire::Sequence(0),
            });
            shared.cache.approvals.clear();
            shared.cache.questions.clear();
            for question in questions {
                shared
                    .cache
                    .questions
                    .insert(question.id.to_string(), question);
            }
        },
    );
    shell::focus(&mut screen.harness.state_mut().dock, CoreTab::Decisions);
    screen
}

/// The clock of the group reads, moved by hand.
fn by_hand(screen: &mut Screen) -> Arc<Mutex<Duration>> {
    let start = web_time::Instant::now();
    let elapsed = Arc::new(Mutex::new(Duration::ZERO));
    let clock = elapsed.clone();
    screen
        .harness
        .state_mut()
        .conversation
        .questions
        .set_clock(Clock::from_fn(move || start + *clock.lock().unwrap()));
    elapsed
}

/// Answers each context read of `qgroup-a` with `refs` until no more is sent.
fn answer_all(screen: &mut Screen, refs: &serde_json::Value) {
    loop {
        let sent = reads(screen);
        let Some((group, request)) = sent.last() else {
            return;
        };
        answer(screen, group, *request, refs.clone());
    }
}

/// Presses the row of Decisions titled `title`; an open row's card repeats the title as text.
pub(super) fn open_row(screen: &Screen, title: &str) {
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, title)
        .click();
}

/// The context reads sent while a few frames are drawn, as (group, request).
fn reads(screen: &mut Screen) -> Vec<(String, u64)> {
    let mut reads = Vec::new();
    for _ in 0..4 {
        screen.harness.run_steps(1);
        while let Ok(action) = screen.actions.try_recv() {
            if let Action::QuestionContext { group, request, .. } = action {
                reads.push((group.to_string(), request));
            }
        }
    }
    reads
}

fn groups(reads: &[(String, u64)]) -> Vec<&str> {
    let mut groups: Vec<_> = reads.iter().map(|(group, _)| group.as_str()).collect();
    groups.sort_unstable();
    groups
}

fn context(group: &str, refs: serde_json::Value) -> QuestionGroupContextView {
    view(
        json!({"group": group, "reports": [], "unreadable_reports": 0, "refs": refs,
        "unreadable_refs": 0}),
    )
}

/// The answer of read `request` arrives for `group`.
fn answer(screen: &mut Screen, group: &str, request: u64, refs: serde_json::Value) {
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .question_contexts
        .insert(
            group.to_owned(),
            QuestionContext::Loaded {
                request,
                context: Box::new(context(group, refs)),
            },
        );
}

fn event(screen: &mut Screen, sequence: &mut u64, event: UiEvent) {
    *sequence += 1;
    assert!(screen.shared.lock().unwrap().cache.event(EventEnvelope {
        subscription_id: workbench_protocol::ids::SubscriptionId::new("sub").unwrap(),
        cursor: EventCursor {
            core_epoch: workbench_protocol::wire::InstanceEpoch(1),
            sequence: workbench_protocol::wire::Sequence(*sequence),
        },
        caused_by_request_id: None,
        event,
    }));
}

fn run_changed(thread: &str, revision: u64) -> UiEvent {
    view(
        json!({"type": "execution", "payload": {"type": "run_changed", "payload": {"run": {
        "id": format!("run-{thread}"), "thread": thread, "role": "worker",
        "phase": "running", "revision": revision.to_string()}}}}),
    )
}

fn pull_request_changed(thread: &str) -> UiEvent {
    view(
        json!({"type": "pull_requests", "payload": {"type": "pull_request_changed",
        "payload": {"thread": thread, "pull_request": {"provider": "github",
        "host": "github.com", "repository": "o/r", "number": "7"},
        "change": "facts_changed", "link_revision": "1", "transition_seq": "1"}}}),
    )
}

fn plan_changed(thread: &str) -> UiEvent {
    UiEvent::Execution(
        workbench_protocol::namespaces::ExecutionEvent::ConversationPlanChanged {
            thread: ThreadId::new(thread).unwrap(),
            revision: workbench_protocol::wire::Revision(2),
        },
    )
}

// Given: a question of a lane of the selected thread and one of another conversation, which
//        Decisions folds away
// When: the window is drawn
// Then: only the context of the group in view is read, and once
#[test]
fn only_a_group_in_view_is_read_and_once() {
    let mut screen = decisions(vec![asked("a", "thr-4", 1), asked("b", "thr-2", 2)]);
    assert_eq!(groups(&reads(&mut screen)), ["qgroup-a"]);
    assert_eq!(reads(&mut screen), []);
    screen.harness.get_by_label("Questions from lanes · 1");
    screen.harness.get_by_label("Other conversations · 1");
}

// Given: a read of a group in flight
// When: its asking thread's runs change five times, and another conversation's once
// Then: one read follows the answer; unwatched events add none, and a pull request of the
//       asking thread adds one
#[test]
fn changes_during_a_read_make_one_follow_up_and_unwatched_ones_none() {
    let mut screen = decisions(vec![asked("a", "thr-4", 1)]);
    let first = reads(&mut screen);
    assert_eq!(groups(&first), ["qgroup-a"]);
    let mut sequence = 0;
    for revision in 1..=5 {
        event(&mut screen, &mut sequence, run_changed("thr-4", revision));
    }
    assert_eq!(reads(&mut screen), []);
    answer(&mut screen, "qgroup-a", first[0].1, json!([]));
    let second = reads(&mut screen);
    assert_eq!(groups(&second), ["qgroup-a"]);
    answer(&mut screen, "qgroup-a", second[0].1, json!([]));
    assert_eq!(reads(&mut screen), []);

    event(&mut screen, &mut sequence, run_changed("thr-2", 1));
    event(&mut screen, &mut sequence, pull_request_changed("thr-2"));
    assert_eq!(reads(&mut screen), []);
    event(&mut screen, &mut sequence, pull_request_changed("thr-4"));
    assert_eq!(groups(&reads(&mut screen)), ["qgroup-a"]);
}

// Given: a folded row, read once
// When: it is opened, the tick passes twice while it is open and once after it is folded, and
//       it is opened again with another tab in front in between
// Then: opening reads once, each tick reads once only while it is open and drawn, and coming
//       back into view reads once
#[test]
fn an_open_row_is_read_on_opening_and_on_the_tick_while_drawn() {
    let mut screen = decisions(vec![asked("a", "thr-4", 1)]);
    let elapsed = by_hand(&mut screen);
    let first = reads(&mut screen);
    answer(&mut screen, "qgroup-a", first[0].1, json!([]));
    assert_eq!(reads(&mut screen), []);

    let answered = |screen: &mut Screen, sent: Vec<(String, u64)>| {
        assert_eq!(groups(&sent), ["qgroup-a"]);
        answer(screen, "qgroup-a", sent[0].1, json!([]));
        assert_eq!(reads(screen), []);
    };
    open_row(&screen, "About a");
    let sent = reads(&mut screen);
    answered(&mut screen, sent);
    for _ in 0..2 {
        *elapsed.lock().unwrap() += BOARD_TICK;
        let sent = reads(&mut screen);
        answered(&mut screen, sent);
    }

    open_row(&screen, "About a");
    assert_eq!(reads(&mut screen), []);
    *elapsed.lock().unwrap() += BOARD_TICK;
    assert_eq!(
        reads(&mut screen),
        [],
        "a folded row is not read on the tick"
    );

    let execution = CoreTab::Feature(FeatureId::Execution);
    shell::focus(&mut screen.harness.state_mut().dock, execution);
    *elapsed.lock().unwrap() += BOARD_TICK;
    assert_eq!(reads(&mut screen), [], "a hidden pane reads nothing");
    shell::focus(&mut screen.harness.state_mut().dock, CoreTab::Decisions);
    let sent = reads(&mut screen);
    answered(&mut screen, sent);
}

// Given: an open card whose read has no answer yet
// When: the tick passes
// Then: nothing is read again, and the window comes to rest instead of asking for frame after
//       frame until the answer arrives
#[test]
fn a_read_still_out_after_the_tick_asks_for_no_more_frames() {
    let mut screen = decisions(vec![asked("a", "thr-1", 1)]);
    let clock = by_hand(&mut screen);
    screen.harness.run_steps(3);
    open_row(&screen, "About a");
    assert_eq!(reads(&mut screen).len(), 1);
    *clock.lock().unwrap() = crate::core_client::features::lanes::BOARD_TICK * 2;
    assert!(reads(&mut screen).is_empty());
    screen.harness.run();
}

// Given: a second read of a group answered
// When: the answer of the first arrives afterwards, and then one asked in a replaced projection
// Then: neither is taken
#[test]
fn an_older_answer_and_one_of_a_replaced_projection_are_dropped() {
    let mut screen = decisions(vec![asked("a", "thr-4", 1)]);
    reads(&mut screen);
    let group = QuestionGroupId::new("qgroup-a").unwrap();
    let held = |request| QuestionContext::Loaded {
        request,
        context: Box::new(context("qgroup-a", json!([]))),
    };
    let mut shared = screen.shared.lock().unwrap();
    let projection = shared.projection;
    let request_of = |shared: &Shared| shared.cache.question_contexts["qgroup-a"].request();
    shared.question_context_answered(projection, &group, held(5));
    shared.question_context_answered(projection, &group, held(4));
    assert_eq!(request_of(&shared), 5);
    shared.question_context_answered(projection + 1, &group, held(6));
    assert_eq!(request_of(&shared), 5);
    shared.question_context_answered(projection, &group, held(6));
    assert_eq!(request_of(&shared), 6);
}

fn plan_task(status: &str) -> serde_json::Value {
    json!([{"claim": {"kind": "plan_task", "task_id": "task-1"}, "origin": "lead",
        "resolution": {"state": "plan_task", "title": "Ship the redirect", "status": status}}])
}

// Given: an open group whose card names a task of the plan
// When: the plan of its asking thread changes while no count changes, then another thread's,
//       then the asking thread's while the pane is hidden
// Then: the task is read again once and drawn with its new status, the other thread's plan
//       reads nothing, and the hidden pane reads once it is drawn again
#[test]
fn a_plan_change_reads_an_open_card_again_once() {
    let mut screen = decisions(vec![asked("a", "thr-4", 1)]);
    screen.harness.run_steps(2);
    open_row(&screen, "About a");
    answer_all(&mut screen, &plan_task("pending"));
    screen
        .harness
        .get_by_label_contains("Plan: Ship the redirect · pending");

    let mut sequence = 0;
    event(&mut screen, &mut sequence, plan_changed("thr-4"));
    let sent = reads(&mut screen);
    assert_eq!(groups(&sent), ["qgroup-a"]);
    answer(&mut screen, "qgroup-a", sent[0].1, plan_task("completed"));
    assert_eq!(reads(&mut screen), []);
    screen
        .harness
        .get_by_label_contains("Plan: Ship the redirect · completed");

    event(&mut screen, &mut sequence, plan_changed("thr-2"));
    assert_eq!(reads(&mut screen), []);
    let execution = CoreTab::Feature(FeatureId::Execution);
    shell::focus(&mut screen.harness.state_mut().dock, execution);
    event(&mut screen, &mut sequence, plan_changed("thr-4"));
    assert_eq!(reads(&mut screen), []);
    shell::focus(&mut screen.harness.state_mut().dock, CoreTab::Decisions);
    assert_eq!(groups(&reads(&mut screen)), ["qgroup-a"]);
}

// Given: two groups in view and one folded away, one read of the first still in flight and the
//        second open with what it was read to refer to
// When: the projection is replaced, as after the core deletes a thread
// Then: nothing of the old reads is drawn, their late answers are dropped, and each group in
//       view is read once in the new projection, the folded one not
#[test]
fn a_replaced_projection_drops_the_contexts_and_reads_the_groups_in_view_again() {
    let mut screen = decisions(vec![
        asked("a", "thr-4", 1),
        asked("b", "thr-1", 2),
        asked("c", "thr-2", 3),
    ]);
    let first = reads(&mut screen);
    let (_, late) = first.iter().find(|(g, _)| g == "qgroup-a").unwrap().clone();
    let (_, shown) = first.iter().find(|(g, _)| g == "qgroup-b").unwrap().clone();
    answer(&mut screen, "qgroup-b", shown, json!([]));
    open_row(&screen, "About b");
    let sent = reads(&mut screen);
    assert_eq!(groups(&sent), ["qgroup-b"]);
    answer(&mut screen, "qgroup-b", sent[0].1, plan_task("pending"));
    assert_eq!(reads(&mut screen), []);
    let task = "Plan: Ship the redirect";
    assert!(
        screen
            .harness
            .query_all_by_label_contains(task)
            .next()
            .is_some()
    );
    let old = {
        let mut shared = screen.shared.lock().unwrap();
        let old = shared.projection;
        let mut cache = shared.cache.clone();
        cache.question_contexts.clear();
        shared.replace_projection(cache);
        old
    };
    let mut sent = reads(&mut screen);
    sent.extend(reads(&mut screen));
    let in_view: Vec<_> = groups(&sent)
        .into_iter()
        .filter(|group| *group != "qgroup-c")
        .collect();
    assert_eq!(groups(&sent), in_view);
    assert_eq!(in_view, ["qgroup-a", "qgroup-b"]);
    assert!(
        screen
            .harness
            .query_all_by_label_contains(task)
            .next()
            .is_none()
    );
    let group = QuestionGroupId::new("qgroup-a").unwrap();
    let mut shared = screen.shared.lock().unwrap();
    shared.question_context_answered(
        old,
        &group,
        QuestionContext::Loaded {
            request: late,
            context: Box::new(context("qgroup-a", plan_task("pending"))),
        },
    );
    assert!(!shared.cache.question_contexts.contains_key("qgroup-a"));
}

// ---- What woke the asker -----------------------------------------------------------------

/// A source of `claim` drawn as `resolution`.
fn source(
    claim: serde_json::Value,
    origin: &str,
    resolution: serde_json::Value,
) -> serde_json::Value {
    json!({"claim": claim, "origin": origin, "resolution": resolution})
}

fn report_source(seq: u64, origin: &str) -> serde_json::Value {
    source(
        json!({"kind": "lane_report", "lane_id": "lane-4", "seq": seq.to_string()}),
        origin,
        json!({"state": "lane_report", "lane_thread": "thr-4", "status": "ready",
            "summary": format!("report {seq}"), "created_at": "1"}),
    )
}

/// The open card of a question of `thread`, whose context says `refs` and `wake`.
fn woken(thread: &str, refs: serde_json::Value, wake: serde_json::Value) -> Screen {
    let mut screen = decisions(vec![asked("a", thread, 1)]);
    if thread == "thr-4" {
        let mut shared = screen.shared.lock().unwrap();
        shared.cache.threads.get_mut("thr-4").expect("thr-4").lane = true;
    }
    screen.harness.run_steps(3);
    open_row(&screen, "About a");
    answer_all(&mut screen, &json!([]));
    let mut context = json!({"group": "qgroup-a", "reports": [], "unreadable_reports": 0,
        "refs": refs, "unreadable_refs": 0});
    if !wake.is_null() {
        context["wake"] = wake;
    }
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .question_contexts
        .insert(
            "qgroup-a".into(),
            QuestionContext::Loaded {
                request: u64::MAX,
                context: Box::new(view(context)),
            },
        );
    screen.harness.run_steps(3);
    screen
}

impl Screen {
    fn mentions(&self, part: &str) -> bool {
        self.harness
            .query_all_by_label_contains(part)
            .next()
            .is_some()
    }
}

fn wake(omitted: u32, total: u32, overflow: bool, incomplete: bool) -> serde_json::Value {
    json!({"omitted": omitted, "total": total, "overflow": overflow, "incomplete": incomplete})
}

// Given: wake records that overflowed, that only cover the time since a restart, or both, all of
//        whose named sources the asker attached itself
// When: its card is opened
// Then: the count is told as far as it is known, and never that all of them are shown above
#[test]
fn an_incomplete_wake_record_never_claims_that_all_is_shown() {
    for (overflow, incomplete, heading, flags) in [
        (
            true,
            false,
            "Woke the lead on at least 1 source",
            "some not recorded",
        ),
        (
            false,
            true,
            "Woke the lead on 1 since a restart source",
            "earlier sources missing",
        ),
        (
            true,
            true,
            "Woke the lead on at least 1 since a restart source",
            "some not recorded",
        ),
    ] {
        let screen = woken(
            "thr-1",
            json!([report_source(3, "lead_and_wake")]),
            wake(0, 1, overflow, incomplete),
        );
        assert!(screen.mentions(heading), "{heading}");
        assert!(screen.mentions(flags), "{flags}");
        assert!(screen.mentions("1 shown above"), "{heading}");
        assert!(!screen.mentions("it is shown above"), "{heading}");
        assert!(!screen.mentions("all shown above"), "{heading}");
    }
    // The one line that stands for records that could not be read back.
    let screen = woken("thr-1", json!([]), wake(0, 2, true, false));
    assert!(screen.mentions("Woke the lead on at least 2 sources"));
    assert!(!screen.mentions("shown above"));
}

// Given: a lane that attached the run which also woke it, and nothing else woke it
// When: its card is opened
// Then: the reference is marked in the lane's words and the line has nothing to unfold
#[test]
fn a_complete_record_of_attached_sources_says_they_are_shown_above() {
    let run = source(
        json!({"kind": "run", "run": "run-4"}),
        "lead_and_wake",
        json!({"state": "run", "thread": "thr-4"}),
    );
    let screen = woken("thr-4", json!([run]), wake(0, 1, false, false));
    assert!(screen.mentions("also woke this lane"));
    assert!(screen.mentions("Woke this lane on 1 source · it is shown above"));
    assert!(screen.mentions("Attached by the lane · 1"));
    assert!(!screen.mentions("the lead"));
}

// Given: a group from before wake sources were recorded
// When: its card is opened
// Then: what was attached is drawn with no mark and no line about waking
#[test]
fn a_context_with_no_wake_record_says_nothing_about_waking() {
    let screen = woken(
        "thr-1",
        json!([report_source(3, "lead")]),
        serde_json::Value::Null,
    );
    assert!(screen.mentions("Attached by the lead · 1"));
    assert!(!screen.mentions("Woke"));
    assert!(!screen.mentions("also woke"));
}

// ---- Lanes waiting on the person ---------------------------------------------------------

fn item(lane: &str, id: &str, kind: serde_json::Value) -> serde_json::Value {
    json!({"id": id, "lane": lane, "lead_thread": "thr-1", "management_revision": "5",
        "revision": "1", "kind": kind, "since": "1", "summary": format!("{lane} needs {id}"),
        "evidence_refs": [], "available_actions": ["close"]})
}

fn blocked(lane: &str, id: &str, seq: u64) -> serde_json::Value {
    item(
        lane,
        id,
        json!({"type": "blocked", "payload": {"report_seq": seq.to_string()}}),
    )
}

fn attention_group(lane: &str, items: Vec<serde_json::Value>) -> serde_json::Value {
    json!({"lane": lane, "management_revision": "5", "items": items})
}

fn detail(seq: u64) -> serde_json::Value {
    json!({"summary": {"lane_id": "lane-4", "thread_id": "thr-4", "lead_thread_id": "thr-1",
            "policy": "attached", "management_revision": "5", "brief_revision": "2",
            "objective_preview": "Cover the redirect with tests", "generation": "1",
            "start": "started", "last_activity_at": "1", "revision": "1"},
        "latest_report": {"seq": seq.to_string(), "status": "blocked",
            "summary": "The fixture server is missing", "needs_human": true,
            "management_revision": "5", "brief_revision": "2", "created_at": "1"},
        "delivery": {"held": false, "pending_count": 0}, "attention": []})
}

/// What the scripted core answers to Decisions' lane reads.
struct Core {
    /// The first attention page, and the one after it when the first names a cursor.
    pages: Vec<serde_json::Value>,
    detail: serde_json::Value,
}

impl Screen {
    /// Draws and answers the lanes reads from `core` until none is left.
    fn serve_lanes(&mut self, core: &Core) -> (Vec<LanesQuery>, Vec<Action>) {
        let (mut asked, mut others) = (Vec::new(), Vec::new());
        for _ in 0..12 {
            others.extend(self.settle());
            for (tag, query) in HELD_LANE_QUERIES.take() {
                let Query::Lanes(query) = query else {
                    continue;
                };
                let payload = match &query {
                    LanesQuery::ListLeadAttention(q) => {
                        let page = &core.pages[usize::from(q.after.is_some())];
                        json!({"type": "lead_attention", "payload": page})
                    }
                    LanesQuery::GetLane { .. } => {
                        json!({"type": "lane", "payload": core.detail})
                    }
                    LanesQuery::ListLaneRecordIssues(_) => json!({"type": "lane_record_issues",
                        "payload": {"items": [], "snapshot_revision": "1"}}),
                    _ => json!({"type": "lanes", "payload": {"items": [],
                        "snapshot_revision": "1"}}),
                };
                let reply =
                    FeatureReply::Query(Ok(view(json!({"type": "lanes", "payload": payload}))));
                self.shared
                    .lock()
                    .unwrap()
                    .features
                    .reply(FeatureId::Lanes, tag, reply);
                asked.push(query);
            }
            self.harness.run_steps(2);
        }
        (asked, others)
    }

    /// Answers the next Decisions attention read without spending extra pointer time in frames.
    fn serve_lanes_once(&mut self, core: &Core) -> Vec<LanesQuery> {
        self.harness.run_steps(1);
        let mut asked = Vec::new();
        while let Ok(action) = self.actions.try_recv() {
            let Action::Feature(FeatureAction {
                feature: FeatureId::Lanes,
                tag,
                request: FeatureRequest::Query(Query::Lanes(query)),
            }) = action
            else {
                panic!("unexpected action while refreshing attention");
            };
            let payload = match &query {
                LanesQuery::ListLeadAttention(q) => {
                    let page = &core.pages[usize::from(q.after.is_some())];
                    json!({"type": "lead_attention", "payload": page})
                }
                LanesQuery::GetLane { .. } => json!({"type": "lane", "payload": core.detail}),
                LanesQuery::ListLaneRecordIssues(_) => json!({"type": "lane_record_issues",
                    "payload": {"items": [], "snapshot_revision": "1"}}),
                _ => json!({"type": "lanes", "payload": {"items": [],
                    "snapshot_revision": "1"}}),
            };
            let reply = FeatureReply::Query(Ok(view(json!({"type": "lanes", "payload": payload}))));
            self.shared
                .lock()
                .unwrap()
                .features
                .reply(FeatureId::Lanes, tag, reply);
            asked.push(query);
        }
        self.harness.run_steps(1);
        asked
    }

    /// Asks Decisions to show what `lane` has for the person.
    fn jump_to(&mut self, lane: &str) {
        let target = Target::Lane(LaneId::new(lane).unwrap());
        self.harness.state_mut().conversation.decisions.jump(target);
    }
}

fn one_page(groups: Vec<serde_json::Value>) -> Core {
    Core {
        pages: vec![json!({"groups": groups})],
        detail: detail(3),
    }
}

fn announce_lane(screen: &mut Screen, lane_id: &str, thread_id: &str) {
    let mut summary = detail(3)["summary"].clone();
    summary["lane_id"] = json!(lane_id);
    summary["thread_id"] = json!(thread_id);
    let lane = serde_json::from_value(summary).expect("a lane summary");
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&UiEvent::Lanes(
            workbench_protocol::namespaces::LanesEvent::LaneChanged {
                lane,
                also_for: vec![],
            },
        ));
}

// Given: a question of the lead, one of a lane, an approval of the lane, a lane that is
//        blocked and a question of another conversation
// When: Decisions is drawn, by kind and then by lane
// Then: the sections stand in that order with exact counts, the other conversation is folded,
//       no mock-up control is there, and the attention is read but no lane's detail
#[test]
fn decisions_lists_the_threads_own_first_and_folds_the_rest() {
    let mut screen = decisions(vec![
        asked("lead", "thr-1", 1),
        asked("lane", "thr-4", 2),
        asked("other", "thr-2", 3),
    ]);
    let approval: workbench_protocol::views::ApprovalView = view(json!({
        "id": "ap-4", "core_epoch": "7", "revision": "2", "thread": "thr-4", "run": "run-4",
        "tool_name": "shell", "summary": "cargo test", "summary_truncated": false,
        "input_bytes": "22", "state": "pending",
    }));
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .approvals
        .insert("ap-4".into(), approval);
    let core = one_page(vec![attention_group(
        "lane-4",
        vec![blocked("lane-4", "i1", 3)],
    )]);
    let (asked, _) = screen.serve_lanes(&core);
    assert!(
        asked
            .iter()
            .any(|query| matches!(query, LanesQuery::ListLeadAttention(_)))
            && !asked
                .iter()
                .any(|query| matches!(query, LanesQuery::GetLane { .. })),
        "{asked:?}"
    );

    let top = |screen: &Screen, label: &str| screen.harness.get_by_label(label).rect().top();
    let order = [
        "From your lead · 1",
        "Questions from lanes · 1",
        "Approvals · 1",
        "Lanes waiting on you · 1",
        "Other conversations · 1",
    ];
    let tops: Vec<_> = order.iter().map(|label| top(&screen, label)).collect();
    assert!(tops.is_sorted(), "{order:?} at {tops:?}");
    assert!(screen.harness.query_by_label("About other").is_none());
    for mock in ["Request changes…", "All reports", "24h"] {
        assert!(screen.harness.query_by_label(mock).is_none(), "{mock}");
    }

    screen.harness.get_by_label("By lane").click();
    screen.harness.run_steps(3);
    assert!(
        screen
            .harness
            .query_by_label("From your lead · 1")
            .is_none()
    );
    let row = |title: &str| {
        screen
            .harness
            .get_by_role_and_label(egui::accesskit::Role::Button, title)
            .rect()
            .top()
    };
    assert!(row("About lead") < row("About lane"));
    screen.harness.get_by_label("Lanes waiting on you · 1");
}

// Given: a lane that is blocked at report 3, whose lane may be closed
// When: its item is opened while the lane's latest report is 3, and when it is 4
// Then: the report's words are shown only for the report the item is about, and "Close lane…"
//       asks in the Lanes tab before anything is sent
#[test]
fn a_blocked_item_shows_only_its_own_report_and_closes_after_asking() {
    let group = attention_group("lane-4", vec![blocked("lane-4", "i1", 3)]);
    for (seq, shown) in [(3, true), (4, false)] {
        let mut screen = decisions(vec![]);
        let core = Core {
            pages: vec![json!({"groups": [group]})],
            detail: detail(seq),
        };
        screen.serve_lanes(&core);
        screen.harness.get_by_label("lane-4").click();
        let (asked, _) = screen.serve_lanes(&core);
        assert!(
            asked
                .iter()
                .any(|query| matches!(query, LanesQuery::GetLane { .. }))
        );
        assert_eq!(
            screen
                .harness
                .query_by_label("The fixture server is missing")
                .is_some(),
            shown,
            "report {seq}"
        );
        assert_eq!(
            screen
                .harness
                .query_by_label_contains("The lane reported again since")
                .is_some(),
            !shown,
            "report {seq}"
        );
        screen.harness.get_by_label("Close lane…").click();
        let (_, others) = screen.serve_lanes(&core);
        assert!(
            !others.iter().any(|action| matches!(
                action,
                Action::Command { command, .. }
                    if matches!(command, Command::Lanes(LanesCommand::CloseLane { .. }))
            )),
            "nothing is closed before it is confirmed"
        );
        let lanes = CoreTab::Feature(FeatureId::Lanes);
        assert_eq!(screen.front_of_leaf(lanes), lanes);
    }
}

// Given: an expanded Decisions item whose Open lane button is pressed
// When: a lane is added above it in a refreshed attention listing before the release
// Then: the release still activates that item's button
#[test]
fn a_decisions_item_button_keeps_its_press_across_a_refresh_above_it() {
    let mut screen = decisions(vec![]);
    announce_lane(&mut screen, "lane-4", "thr-4");
    let before = one_page(vec![attention_group(
        "lane-4",
        vec![blocked("lane-4", "i4", 3)],
    )]);
    screen.serve_lanes(&before);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Auth regression tests")
        .click();
    screen.serve_lanes(&before);

    let button_before = screen.harness.get_by_label("Open lane").rect();
    let press = button_before.center();
    screen.harness.event(egui::Event::PointerMoved(press));
    screen.harness.run_steps(1);
    screen.harness.event(egui::Event::PointerButton {
        pos: press,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    screen.harness.run_steps(1);

    announce_lane(&mut screen, "lane-2", "thr-2");
    let after = one_page(vec![
        attention_group("lane-2", vec![blocked("lane-2", "i2", 3)]),
        attention_group("lane-4", vec![blocked("lane-4", "i4", 3)]),
    ]);
    let asked = screen.serve_lanes_once(&after);
    assert!(
        asked
            .iter()
            .any(|query| matches!(query, LanesQuery::ListLeadAttention(_))),
        "the lane event should refresh Decisions attention: {asked:?}"
    );
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Refactor storage writer");

    let button_after = screen.harness.get_by_label("Open lane").rect();
    assert_ne!(button_before.top(), button_after.top());
    screen.harness.event(egui::Event::PointerButton {
        pos: press,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    screen.harness.run_steps(2);

    assert_eq!(
        screen
            .harness
            .state()
            .selected
            .as_ref()
            .map(|thread| thread.as_str()),
        Some("thr-4"),
        "the released button should navigate to the lane whose row was pressed"
    );
}

#[test]
fn a_decisions_item_button_keeps_its_press_when_rows_above_are_removed() {
    let mut screen = decisions(vec![]);
    announce_lane(&mut screen, "lane-2", "thr-2");
    announce_lane(&mut screen, "lane-4", "thr-4");
    let before = one_page(vec![
        attention_group("lane-2", vec![blocked("lane-2", "i2", 3)]),
        attention_group("lane-4", vec![blocked("lane-4", "i4", 3)]),
    ]);
    screen.serve_lanes(&before);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Auth regression tests")
        .click();
    screen.serve_lanes(&before);

    let button_before = screen.harness.get_by_label("Open lane").rect();
    let press = button_before.center();
    screen.harness.event(egui::Event::PointerMoved(press));
    screen.harness.run_steps(1);
    screen.harness.event(egui::Event::PointerButton {
        pos: press,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    });
    screen.harness.run_steps(1);

    announce_lane(&mut screen, "lane-2", "thr-2");
    let after = one_page(vec![attention_group(
        "lane-4",
        vec![blocked("lane-4", "i4", 3)],
    )]);
    let asked = screen.serve_lanes_once(&after);
    assert!(
        asked
            .iter()
            .any(|query| matches!(query, LanesQuery::ListLeadAttention(_))),
        "the lane event should refresh Decisions attention: {asked:?}"
    );
    let button_after = screen.harness.get_by_label("Open lane").rect();
    assert_ne!(button_before.top(), button_after.top());
    screen.harness.event(egui::Event::PointerButton {
        pos: press,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    screen.harness.run_steps(2);

    assert_eq!(
        screen
            .harness
            .state()
            .selected
            .as_ref()
            .map(|thread| thread.as_str()),
        Some("thr-4"),
        "the released button should navigate to the lane whose row was pressed"
    );
}

// Given: a lane whose group is cut off and holds only questions of the lead, and a complete
//        listing without lane-9
// When: a jump asks for each
// Then: the cut lane says so without a "Show more"; lane-9 is not in the listing; an empty
//       current group alone says that nothing of the lane waits
#[test]
fn a_jump_says_why_there_is_nothing_of_a_lane_to_show() {
    let lead_question = item(
        "lane-4",
        "i1",
        json!({"type": "question_pending", "payload": {"question": "q-none",
            "responder": {"type": "lead", "payload": {"lead_thread": "thr-1"}},
            "routing_revision": "1"}}),
    );
    let mut cut = attention_group("lane-4", vec![lead_question; 1]);
    cut["more"] = json!(true);
    let mut screen = decisions(vec![]);
    let core = one_page(vec![cut, attention_group("lane-5", vec![])]);
    screen.serve_lanes(&core);
    screen.jump_to("lane-4");
    screen.serve_lanes(&core);
    screen
        .harness
        .get_by_label("lane-4 has more attention than this listing shows");
    screen
        .harness
        .get_by_label("Lanes waiting on you · 0 shown");
    assert!(screen.harness.query_by_label("Show more").is_none());

    screen.jump_to("lane-9");
    screen.serve_lanes(&core);
    screen
        .harness
        .get_by_label("Attention ? — lane-9 is not in the attention listing");
    assert!(
        screen
            .harness
            .query_by_label_contains("Nothing from")
            .is_none()
    );

    screen.jump_to("lane-5");
    screen.serve_lanes(&core);
    screen
        .harness
        .get_by_label("Nothing from lane-5 waits on you now");
}

// Given: a lane on the second attention page
// When: a jump asks for it, and then the next page is read
// Then: first the footer says it is not on the loaded pages, then its item is shown
#[test]
fn a_jump_to_a_lane_of_a_later_page_waits_for_it() {
    let core = Core {
        pages: vec![
            json!({"groups": [attention_group("lane-4", vec![])], "next_after": "lane-4"}),
            json!({"groups": [attention_group("lane-7", vec![blocked("lane-7", "i7", 3)])]}),
        ],
        detail: detail(3),
    };
    let mut screen = decisions(vec![]);
    screen.serve_lanes(&core);
    screen.jump_to("lane-7");
    screen.serve_lanes(&core);
    let line = "lane-7 is not on the loaded attention pages";
    let above = screen.harness.get_by_label(line).rect().bottom();
    let more = screen.harness.get_by_label("Show more").rect().top();
    assert!(above <= more);
    screen.harness.get_by_label("Show more").click();
    screen.serve_lanes(&core);
    assert!(screen.harness.query_by_label(line).is_none());
    screen.harness.get_by_label("lane-7 needs i7");
}

// Given: a lane whose attention was never read
// When: a jump asks for it while the read is out, and while reads are held
// Then: it says it is reading, then that it is not read, and never that nothing waits
#[test]
fn a_jump_before_the_attention_is_read_claims_nothing() {
    let mut screen = decisions(vec![]);
    screen.settle();
    screen.jump_to("lane-4");
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Reading lane-4's attention…");
    screen
        .shared
        .lock()
        .unwrap()
        .begin_resync_at(web_time::Instant::now());
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label("Attention ? — lane-4 is not read yet");
    assert!(
        screen
            .harness
            .query_by_label_contains("Nothing from")
            .is_none()
    );
}

// Given: a question of another conversation, folded away
// When: Decisions is asked to show it
// Then: the other conversations are unfolded and its card is open
#[test]
fn a_jump_to_a_group_of_another_conversation_unfolds_it() {
    let mut screen = decisions(vec![asked("b", "thr-2", 1)]);
    screen.harness.run_steps(3);
    assert!(screen.harness.query_by_label("What about b?").is_none());
    let group = QuestionGroupId::new("qgroup-b").unwrap();
    screen
        .harness
        .state_mut()
        .conversation
        .decisions
        .jump(Target::Group(group));
    screen.harness.run_steps(4);
    screen.harness.get_by_label("What about b?");
}

// Given: questions of an earlier version still waiting, and no question group
// Then: Decisions says where they are
#[test]
fn old_pending_questions_are_told_with_no_group_to_list() {
    let mut screen = decisions(vec![]);
    let wait: LegacyPendingQuestionsEntry =
        view(json!({"thread": "thr-2", "lane": false, "count": 2}));
    screen.shared.lock().unwrap().cache.legacy_questions =
        Some(crate::core_client::cache::LegacyQuestions::Loaded(vec![
            wait,
        ]));
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label_contains("2 unanswered question(s) from before the update");
}

// ---- Screenshots for review --------------------------------------------------------------

/// A window of `width` with nothing but Decisions of thr-1, drawn by the desktop or the Web.
fn alone(width: f32, web: bool, questions: Vec<QuestionView>) -> Screen {
    let size = egui::vec2(width, 900.0);
    let patch = |shared: &mut Shared| {
        shared.cache.at(EventCursor {
            core_epoch: workbench_protocol::wire::InstanceEpoch(1),
            sequence: workbench_protocol::wire::Sequence(0),
        });
        // The fixture names thr-4's lead without marking it as a lane, as the core would.
        shared.cache.threads.get_mut("thr-4").expect("thr-4").lane = true;
        shared.cache.approvals.clear();
        shared.cache.questions.clear();
        for question in questions {
            shared
                .cache
                .questions
                .insert(question.id.to_string(), question);
        }
    };
    if !web {
        let local = super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        );
        let mut screen = screen_from(size, local, patch);
        screen.harness.state_mut().dock = egui_dock::DockState::new(vec![CoreTab::Decisions]);
        screen.harness.run_steps(3);
        return screen;
    }
    let shell = crate::core_client::web_shell::WebShell::default().with_coarse_pointer(true);
    let mut screen = super::web_shell::web_screen_from(size, shell, patch);
    for hash in ["#/t/thr-1", "#/decisions"] {
        let window = screen.harness.state_mut();
        window
            .web_shell_mut()
            .expect("the Web shell")
            .apply_hash(hash);
        screen.harness.run_steps(3);
    }
    screen
}

fn wake_refs() -> QuestionGroupContextView {
    let report = |seq: u64, origin: &str, summary: &str| {
        json!({"claim": {"kind": "lane_report", "lane_id": "lane-4", "seq": seq.to_string()},
            "origin": origin,
            "resolution": {"state": "lane_report", "lane_thread": "thr-4", "status": "ready",
                "summary": summary, "created_at": "1"}})
    };
    view(
        json!({"group": "qgroup-a", "reports": [], "unreadable_reports": 0,
        "unreadable_refs": 0,
        "refs": [report(3, "lead_and_wake", "Redirect tests written"),
            report(4, "wake", "The fixture server is missing"),
            {"claim": {"kind": "reminder", "id": "reminder-1"}, "origin": "wake",
                "resolution": {"state": "reminder", "due_at": "1",
                    "summary": "Check the release branch"}}],
        "wake": {"omitted": 1, "total": 4, "overflow": false, "incomplete": false}}),
    )
}

// Given: the states of Decisions that a review looks at: what woke the asker, a lane's report,
//        an earlier draft and the lines of a jump
// When: they are drawn at two widths by the desktop and by the Web
// Then: each is saved into EVORCH_DECISIONS_CAPTURE
#[test]
#[ignore = "screenshots for review; set EVORCH_DECISIONS_CAPTURE to a directory"]
fn capture_decisions() {
    let dir = std::path::PathBuf::from(
        std::env::var_os("EVORCH_DECISIONS_CAPTURE").expect("EVORCH_DECISIONS_CAPTURE"),
    );
    std::fs::create_dir_all(&dir).unwrap();
    for width in [400.0, 760.0] {
        for (web, renderer) in [(false, "desktop"), (true, "web")] {
            let save = |screen: &mut Screen, state: &str| {
                screen.harness.run_steps(3);
                let name = format!("{state}-{renderer}-{width}.png");
                screen
                    .harness
                    .render()
                    .unwrap()
                    .save(dir.join(name))
                    .unwrap();
            };

            let mut screen = alone(width, web, vec![asked("a", "thr-1", 1)]);
            screen.open("About a");
            answer_all(&mut screen, &json!([]));
            let request = u64::MAX;
            screen
                .shared
                .lock()
                .unwrap()
                .cache
                .question_contexts
                .insert(
                    "qgroup-a".into(),
                    QuestionContext::Loaded {
                        request,
                        context: Box::new(wake_refs()),
                    },
                );
            save(&mut screen, "wake-folded");
            screen
                .harness
                .get_by_label_contains("Woke the lead")
                .click();
            screen.harness.run_steps(8);
            save(&mut screen, "wake-open");

            let core = one_page(vec![attention_group(
                "lane-4",
                vec![blocked("lane-4", "i1", 3)],
            )]);
            let mut screen = alone(width, web, vec![]);
            screen.serve_lanes(&core);
            screen.harness.get_by_label("lane-4").click();
            screen.serve_lanes(&core);
            save(&mut screen, "evidence");

            let mut screen = alone(width, web, super::old_draft::earlier());
            super::old_draft::draft(&mut screen, web, "Keep the old redirect for one release");
            super::old_draft::replace(&mut screen);
            save(&mut screen, "old-draft");
            screen.harness.get_by_label("Copy to reply").click();
            screen.harness.run_steps(3);
            save(&mut screen, "old-draft-copied");

            let mut screen = alone(width, web, vec![]);
            screen.settle();
            screen.jump_to("lane-4");
            save(&mut screen, "jump-unread");

            let core = Core {
                pages: vec![
                    json!({"groups": [attention_group("lane-4", vec![])],
                        "next_after": "lane-4"}),
                    json!({"groups": [attention_group("lane-7", vec![])]}),
                ],
                detail: detail(3),
            };
            let mut screen = alone(width, web, vec![]);
            screen.serve_lanes(&core);
            screen.jump_to("lane-7");
            screen.serve_lanes(&core);
            save(&mut screen, "jump-later-page");
        }
    }
}

/// The clock of the lanes' tick, moved by hand.
fn lanes_by_hand(screen: &mut Screen) -> Arc<Mutex<Duration>> {
    let start = web_time::Instant::now();
    let elapsed = Arc::new(Mutex::new(Duration::ZERO));
    let clock = elapsed.clone();
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .lanes_mut()
        .expect("the lanes feature")
        .set_clock(Clock::from_fn(move || start + *clock.lock().unwrap()));
    elapsed
}

/// The lanes whose detail `asked` reads.
fn details_read(asked: &[LanesQuery]) -> std::collections::BTreeSet<String> {
    asked
        .iter()
        .filter_map(|query| match query {
            LanesQuery::GetLane { lane_id } => Some(lane_id.to_string()),
            _ => None,
        })
        .collect()
}

// Given: the reports of four lanes open, on a first attention page that more lanes follow
// When: one lane's report item leaves its group, with and without the group itself leaving the
//       page, the ticks pass and a fifth report is opened
// Then: that lane's detail is read no more, and the longest open report stays open
#[test]
fn an_item_gone_from_its_lane_gives_up_its_report_read_on_a_partial_list() {
    let still_listed = item(
        "lane-5",
        "other",
        json!({"type": "stop_pending",
            "payload": {"destination_thread": "thr-1", "pending_count": "1"}}),
    );
    for left in [Some(still_listed), None] {
        let page = |second: Option<serde_json::Value>| {
            let mut groups: Vec<_> = ["lane-4", "lane-6", "lane-7", "lane-8"]
                .iter()
                .map(|lane| attention_group(lane, vec![blocked(lane, &format!("i-{lane}"), 3)]))
                .collect();
            groups.extend(second.map(|item| attention_group("lane-5", vec![item])));
            Core {
                pages: vec![json!({"groups": groups, "next_after": "lane-8"})],
                detail: detail(3),
            }
        };
        let mut screen = decisions(vec![]);
        let elapsed = lanes_by_hand(&mut screen);
        let before = page(Some(blocked("lane-5", "i-lane-5", 3)));
        screen.serve_lanes(&before);
        for lane in ["lane-4", "lane-5", "lane-6", "lane-7"] {
            screen.harness.get_by_label(lane).click_accesskit();
            screen.serve_lanes(&before);
        }

        let after = page(left.clone());
        let tick = |screen: &mut Screen| {
            *elapsed.lock().unwrap() += BOARD_TICK;
            details_read(&screen.serve_lanes(&after).0)
        };
        tick(&mut screen);
        let kept = ["lane-4", "lane-6", "lane-7"].map(str::to_owned);
        assert_eq!(tick(&mut screen), kept.clone().into(), "{left:?}");

        screen.harness.get_by_label("lane-8").click_accesskit();
        screen.serve_lanes(&after);
        let mut open: std::collections::BTreeSet<_> = kept.into();
        open.insert("lane-8".to_owned());
        assert_eq!(tick(&mut screen), open, "{left:?}");
    }
}

// Given: a question of the selected thread, shown both as a card of the conversation and as a
//        folded row of Decisions, with a read of it out
// When: the row is opened, and folded and opened again, after and before a read is answered
// Then: each opening reads once, one that finds a read out is followed by one read, and the
//       card drawn every frame reads nothing by itself
#[test]
fn opening_a_row_reads_again_while_the_conversation_shows_the_card() {
    let mut screen = decisions(vec![asked("a", "thr-1", 1)]);
    by_hand(&mut screen);
    let first = reads(&mut screen);
    assert_eq!(groups(&first), ["qgroup-a"]);
    screen.harness.get_by_label("Question for you");

    let followed_once = |screen: &mut Screen, request: u64| {
        answer(screen, "qgroup-a", request, json!([]));
        let sent = reads(screen);
        assert_eq!(groups(&sent), ["qgroup-a"]);
        answer(screen, "qgroup-a", sent[0].1, json!([]));
        assert_eq!(reads(screen), []);
    };
    open_row(&screen, "About a");
    assert_eq!(reads(&mut screen), []);
    assert_eq!(
        screen.harness.get_all_by_label("Question for you").count(),
        2
    );
    followed_once(&mut screen, first[0].1);

    for _ in 0..2 {
        open_row(&screen, "About a");
        assert_eq!(reads(&mut screen), []);
        open_row(&screen, "About a");
        let sent = reads(&mut screen);
        assert_eq!(groups(&sent), ["qgroup-a"]);
        answer(&mut screen, "qgroup-a", sent[0].1, json!([]));
        assert_eq!(reads(&mut screen), []);
    }

    open_row(&screen, "About a");
    assert_eq!(reads(&mut screen), []);
    open_row(&screen, "About a");
    let out = reads(&mut screen);
    open_row(&screen, "About a");
    assert_eq!(reads(&mut screen), []);
    open_row(&screen, "About a");
    assert_eq!(reads(&mut screen), []);
    followed_once(&mut screen, out[0].1);
}
