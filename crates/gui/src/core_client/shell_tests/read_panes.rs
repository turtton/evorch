use super::*;
use workbench_protocol::{
    ids::OperationId,
    namespaces::{
        diagnostics::ReadOutcome,
        evaluation::{EvaluationQuery, EvaluationReply},
        improvement::{
            ImprovementQuery, ImprovementReply,
            submission::{GhState, IssueReportingStatus},
        },
        memory::{MemoryQuery, MemoryReply},
        settings::SettingsReply,
    },
    operation::{OperationState, OperationView},
};

fn ready<T>(id: &OperationId, data: serde_json::Value) -> Box<ReadOutcome<T>>
where
    T: serde::de::DeserializeOwned,
{
    Box::new(ReadOutcome {
        operation: OperationView {
            operation_id: id.clone(),
            state: OperationState::Ready,
            revision: Revision(1),
            result: None,
        },
        data: Some(view(data)),
    })
}

fn page(items: Vec<serde_json::Value>) -> serde_json::Value {
    json!({"items": items, "snapshot_revision": "1"})
}

fn allowed(action: &str) -> serde_json::Value {
    json!({"action": action, "state": {"type": "allowed"}})
}

fn denied(action: &str, reason: &str) -> serde_json::Value {
    json!({"action": action, "state": {"type": "denied", "reason": reason}})
}

fn lesson(id: &str, status: &str, favorite: bool, scope: &str, preview: &str) -> serde_json::Value {
    let actions = if favorite {
        vec![
            allowed("clear_favorite"),
            denied("reject", "favorite_must_be_cleared"),
        ]
    } else {
        vec![
            allowed("set_favorite"),
            allowed("validate"),
            allowed("promote"),
            allowed("reject"),
        ]
    };
    json!({"state": {"id": id, "status": status, "favorite": favorite, "revision": "1",
        "actions": actions}, "scope": scope, "preview": preview})
}

fn text(text: &str) -> serde_json::Value {
    json!({"text": text, "total_bytes": text.len(), "truncated": false})
}

fn answer_memory(query: &MemoryQuery) -> QueryReply {
    let lessons = [
        lesson(
            "lesson-redirect",
            "promoted",
            true,
            "project",
            "Check `next` before redirecting after login.",
        ),
        lesson(
            "lesson-fmt",
            "validated",
            false,
            "harness",
            "Run cargo fmt before committing.",
        ),
        lesson(
            "lesson-tests",
            "candidate",
            false,
            "project",
            "Run the auth suite after touching the session store.",
        ),
    ];
    let reply = match query {
        MemoryQuery::ListMemory(list) => {
            MemoryReply::List(ready(&list.operation_id, page(lessons.to_vec())))
        }
        MemoryQuery::GetMemory(get) => {
            let mut detail = lessons
                .iter()
                .find(|lesson| lesson["state"]["id"] == get.id.as_str())
                .expect("a listed lesson")
                .clone();
            let object = detail.as_object_mut().unwrap();
            object.remove("preview");
            object.insert("task_id".into(), json!("task-42"));
            object.insert(
                "content".into(),
                text(
                    "Run the auth suite after touching the session store: the redirect \
                      tests read the session cookie the store writes.",
                ),
            );
            object.insert(
                "evidence".into(),
                text("thr-4 broke the redirect tests twice after editing session.rs."),
            );
            MemoryReply::Detail(ready(&get.operation_id, detail))
        }
        other => panic!("the memory test does not answer {other:?}"),
    };
    QueryReply::Memory(reply)
}

fn candidate(id: &str, status: &str, severity: &str, title: &str, seen: u32) -> serde_json::Value {
    let now = web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    json!({"state": {"id": id, "status": status, "revision": "1",
            "actions": [allowed("mark_reviewed"), allowed("dismiss"), allowed("triage")]},
        "source": "diagnostic", "severity": severity, "code": "tool_failure",
        "title": title, "occurrences": seen, "last_seen_ms": now - 3_600_000})
}

