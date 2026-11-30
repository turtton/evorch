//! The Shell jobs and Working note tabs beside Subagents, drawn by the whole window: the
//! execution feature reads for them whichever of its tabs is in front, and each tab draws
//! only what belongs to the selected thread.
use workbench_protocol::namespaces::{
    ExecutionQuery, ExecutionReply,
    execution::shell::{ShellJobView, ShellOutput},
};

use super::local_panes::roots;
use super::*;
use crate::panes::file_viewer::wait_for_file_for_tests;

fn job(thread: &str, run: &str, uid: &str, command: &str) -> ShellJobView {
    view(
        json!({"thread": thread, "run": run, "job_uid": uid, "handle": "job-1",
        "source_call_id": null, "command": command, "state": "running", "exit_code": null}),
    )
}

fn thread_execution(ledger: Option<serde_json::Value>) -> ExecutionReply {
    let mut body = json!({"thread": "thr-1", "root_run": "run-1"});
    if let Some(ledger) = ledger {
        body["ledger"] = ledger;
    }
    ExecutionReply::ThreadExecution(Box::new(view(body)))
}

impl Screen {
    /// Settles the window, answering the execution feature's reads with `answer` (a read it
    /// returns nothing for stays unanswered) until none is left; returns what was asked.
    fn serve_execution(
        &mut self,
        answer: &dyn Fn(&ExecutionQuery) -> Option<ExecutionReply>,
    ) -> Vec<ExecutionQuery> {
        self.serve_execution_with(&|_, _| (), answer)
    }

    /// [`Self::serve_execution`], with each workspace answer changed by `patch` first.
    fn serve_execution_with(
        &mut self,
        patch: &dyn Fn(&WorkspaceQuery, &mut WorkspaceReply),
        answer: &dyn Fn(&ExecutionQuery) -> Option<ExecutionReply>,
    ) -> Vec<ExecutionQuery> {
        let mut asked = Vec::new();
        for _ in 0..8 {
            self.harness.run_steps(2);
            let mut answered = false;
            for action in self.settle_with(patch) {
                let Action::Feature(FeatureAction {
                    feature: FeatureId::Execution,
                    tag,
                    request: FeatureRequest::Query(Query::Execution(query)),
                }) = action
                else {
                    continue;
                };
                if let Some(reply) = answer(&query) {
                    let reply = FeatureReply::Query(Ok(QueryReply::Execution(reply)));
                    let mut shared = self.shared.lock().unwrap();
                    shared.features.reply(FeatureId::Execution, tag, reply);
                    answered = true;
                }
                asked.push(query);
            }
            if !answered {
                break;
            }
        }
        self.harness.run_steps(2);
        asked
    }

    /// Opens `label` from ⚙ → Panels, as the tabs past the edge of a narrow tab bar are.
    fn open_from_panels(&mut self, label: &str) {
        self.harness.get_by_label("⚙").click();
        self.harness.run_steps(2);
        self.harness.get_by_label("Panels").click();
        self.harness.run_steps(2);
        self.harness.get_by_label(label).click();
        self.harness.run_steps(2);
    }

    fn tab_left(&self, label: &str) -> f32 {
        self.harness.get_by_label(label).rect().left()
    }
}

// Given: the default window on thr-1
// When: the right-hand top tab bar is read
// Then: Subagents, Shell jobs, Working note and Teams follow each other under the short
//       titles Agents, Jobs and Note (the whole names stay the tabs' accessible names and
//       their tooltips), the first two fit the column and the third starts in it, and
//       Subagents is in front
#[test]
fn the_right_hand_area_opens_with_subagents_shell_jobs_working_note_and_teams() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.serve_execution(&|_| None);

    let subagents = screen.tab_left("Subagents(0) tab");
    let shell_jobs = screen.tab_left("Shell jobs tab");
    let note = screen.tab_left("Working note tab");
    let teams = screen.tab_left("Teams tab");
    assert!(subagents < shell_jobs && shell_jobs < note && note < teams);
    let window_right = 1440.0;
    let jobs_right = screen.harness.get_by_label("Shell jobs tab").rect().right();
    assert!(jobs_right <= window_right, "Jobs sticks out: {jobs_right}");
    assert!(note < window_right, "Note starts past the column: {note}");
    screen.harness.get_by_label("Shell jobs tab").hover();
    screen.harness.run_steps(60);
    screen.harness.get_by_label("Shell jobs");
    assert_eq!(
        screen.front_of_leaf(CoreTab::Feature(FeatureId::Execution)),
        CoreTab::Feature(FeatureId::Execution)
    );
}

