//! The evaluations that name the selected thread, in the default dock's Subagents band: they
//! are read from the first display of the thread with nothing visited, a member whose thread is
//! exactly the selected one is offered next to the finished runs and opens under the band with
//! its report, and what the reading could not confirm is said. The core is a script that answers
//! what the Evaluation feature asks.
use super::band::bare_window;
use super::*;
use egui::vec2;
use egui_kittest::kittest::Queryable;
use workbench_protocol::{
    ids::OperationId,
    namespaces::diagnostics::ReadOutcome,
    namespaces::evaluation::{
        EvaluationGroupDetail, EvaluationGroupSummary, EvaluationList, EvaluationQuery,
        EvaluationReply, EvaluationReportText,
    },
    operation::{OperationState, OperationView},
    views::Page,
    wire::Revision,
};

const KIDS: [(&str, &str); 2] = [("run-1-a", "running"), ("run-1-d", "done")];
const FINISHED_AND_EVALS: &str = "Finished subagents: 1, 1 unread; Evaluations: 1";

/// A scripted core of the evaluation area: its groups newest first, each with its members as
/// (member, thread), and the groups it cannot read.
#[derive(Default)]
struct Evals {
    groups: Vec<(&'static str, Vec<(&'static str, &'static str)>)>,
    unreadable: Vec<&'static str>,
    asked: Vec<FeatureRequest>,
}

fn ready(id: &OperationId) -> OperationView {
    OperationView {
        operation_id: id.clone(),
        state: OperationState::Ready,
        revision: Revision(1),
        result: None,
    }
}

fn artifact(group: &str, member: &str, kind: &str) -> serde_json::Value {
    json!({"group": group, "member": member, "kind": kind, "presence": "present"})
}

impl Evals {
    fn answer(&mut self, request: &FeatureRequest) -> FeatureReply {
        let FeatureRequest::Query(Query::Evaluation(query)) = request else {
            panic!("the evaluation feature asked {request:?}");
        };
        let reply = match query {
            EvaluationQuery::ListEvaluations(list) => {
                let items = self
                    .groups
                    .iter()
                    .map(|(group, members)| {
                        view::<EvaluationGroupSummary>(json!({
                            "group": group, "presence": "present", "phase": "finished",
                            "started_at": "2026-10-20", "members_total": members.len(),
                            "revision": "1",
                        }))
                    })
                    .collect();
                EvaluationReply::List(Box::new(ReadOutcome {
                    operation: ready(&list.operation_id),
                    data: Some(EvaluationList {
                        groups: Page {
                            items,
                            next_cursor: None,
                            snapshot_revision: Revision(1),
                        },
                        omitted: 0,
                        scan_truncated: false,
                        problem: None,
                    }),
                }))
            }
            EvaluationQuery::GetEvaluation(get) => {
                let group = get.group.as_str();
                if self.unreadable.contains(&group) {
                    return FeatureReply::Query(Err(FeatureError::new("the group is gone")));
                }
                let members = &self
                    .groups
                    .iter()
                    .find(|(name, _)| *name == group)
                    .expect("the feature asked for a group the core listed")
                    .1;
                let members: Vec<_> = members
                    .iter()
                    .enumerate()
                    .map(|(index, (member, thread))| {
                        json!({
                            "member": member, "index": index, "thread_id": thread,
                            "phase": "finished",
                            "trials": {"planned": 2, "queued": 0, "running": 0, "finished": 2,
                                "failed": 0, "interrupted": 0, "unavailable": 0, "unverified": 0},
                            "report": artifact(group, member, "report"),
                            "replay": {"group": group, "member": member, "kind": "replay",
                                "presence": "missing"},
                            "problems": 0,
                        })
                    })
                    .collect();
                EvaluationReply::Group(Box::new(ReadOutcome {
                    operation: ready(&get.operation_id),
                    data: Some(view::<EvaluationGroupDetail>(json!({
                        "group": group, "phase": "finished", "started_at": "2026-10-20",
                        "members": members, "members_omitted": 0,
                        "members_total": members.len(), "revision": "1",
                    }))),
                }))
            }
            EvaluationQuery::GetEvaluationReport(get) => {
                let text = format!(
                    "report of {} in {}",
                    get.member.as_str(),
                    get.group.as_str()
                );
                EvaluationReply::Report(Box::new(ReadOutcome {
                    operation: ready(&get.operation_id),
                    data: Some(view::<EvaluationReportText>(json!({
                        "artifact": artifact(get.group.as_str(), get.member.as_str(), "report"),
                        "text": {"text": text, "total_bytes": text.len(), "truncated": false},
                    }))),
                }))
            }
            other => panic!("the evaluation feature asked {other:?}"),
        };
        FeatureReply::Query(Ok(QueryReply::Evaluation(reply)))
    }