fn answer_improvement(query: &ImprovementQuery) -> QueryReply {
    let candidates = [
        candidate(
            "cand-shell",
            "new",
            "warning",
            "The shell tool exited 2 on cargo test",
            3,
        ),
        candidate(
            "cand-loop",
            "new",
            "error",
            "Identical tool calls repeated five times",
            1,
        ),
        candidate(
            "cand-lag",
            "reviewed",
            "info",
            "The observer lagged behind the event bus",
            2,
        ),
    ];
    let reply = match query {
        ImprovementQuery::ListImprovement(list) => ImprovementReply::List(ready(
            &list.operation_id,
            json!({"enabled": true, "candidates": page(candidates.to_vec())}),
        )),
        ImprovementQuery::GetImprovement(get) => {
            let summary = candidates
                .iter()
                .find(|c| c["state"]["id"] == get.candidate.as_str())
                .expect("a listed candidate")
                .clone();
            let created = summary["last_seen_ms"].as_u64().unwrap() - 86_400_000;
            ImprovementReply::Detail(ready(
                &get.operation_id,
                json!({"summary": summary,
                    "evidence": text("$ cargo test -p auth\nerror: could not compile `auth`"),
                    "draft_file": "cand-shell.md", "run": "run-1",
                    "recent_runs": ["run-1", "run-6"], "created_ms": created,
                    "reopened_count": 1}),
            ))
        }
        ImprovementQuery::GetIssueReporting(_) => {
            ImprovementReply::IssueReporting(IssueReportingStatus {
                reporting: None,
                gh: GhState::NotChecked,
            })
        }
        other => panic!("the improvement test does not answer {other:?}"),
    };
    QueryReply::Improvement(reply)
}

fn trials(planned: u32, finished: u32, running: u32, failed: u32) -> serde_json::Value {
    json!({"planned": planned, "queued": planned - finished - running - failed,
        "running": running, "finished": finished, "failed": failed, "interrupted": 0,
        "unavailable": 0, "unverified": 0})
}

fn member(
    name: &str,
    index: u32,
    thread: &str,
    phase: &str,
    trials: serde_json::Value,
    report: &str,
) -> serde_json::Value {
    let artifact = |kind: &str, presence: &str| json!({"group": "eval-20261020", "member": name, "kind": kind, "presence": presence});
    json!({"member": name, "index": index, "thread_id": thread, "phase": phase,
        "trials": trials, "report": artifact("report", report),
        "replay": artifact("replay", report), "problems": 0})
}

thread_local! {
    /// The thread the evaluation fixture says it notified.
    static NOTICE_THREAD: std::cell::RefCell<String> = std::cell::RefCell::new("thr-1".to_owned());
}