// Given: thr-1 has a shell job and thr-2 another, and the core has not listed any run
// When: the window is drawn, then the Shell jobs tab is opened and the job selected
// Then: Subagents holds no shell jobs panel; the tab lists thr-1's job alone, without
//       waiting for the run listing, and shows the output read for it; selecting thr-2
//       hides that output at once
#[test]
fn shell_jobs_are_a_tab_of_their_own_that_follows_the_selected_thread() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    {
        let mut shared = screen.shared.lock().unwrap();
        shared
            .cache
            .shell_jobs
            .insert(job("thr-1", "run-1", "uid-1", "cargo check --workspace"));
        shared
            .cache
            .shell_jobs
            .insert(job("thr-2", "run-2", "uid-2", "npm run build"));
    }
    let answer = |query: &ExecutionQuery| match query {
        ExecutionQuery::GetThreadExecution(_) => Some(thread_execution(None)),
        ExecutionQuery::ReadShellOutput(read) => Some(ExecutionReply::ShellOutput(ShellOutput {
            thread: read.thread.clone(),
            run: read.run.clone(),
            job_uid: read.job_uid.clone(),
            available_from: 0,
            offset: 0,
            chunk: "Compiling evorch".into(),
            output_end: 16,
        })),
        _ => None,
    };
    screen.serve_execution(&answer);
    assert!(screen.harness.query_by_label("Shell jobs").is_none());
    assert!(
        screen
            .harness
            .query_by_label_contains("cargo check")
            .is_none()
    );

    screen.harness.get_by_label("Shell jobs tab").click();
    screen.serve_execution(&answer);

    assert_eq!(screen.front_of_leaf(CoreTab::ShellJobs), CoreTab::ShellJobs);
    screen
        .harness
        .get_by_label_contains("job-1 · cargo check --workspace")
        .click();
    let asked = screen.serve_execution(&answer);
    assert!(asked.iter().any(
        |query| matches!(query, ExecutionQuery::ReadShellOutput(read) if read.run.as_str() == "run-1")
    ));
    assert!(
        !asked
            .iter()
            .any(|query| matches!(query, ExecutionQuery::ListRunDetails(_))),
        "the shell jobs did not wait for the run listing"
    );
    screen.harness.get_by_label("Compiling evorch");
    assert!(
        screen
            .harness
            .query_by_label_contains("npm run build")
            .is_none()
    );

    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    screen.harness.run_steps(2);
    assert!(screen.harness.query_by_label("Compiling evorch").is_none());
    screen.serve_execution(&answer);
    screen.harness.get_by_label_contains("npm run build");
    assert!(screen.harness.query_by_label("Compiling evorch").is_none());
}

// Given: thr-1's root has written a note of Markdown (a heading, a list, a link to
//        NOTES.md) and proj-1 is rooted where NOTES.md is
// When: the Working note tab is opened and the link pressed
// Then: the note is drawn from the start, as Markdown, naming its revision and run; the link
//       opens NOTES.md of the workspace in a File tab
#[test]
fn the_working_note_tab_draws_the_note_as_markdown_and_opens_workspace_links() {
    let project = tempfile::tempdir().unwrap();
    let notes = project.path().canonicalize().unwrap().join("NOTES.md");
    std::fs::write(&notes, "# Release checklist\n").unwrap();
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let patch = roots(vec![("proj-1", project.path().into())], Vec::new());
    let ledger = json!({"run": "run-1", "seq": "3", "truncated": false,
        "body": "# Release plan\n\n- cut the branch\n- tag after [the checklist](NOTES.md)\n"});
    let answer = move |query: &ExecutionQuery| match query {
        ExecutionQuery::GetThreadExecution(_) => Some(thread_execution(Some(ledger.clone()))),
        _ => None,
    };
    screen.serve_execution_with(&patch, &answer);
    assert!(screen.harness.query_by_label("Release plan").is_none());

    screen.open_from_panels("Working note");
    screen.serve_execution_with(&patch, &answer);
    assert_eq!(
        screen.front_of_leaf(CoreTab::WorkingNote),
        CoreTab::WorkingNote
    );
    screen.harness.get_by_label("Revision 3 · run-1");
    screen.harness.get_by_label("Release plan");
    screen.harness.get_by_label("cut the branch");
    for source in ["# Release", "- cut", "](NOTES.md)"] {
        assert!(
            screen.harness.query_by_label_contains(source).is_none(),
            "{source} is drawn as the source"
        );
    }
    screen.capture("working-note");

    screen.harness.get_by_label("the checklist").click();
    screen.harness.run_steps(2);
    wait_for_file_for_tests(&screen.harness.ctx, &notes);
    screen.harness.run_steps(2);
    let files = screen
        .harness
        .state()
        .dock
        .iter_all_tabs()
        .filter(|(_, tab)| matches!(tab, CoreTab::File(_)))
        .count();
    assert_eq!(files, 1);
    screen.harness.get_by_label("Release checklist");
}

// Given: the Shell jobs tab closed
// When: it is opened again from ⚙ → Panels
// Then: it is back right after Subagents, in front
#[test]
fn a_closed_shell_jobs_tab_reopens_from_panels() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.serve_execution(&|_| None);
    let dock = &mut screen.harness.state_mut().dock;
    let path = dock.find_tab(&CoreTab::ShellJobs).unwrap();
    dock.remove_tab(path);
    screen.harness.run_steps(2);
    assert!(screen.harness.query_by_label("Shell jobs tab").is_none());

    screen.open_from_panels("Shell jobs");

    screen.harness.get_by_label("Shell jobs tab");
    let dock = &screen.harness.state().dock;
    let shell_jobs = dock.find_tab(&CoreTab::ShellJobs).unwrap();
    let execution = dock
        .find_tab(&CoreTab::Feature(FeatureId::Execution))
        .unwrap();
    assert_eq!(shell_jobs.node_path(), execution.node_path());
    assert_eq!(shell_jobs.tab.0, execution.tab.0 + 1);
    assert_eq!(screen.front_of_leaf(CoreTab::ShellJobs), CoreTab::ShellJobs);
}