    fn lists(&self) -> usize {
        self.asked
            .iter()
            .filter(|request| {
                matches!(
                    request,
                    FeatureRequest::Query(Query::Evaluation(EvaluationQuery::ListEvaluations(_)))
                )
            })
            .count()
    }

    fn groups_read(&self) -> Vec<String> {
        self.asked
            .iter()
            .filter_map(|request| match request {
                FeatureRequest::Query(Query::Evaluation(EvaluationQuery::GetEvaluation(get))) => {
                    Some(get.group.to_string())
                }
                _ => None,
            })
            .collect()
    }

    fn reports(&self) -> Vec<String> {
        self.asked
            .iter()
            .filter_map(|request| match request {
                FeatureRequest::Query(Query::Evaluation(EvaluationQuery::GetEvaluationReport(
                    get,
                ))) => Some(format!("{}/{}", get.group.as_str(), get.member.as_str())),
                _ => None,
            })
            .collect()
    }
}

impl Screen {
    /// Settles the window and answers what the evaluation feature asks until it asks no more.
    fn serve_evals(&mut self, core: &mut Evals) {
        self.serve_evals_of(core, &KIDS);
    }

    fn serve_evals_of(&mut self, core: &mut Evals, kids: &[(&str, &str)]) {
        for _ in 0..16 {
            let mut answered = false;
            for action in self.list_kids(kids) {
                let Action::Feature(FeatureAction {
                    feature: FeatureId::Evaluation,
                    tag,
                    request,
                }) = action
                else {
                    continue;
                };
                let reply = core.answer(&request);
                core.asked.push(request);
                self.shared
                    .lock()
                    .unwrap()
                    .features
                    .reply(FeatureId::Evaluation, tag, reply);
                answered = true;
            }
            if !answered {
                return;
            }
        }
        panic!("the evaluation feature kept asking");
    }
}

fn two_groups() -> Evals {
    Evals {
        groups: vec![
            ("g-1", vec![("m-1", "thr-1"), ("m-2", "thr-9")]),
            ("g-2", vec![("m-1", "thr-10"), ("m-2", "thr-1x")]),
        ],
        ..Evals::default()
    }
}

// Given: the default dock on thr-1, with a running and a done subagent, and two evaluation
//        groups of which one member is thr-1's and others only look like it; the Evaluations
//        tab was never visited
// When: the window is drawn until nothing more is asked
// Then: one list and each group were read, once; the dropdown counts the one evaluation beside
//       the finished run; no tab opened and nothing was asked of the Evaluations list's own page
#[test]
fn the_evaluations_of_the_thread_are_read_once_and_counted_in_the_band() {
    let mut screen = bare_window(vec2(1440.0, 900.0), 256, &KIDS);
    let mut core = two_groups();
    screen.serve_evals(&mut core);
    assert_eq!(core.lists(), 1);
    assert_eq!(core.groups_read(), ["g-1", "g-2"]);
    assert!(
        core.reports().is_empty(),
        "a report is read when it is opened"
    );
    screen.harness.get_by_label(FINISHED_AND_EVALS);
    assert!(screen.run_tabs().is_empty());

    screen.harness.run_steps(10);
    screen.serve_evals(&mut core);
    assert_eq!(core.asked.len(), 3, "frames ask for nothing more");
}

// Given: the band with its one evaluation of thr-1
// When: the dropdown is opened and the evaluation picked, then closed again
// Then: its report is read once, under the band with its name, the progress of the member, what
//       the reading looked at and where the rest is; closing it leaves the band as it was
#[test]
fn a_picked_evaluation_opens_under_the_band_with_its_report_and_what_was_looked_at() {
    let mut screen = bare_window(vec2(1440.0, 900.0), 256, &KIDS);
    let mut core = two_groups();
    screen.serve_evals(&mut core);

    screen.harness.get_by_label(FINISHED_AND_EVALS).click();
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_label("Evaluation g-1 · m-1, Finished")
        .click();
    screen.serve_evals(&mut core);
    assert_eq!(core.reports(), ["g-1/m-1"]);
    screen.harness.get_by_label("Evaluation g-1 · m-1");
    screen.harness.get_by_label("2 of 2 trials finished");
    screen.harness.get_by_label("Checked 2 groups.");
    screen
        .harness
        .get_by_label("Every evaluation, of any thread, is in the Evaluations tab.");
    assert!(
        screen
            .harness
            .query_by_label_contains("report of m-1 in g-1")
            .is_some(),
        "the report text is shown"
    );
    assert!(screen.run_tabs().is_empty());
    screen.capture("subagent-band-evaluation");

    screen.harness.get_by_label("Close").click();
    screen.serve_evals(&mut core);
    assert!(
        screen
            .harness
            .query_by_label("Every evaluation, of any thread, is in the Evaluations tab.")
            .is_none()
    );
    screen.harness.get_by_label(FINISHED_AND_EVALS);
    assert_eq!(core.reports().len(), 1);
}

// Given: a group the core cannot read, and no member of thr-1 in the one it can
// When: the dropdown is opened
// Then: it says what was checked and what was not confirmed, and never that thr-1 has none
#[test]
fn what_could_not_be_read_is_said_and_nothing_is_declared_missing() {
    let mut screen = bare_window(vec2(1440.0, 900.0), 256, &KIDS);
    let mut core = Evals {
        groups: vec![
            ("g-1", vec![("m-1", "thr-9")]),
            ("g-2", vec![("m-1", "thr-1")]),
        ],
        unreadable: vec!["g-2"],
        ..Evals::default()
    };
    screen.serve_evals(&mut core);
    screen
        .harness
        .get_by_label("Finished subagents: 1, 1 unread")
        .click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label(
        "Checked 1 group. Not confirmed: 1 group failed to load. Others of this thread may exist.",
    );
    assert!(screen.harness.query_by_label_contains("None of").is_none());
    screen.harness.get_by_label("Check evaluations again");
}

// Given: the band, whose evaluations were read
// When: Check evaluations again is pressed, then another thread and thr-1 again are shown
// Then: each of the three readings is one list and the groups under it, and the other thread
//       shows none of thr-1's evaluations
#[test]
fn the_evaluations_are_read_again_only_when_asked_or_when_the_thread_is_shown_anew() {
    let mut screen = bare_window(vec2(1440.0, 900.0), 256, &KIDS);
    let mut core = two_groups();
    screen.serve_evals(&mut core);

    screen.harness.get_by_label(FINISHED_AND_EVALS).click();
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_label("Check evaluations again")
        .click();
    screen.serve_evals(&mut core);
    assert_eq!(core.lists(), 2);
    assert_eq!(core.groups_read().len(), 4);

    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    screen.serve_evals(&mut core);
    assert_eq!(core.lists(), 3);
    assert!(screen.harness.query_by_label(FINISHED_AND_EVALS).is_none());
    screen.harness.get_by_label("Fix login redirect").click();
    screen.serve_evals(&mut core);
    assert_eq!(core.lists(), 4);
    assert_eq!(core.groups_read().len(), 8);
    screen.harness.get_by_label(FINISHED_AND_EVALS);
}

// Given: a window as wide as a Subagents tab wider than 760 points needs
// When: the band is drawn
// Then: the evaluation is a chip of the row with the same accessible name, how far the reading
//       came stands beside it, and picking it opens it
#[test]
fn wide_the_evaluation_is_a_chip_of_the_row() {
    let mut screen = bare_window(vec2(3300.0, 1200.0), 256, &KIDS);
    let mut core = two_groups();
    screen.serve_evals(&mut core);
    assert!(screen.harness.query_by_label(FINISHED_AND_EVALS).is_none());
    screen.harness.get_by_label("checked 2 group(s)");
    screen
        .harness
        .get_by_label("Evaluation g-1 · m-1, Finished")
        .click();
    screen.serve_evals(&mut core);
    assert_eq!(core.reports(), ["g-1/m-1"]);
}

// Given: a thread with a running subagent and no finished one, whose evaluations were read
//        only in part (one group could not be read) and none of the thread's was found
// When: the dropdown is opened, the core is mended and Check evaluations again is pressed
// Then: the band is there all the same, says what was checked and what was not confirmed
//       (never that none exists), and after the second reading the evaluation is offered
#[test]
fn with_no_finished_run_and_no_match_the_band_still_says_what_was_checked_and_reads_again() {
    const RUNNING_ONLY: [(&str, &str); 1] = [("run-1-a", "running")];
    let mut screen = bare_window(vec2(1440.0, 900.0), 256, &RUNNING_ONLY);
    let mut core = Evals {
        groups: vec![
            ("g-1", vec![("m-1", "thr-9")]),
            ("g-2", vec![("m-1", "thr-1")]),
        ],
        unreadable: vec!["g-2"],
        ..Evals::default()
    };
    screen.serve_evals_of(&mut core, &RUNNING_ONLY);
    assert_eq!(core.lists(), 1);
    assert!(
        screen
            .harness
            .query_by_label_contains("Finished subagents")
            .is_none()
    );
    screen.harness.get_by_label("Evaluations: 0").click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label(
        "Checked 1 group. Not confirmed: 1 group failed to load. Others of this thread may exist.",
    );
    assert!(screen.harness.query_by_label_contains("None of").is_none());

    core.unreadable.clear();
    screen
        .harness
        .get_by_label("Check evaluations again")
        .click();
    screen.serve_evals_of(&mut core, &RUNNING_ONLY);
    assert_eq!(core.lists(), 2);
    screen.harness.get_by_label("Evaluations: 1");
}