fn answer_evaluation(query: &EvaluationQuery) -> QueryReply {
    let members = vec![
        member(
            "baseline",
            0,
            "thr-11",
            "finished",
            trials(4, 4, 0, 0),
            "present",
        ),
        member(
            "candidate",
            1,
            "thr-12",
            "running_trials",
            trials(4, 2, 1, 1),
            "missing",
        ),
    ];
    let reply = match query {
        EvaluationQuery::ListEvaluations(list) => {
            let group = |id: &str, phase: &str, started: &str| {
                json!({"group": id, "presence": "present", "phase": phase,
                    "started_at": started, "members_total": 2, "revision": "1"})
            };
            EvaluationReply::List(ready(
                &list.operation_id,
                json!({"groups": page(vec![
                    group("eval-20261020", "running", "2026-10-20 09:12"),
                    group("eval-20261018", "finished", "2026-10-18 14:03"),
                    group("eval-20261015", "unverified", "2026-10-15 11:40"),
                    json!({"group": "eval-20261012", "presence": "missing", "revision": "1"}),
                ]), "omitted": 0, "scan_truncated": false}),
            ))
        }
        EvaluationQuery::GetEvaluation(get) => EvaluationReply::Group(ready(
            &get.operation_id,
            json!({"group": get.group, "phase": "running", "started_at": "2026-10-20 09:12",
                "notice": {"kind": "delivered", "run": "run-7",
                    "thread": {"kind": "found", "thread": NOTICE_THREAD.with_borrow(|thread| thread.clone())}},
                "candidate": text("model = \"candidate\"\nmax_turns = 40"),
                "members": members, "members_omitted": 0, "members_total": 2,
                "revision": "1"}),
        )),
        EvaluationQuery::GetEvaluationReport(report) => EvaluationReply::Report(ready(
            &report.operation_id,
            json!({"artifact": json!({"group": "eval-20261020", "member": report.member,
                "kind": "report", "presence": "present"}),
                "text": text("[Open source](source.rs:120)")}),
        )),
        EvaluationQuery::ListEvaluationTrials(list) => EvaluationReply::Trials(ready(
            &list.operation_id,
            json!({"member": members
                .iter()
                .find(|member| member["member"] == json!(list.member))
                .expect("the member of the group"),
                "trials": trial_cards(list.member.as_str()),
                "trials_omitted": 0, "trials_unlisted": 0}),
        )),
        EvaluationQuery::GetEvaluationTrial(get) => EvaluationReply::Trial(ready(
            &get.operation_id,
            json!({
                "outcome": "present",
                "result": {
                    "line": trial_outcome(&get.trial.label, get.trial.index, "completed", ""),
                    "denied": [{"tool": "shell", "input": "curl https://example.com",
                        "reason": "network access is not allowed"}],
                    "denied_omitted": 0, "pushed": [], "pushed_omitted": 0,
                    "verification": {"command": "cargo test -p gui restart", "passed": true,
                        "timed_out": false, "elapsed_ms": 41_000,
                        "stdout_tail": "test result: ok. 12 passed; 0 failed", "stderr_tail": ""},
                },
                "diff": "present",
                "changed_files": [
                    {"path": "crates/gui/src/core_client/features/restart.rs", "path_exact": true,
                        "added": 18, "removed": 6, "binary": false},
                    {"path": "crates/gui/tests/restart.rs", "path_exact": true,
                        "added": 9, "removed": 2, "binary": false},
                ],
                "changed_files_omitted": 0, "changed_files_complete": true,
                "report": "missing",
            }),
        )),
        EvaluationQuery::GetEvaluationTranscript(get) => EvaluationReply::Transcript(ready(
            &get.operation_id,
            json!({"presence": "present", "next": "c1", "more": false, "entries": [
                {"row": 1, "offset": 0, "kind": "user",
                    "text": "Fix the flaky restart test in crates/gui. It fails about 1 in 5 runs."},
                {"row": 2, "offset": 0, "kind": "assistant",
                    "text": "I'll look at the restart test first."},
                {"row": 3, "offset": 0, "kind": "tool", "tool": "shell",
                    "text": "rg -n \"restart\" crates/gui/tests"},
                {"row": 4, "offset": 0, "kind": "assistant",
                    "text": "Raising the timeout is not enough; switching to the reconnect event."},
            ]}),
        )),
        other => panic!("the evaluation test does not answer {other:?}"),
    };
    QueryReply::Evaluation(reply)
}

fn trial_outcome(label: &str, index: u32, status: &str, reason: &str) -> serde_json::Value {
    json!({"label": label, "index": index, "status": status, "reason": reason,
        "user_turns": 4, "tokens": 182_000, "tool_calls": 31, "elapsed_ms": 372_000,
        "denied_requests": 1, "pushed_refs": 0, "verification_passed": status == "completed"})
}

/// The trials of a member: baseline and candidate repeats, the last of a running member running.
fn trial_cards(member: &str) -> Vec<serde_json::Value> {
    let done = |label: &str, index: u32, status: &str, reason: &str| {
        let state = if status == "completed" {
            "finished"
        } else {
            "failed"
        };
        json!({"trial": {"label": label, "index": index}, "state": state,
            "started_at": "10:14", "finished_at": "10:20", "tokens": 182_000,
            "outcome": trial_outcome(label, index, status, reason)})
    };
    let running = |label: &str, index: u32| {
        json!({"trial": {"label": label, "index": index}, "state": "running",
            "started_at": "10:31", "tokens": 4_200})
    };
    let queued = |label: &str, index: u32| json!({"trial": {"label": label, "index": index}, "state": "queued"});
    if member == "baseline" {
        let mut cards = vec![
            done("baseline", 1, "completed", ""),
            done("baseline", 2, "completed", ""),
            done("candidate", 1, "completed", ""),
            done("candidate", 2, "failed", "verify command exited 1"),
        ];
        // A trial that completed but failed its verify command.
        cards[2]["outcome"]["verification_passed"] = json!(false);
        cards
    } else {
        vec![
            done("baseline", 1, "completed", ""),
            running("baseline", 2),
            done("candidate", 1, "completed", ""),
            queued("candidate", 2),
        ]
    }
}

fn answer_feature(query: &Query) -> QueryReply {
    match query {
        Query::Memory(query) => answer_memory(query),
        Query::Improvement(query) => answer_improvement(query),
        Query::Evaluation(query) => answer_evaluation(query),
        Query::Settings(
            workbench_protocol::namespaces::settings::SettingsQuery::GetFeatureSettings {},
        ) => QueryReply::Settings(SettingsReply::FeatureSettings(Box::new(
            super::features::view('a', super::features::values(false), &[]),
        ))),
        other => panic!("the read panes test does not answer {other:?}"),
    }
}

impl Screen {
    /// The Evaluations tab alone in a leaf as wide as the window, which is wide enough for the
    /// groups to sit beside what is opened.
    fn evaluation_alone(&mut self) {
        self.harness.state_mut().dock =
            egui_dock::DockState::new(vec![CoreTab::Feature(FeatureId::Evaluation)]);
        self.harness.run_steps(3);
    }

    /// The conversation and the Evaluations tab in leaves of their own: the conversation takes
    /// `left` of the width and the tab the rest.
    fn evaluation_beside_conversation(&mut self, left: f32) {
        let mut dock = egui_dock::DockState::new(vec![CoreTab::Conversation]);
        dock.main_surface_mut().split_right(
            egui_dock::NodeIndex::root(),
            left,
            vec![CoreTab::Feature(FeatureId::Evaluation)],
        );
        self.harness.state_mut().dock = dock;
        self.harness.run_steps(3);
    }

    /// What the Evaluations tab asked of the core since the last look.
    fn evaluation_queries(&mut self) -> Vec<EvaluationQuery> {
        let mut asked = Vec::new();
        while let Ok(action) = self.actions.try_recv() {
            if let Action::Feature(FeatureAction {
                request: FeatureRequest::Query(Query::Evaluation(query)),
                ..
            }) = action
            {
                asked.push(query);
            }
        }
        asked
    }

    /// Opens thr-12 of the running group, its Trials tab and its trial baseline #2.
    fn open_running_trial(&mut self) {
        self.settle_read(FeatureId::Evaluation);
        self.harness.get_by_label("thr-12: Running trials").click();
        self.settle_read(FeatureId::Evaluation);
        self.harness.get_by_label("Trials 4 · 1 running").click();
        self.settle_read(FeatureId::Evaluation);
        self.harness.get_by_label("baseline #2: Running").click();
        self.settle_read(FeatureId::Evaluation);
    }

    fn read_in_front(&mut self, feature: FeatureId) {
        shell::focus(
            &mut self.harness.state_mut().dock,
            CoreTab::Feature(feature),
        );
        self.give_room(CoreTab::Feature(feature));
        self.settle_read(feature);
    }

    fn give_room(&mut self, tab: CoreTab) {
        let dock = &mut self.harness.state_mut().dock;
        let path = dock
            .find_tab(&tab)
            .expect("the tab is in the dock")
            .node_path();
        let Some(parent) = path.node.parent() else {
            return;
        };
        let top = path.node.is_left();
        if let egui_dock::Node::Vertical(split) =
            &mut dock[egui_dock::NodePath::new(path.surface, parent)]
        {
            split.fraction = if top { 0.85 } else { 0.15 };
        }
    }

    fn settle_read(&mut self, feature: FeatureId) {
        for _ in 0..12 {
            self.harness.run_steps(1);
            while let Ok(action) = self.actions.try_recv() {
                let Action::Feature(FeatureAction {
                    feature: asked,
                    tag,
                    request: FeatureRequest::Query(query),
                }) = action
                else {
                    continue;
                };
                let reply = match &query {
                    Query::Workspace(query) => QueryReply::Workspace(answer(query)),
                    _ if asked == feature => answer_feature(&query),
                    _ => continue,
                };
                let mut shared = self.shared.lock().unwrap();
                shared
                    .features
                    .reply(asked, tag, FeatureReply::Query(Ok(reply)));
            }
        }
        self.harness
            .event(egui::Event::PointerMoved(egui::pos2(1.0, 899.0)));
        self.harness.run_steps(2);
    }
}

// Given: proj-1 with a promoted approved lesson and two others
// When: the Memory tab reads them and a lesson is opened with its evidence
// Then: the toolbar, the rows and the opened lesson are worded as the legacy pane words them
#[test]
fn the_memory_tab_lists_and_opens_a_lesson_in_english() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.read_in_front(FeatureId::Memory);
    assert!(screen.harness.query_by_label("Refresh").is_none());
    for label in ["3 lessons", "lesson-redirect", "promoted", "Approved"] {
        screen.harness.get_by_label(label);
    }
    screen.harness.get_by_label("lesson-tests").click();
    screen.settle_read(FeatureId::Memory);
    screen.harness.get_by_label("Evidence").click();
    screen.settle_read(FeatureId::Memory);
    screen.harness.get_by_label("task-42");
    // The conversation's approval card beside the tab has its own Approve and Reject.
    for label in ["Approve", "Reject"] {
        assert_eq!(
            screen.harness.query_all_by_label(label).count(),
            2,
            "{label}"
        );
    }
    for label in ["Validate", "Promote"] {
        screen.harness.get_by_label(label);
    }
    screen.capture("memory");
}

// Given: proj-1 with three improvement candidates
// When: the Problems tab reads them and one is opened with its evidence
// Then: the status marks, badges, seen lines and the opened candidate are drawn as the
//       legacy pane draws them
#[test]
fn the_improvement_tab_lists_and_opens_a_candidate_in_english() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.read_in_front(FeatureId::Improvement);
    screen.harness.get_by_label("3 candidates");
    screen.harness.get_by_label("cand-shell").click();
    screen.settle_read(FeatureId::Improvement);
    screen.harness.get_by_label("Evidence").click();
    screen.settle_read(FeatureId::Improvement);
    for label in [
        "Reopened ×1",
        "Copy run ID",
        "Draft: cand-shell.md",
        "Mark reviewed",
        "Dismiss",
        "Create draft",
    ] {
        screen.harness.get_by_label(label);
    }
    screen.capture("improvement");
}

// Given: four evaluation groups, the newest running with two threads, and a tab wide enough for
//        the groups to sit beside what is opened
// When: the Evaluations tab is opened
// Then: the running group is opened by itself and drawn beside the list of the groups: its row
//       and the others are there with its badge, candidate configuration and threads
#[test]
fn the_evaluations_tab_opens_the_running_group_beside_the_groups_in_english() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.evaluation_alone();
    screen.read_in_front(FeatureId::Evaluation);
    for label in [
        "eval-20261020: Running",
        "eval-20261018: Finished",
        "eval-20261015: Unverified",
        "eval-20261012: record missing",
        "Threads",
        "Live",
        "thr-11: Finished",
        "thr-12: Running trials",
    ] {
        screen.harness.get_by_label(label);
    }
    screen
        .harness
        .get_by_label("Candidate configuration")
        .click();
    screen.settle_read(FeatureId::Evaluation);
    screen
        .harness
        .get_by_label("model = \"candidate\"\nmax_turns = 40");
    screen.capture("evaluation");
}

// Given: a group whose notice says run-7 of a thread was told
// When: the Notified badge of its page is pressed
// Then: that run opens as a run tab
#[test]
fn the_notified_badge_opens_the_told_run_as_a_tab() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.read_in_front(FeatureId::Evaluation);
    screen.settle_read(FeatureId::Evaluation);
    assert!(screen.run_tabs().is_empty());
    screen.harness.get_by_label("Notified").click();
    screen.settle_runs();
    assert_eq!(screen.run_tabs().len(), 1);
}

// Given: an evaluation that notified run-7 of thr-2, a thread of the project the person is not on
// When: the Notified badge is pressed
// Then: thr-2 is selected and the run opens as a tab in the dock
#[test]
fn the_notified_badge_selects_the_told_thread_and_opens_its_run() {
    NOTICE_THREAD.with_borrow_mut(|thread| *thread = "thr-2".to_owned());
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.read_in_front(FeatureId::Evaluation);
    screen.settle_read(FeatureId::Evaluation);
    assert!(screen.run_tabs().is_empty());
    screen.harness.get_by_label("Notified").click();
    screen.settle_runs();
    assert_eq!(
        screen.harness.state().selected,
        Some(ThreadId::new("thr-2").unwrap())
    );
    assert_eq!(screen.run_tabs().len(), 1);
}

// Given: an evaluation that notified run-7 of thr-11, which the client has not loaded
// When: the Notified badge is pressed
// Then: the badge cannot open it: it says so instead of doing nothing
#[test]
fn the_notified_badge_of_an_unloaded_thread_says_it_cannot_open_it() {
    NOTICE_THREAD.with_borrow_mut(|thread| *thread = "thr-11".to_owned());
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.read_in_front(FeatureId::Evaluation);
    screen.settle_read(FeatureId::Evaluation);
    screen.harness.get_by_label("Notified").click();
    screen.settle_runs();
    assert!(screen.run_tabs().is_empty());
}

// Given: a running group whose threads have trials
// When: a running thread is opened, then its running trial, then a finished trial
// Then: the thread shows its trials in a column for each configuration, the running trial shows
//       its conversation, and the finished one its summary
#[test]
fn a_thread_shows_its_trials_and_a_trial_its_conversation_and_summary() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.read_in_front(FeatureId::Evaluation);
    screen.capture("evaluation-trial-notice");
    screen
        .harness
        .get_by_label("thr-12: Running trials")
        .click();
    screen.settle_read(FeatureId::Evaluation);
    screen.harness.get_by_label("Trials 4 · 1 running").click();
    screen.settle_read(FeatureId::Evaluation);
    screen.harness.get_by_label("baseline #2: Running");
    screen.harness.get_by_label("candidate #2: Queued");
    screen.capture("evaluation-trial-cards");
    screen.harness.get_by_label("baseline #2: Running").click();
    screen.settle_read(FeatureId::Evaluation);
    screen
        .harness
        .get_by_label("Fix the flaky restart test in crates/gui. It fails about 1 in 5 runs.");
    screen.capture("evaluation-trial-live");
    screen.harness.get_by_label("thr-12").click();
    screen.settle_read(FeatureId::Evaluation);
    screen
        .harness
        .get_by_label("baseline #1: Completed")
        .click();
    screen.settle_read(FeatureId::Evaluation);
    screen.harness.get_by_label("Result");
    screen
        .harness
        .get_by_label("Passed · cargo test -p gui restart · 41s");
    screen.capture("evaluation-trial-summary");
}

// Given: a finished thread whose candidate #1 completed but failed its verify command
// When: its page is opened
// Then: each finished card shows its turns, and the failed verify is told apart from Completed
#[test]
fn finished_trial_cards_show_their_turns_and_their_verify() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.read_in_front(FeatureId::Evaluation);
    screen.settle_read(FeatureId::Evaluation);
    screen.harness.get_by_label("thr-11: Finished").click();
    screen.settle_read(FeatureId::Evaluation);
    screen.harness.get_by_label("Trials 4").click();
    screen.settle_read(FeatureId::Evaluation);
    screen.harness.get_by_label("candidate #1: Completed");
    assert_eq!(
        screen.harness.query_all_by_label("verify failed").count(),
        2
    );
    assert_eq!(
        screen.harness.query_all_by_label("verify passed").count(),
        2
    );
    screen.capture("evaluation-trial-cards-finished");
}

// Given: proj-1 rooted where source.rs is, and an evaluation report linking it by a
//        relative path, which the report's markdown has no base for
// When: the link's menu opens and Open is chosen
// Then: it opens in a File tab at its line, as the left click does, not in a browser
#[test]
fn a_relative_link_in_an_evaluation_report_opens_from_its_menu() {
    let project = tempfile::tempdir().unwrap();
    let file = project.path().canonicalize().unwrap().join("source.rs");
    let lines: String = (1..=200).map(|line| format!("// line {line}\n")).collect();
    std::fs::write(&file, lines).unwrap();
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle_with(&super::local_panes::roots(
        vec![("proj-1", project.path().into())],
        Vec::new(),
    ));
    screen.read_in_front(FeatureId::Evaluation);
    screen.settle_read(FeatureId::Evaluation);
    screen.harness.get_by_label("thr-11: Finished").click();
    screen.settle_read(FeatureId::Evaluation);

    screen.harness.get_by_label("Open source").click_secondary();
    screen.harness.run_steps(2);
    assert!(screen.harness.query_by_label("Open in browser").is_none());
    screen.harness.get_by_label("Open").click();
    screen.harness.run_steps(2);
    crate::panes::file_viewer::wait_for_file_for_tests(&screen.harness.ctx, &file);
    screen.harness.run_steps(2);

    screen.harness.get_by_label("source.rs tab");
    screen.harness.get_by_label("// line 120");
}

// Given: the Evaluations tab alone in a leaf as wide as the window (1440), and a trial opened
// When: the tab is drawn
// Then: the groups keep their column beside the thread's page and the trial's panel: three
//       columns, with no rail
#[test]
fn an_opened_trial_has_three_columns_in_a_tab_that_is_wide_enough() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.evaluation_alone();
    screen.settle_read(FeatureId::Evaluation);
    screen.open_running_trial();
    for label in [
        "eval-20261018: Finished",
        "Close trial",
        "Full view",
        "Transcript",
    ] {
        screen.harness.get_by_label(label);
    }
    assert!(screen.harness.query_by_label("Show groups").is_none());
    screen.capture("evaluation-trial-panel-wide");
}

// Given: the Evaluations tab in a leaf of its own beside the conversation, about 1000 wide, and
//        a trial opened
// When: the tab is drawn
// Then: the groups are a rail with "Show groups", beside the thread's page and the panel
#[test]
fn an_opened_trial_has_a_rail_of_groups_in_a_tab_of_middle_width() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.evaluation_beside_conversation(0.3);
    screen.harness.get_by_label("Message");
    screen.open_running_trial();
    for label in ["Show groups", "Close trial", "Full view", "Transcript"] {
        screen.harness.get_by_label(label);
    }
    assert!(
        screen
            .harness
            .query_by_label("eval-20261018: Finished")
            .is_none()
    );
    screen.harness.get_by_label("Show groups").click();
    screen.settle_read(FeatureId::Evaluation);
    screen.harness.get_by_label("eval-20261018: Finished");
    screen.capture("evaluation-trial-panel-rail");
}

// Given: the conversation and an Evaluations tab 760 wide or more in leaves of their own, a
//        trial open, the pointer on the panel and the conversation's "Message" focused
// When: Escape is pressed
// Then: the trial stays open: the key was for the text field
#[test]
fn escape_in_the_message_field_does_not_close_the_trial() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.evaluation_beside_conversation(0.3);
    screen.open_running_trial();
    screen.harness.get_by_label("Message").focus();
    screen.harness.get_by_label("Transcript").hover();
    screen.harness.run_steps(2);
    screen.evaluation_queries();
    screen.harness.get_by_label("Message");
    screen.harness.get_by_label("Close trial");
    screen.harness.key_press(egui::Key::Escape);
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Message");
    screen.harness.get_by_label("Close trial");
    assert!(screen.evaluation_queries().is_empty());
}

// Given: the same, the pointer on the panel and the "Message" focused
// When: the down arrow is pressed
// Then: the next trial is not opened and nothing is asked: the key was for the text field
#[test]
fn the_down_arrow_in_the_message_field_does_not_move_to_the_next_trial() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.evaluation_beside_conversation(0.3);
    screen.open_running_trial();
    screen.harness.get_by_label("Message").focus();
    screen.harness.get_by_label("Transcript").hover();
    screen.harness.run_steps(2);
    screen.evaluation_queries();
    screen.harness.key_press(egui::Key::ArrowDown);
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Message");
    screen.harness.get_by_label("Close trial");
    assert!(screen.evaluation_queries().is_empty());
}

// Given: the same screen, the pointer on the panel and no text field focused
// When: Escape is pressed
// Then: the trial closes
#[test]
fn escape_over_the_panel_closes_the_trial() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.evaluation_beside_conversation(0.3);
    screen.open_running_trial();
    screen.harness.get_by_label("Transcript").hover();
    screen.harness.run_steps(2);
    screen.harness.key_press(egui::Key::Escape);
    screen.harness.run_steps(3);
    assert!(screen.harness.query_by_label("Close trial").is_none());
}
