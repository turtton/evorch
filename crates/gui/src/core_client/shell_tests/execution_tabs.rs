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
use crate::theme::icons;

fn job(thread: &str, run: &str, uid: &str, command: &str) -> ShellJobView {
    view(
        json!({"thread": thread, "run": run, "job_uid": uid, "handle": "job-1",
        "source_call_id": null, "command": command, "state": "running", "exit_code": null,
        "observed_seq": "0"}),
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
}

// Given: the default layout on thr-1 in the default 1280×720 window and in a 1440×900 one,
//        with 0, 9, 10, 99, 100 and 1000 subagents
// When: the right-hand top tab bar is drawn and each of its tabs is pressed in turn
// Then: whatever the size and count, the four tabs do not overlap, lie inside the leaf without the
//       tab bar scrolling, and each comes to the front when pressed; the whole name with the
//       whole count stays the accessible name
#[test]
fn the_four_tabs_fit_the_column_whatever_the_subagent_count() {
    let ids = [
        ("Shell jobs tab", CoreTab::ShellJobs),
        ("Working note tab", CoreTab::WorkingNote),
        ("Teams tab", CoreTab::Feature(FeatureId::Teams)),
    ];
    let [width, height] = crate::window::DEFAULT_INNER_SIZE;
    let sizes = [egui::vec2(width, height), egui::vec2(1440.0, 900.0)];
    for (size, count) in sizes
        .into_iter()
        .flat_map(|size| [0usize, 9, 10, 99, 100, 1000].map(|count| (size, count)))
    {
        let mut screen = screen(size);
        {
            let mut shared = screen.shared.lock().unwrap();
            for index in 0..count {
                let run: RunSummary = view(json!({"id": format!("run-1-{index}"),
                    "thread": "thr-1", "parent_run": "run-1", "role": "worker",
                    "phase": "done", "revision": "1"}));
                shared.cache.runs.insert(run.id.as_str().into(), run);
            }
        }
        screen.serve_execution(&|_| None);
        let agents = format!("Subagents({count}) tab");
        let execution = CoreTab::Feature(FeatureId::Execution);
        let names = [(agents.as_str(), execution)]
            .into_iter()
            .chain(ids.iter().map(|(name, tab)| (*name, *tab)))
            .collect::<Vec<_>>();
        for front in std::iter::once(None).chain(names.iter().rev().map(Some)) {
            if let Some((name, tab)) = front {
                screen.harness.get_by_label(name).click();
                screen.harness.run_steps(3);
                assert_eq!(screen.front_of_leaf(*tab), *tab, "{size:?} {count}: {name}");
            }
            let dock = &screen.harness.state().dock;
            let path = dock.find_tab(&execution).unwrap();
            let leaf = dock.leaf(path.node_path()).unwrap();
            let (right, scroll) = (leaf.rect.right(), leaf.scroll);
            assert_eq!(scroll, 0.0, "{size:?} {count}: the tab bar scrolls");
            let mut previous_right = f32::MIN;
            for (name, _) in &names {
                let rect = screen.harness.get_by_label(name).rect();
                assert!(
                    rect.left() > previous_right,
                    "{size:?} {count}: {name} overlaps"
                );
                assert!(
                    rect.right() <= right,
                    "{size:?} {count}: {name} sticks out: {rect:?}"
                );
                previous_right = rect.right();
            }
        }
    }
}

// Given: the default window, where Subagents is in front of Shell jobs and Working note
// When: the menu of the Shell jobs tab, which is not in front, is opened and Eject chosen
// Then: Shell jobs is in a window of its own, as any other tab can be
#[test]
fn a_tab_behind_the_front_one_can_still_be_moved_to_a_window() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.serve_execution(&|_| None);
    let execution = CoreTab::Feature(FeatureId::Execution);
    assert_eq!(screen.front_of_leaf(CoreTab::ShellJobs), execution);

    screen
        .harness
        .get_by_label("Shell jobs tab")
        .click_secondary();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Eject").click();
    screen.harness.run_steps(3);

    let dock = &screen.harness.state().dock;
    let path = dock.find_tab(&CoreTab::ShellJobs).unwrap();
    assert!(
        !path.surface.is_main(),
        "Shell jobs stayed on the main surface"
    );
}

// Given: the execution tabs with more than nine subagents
// When: each background tab is hovered and brought to the front
// Then: only the active tab paints its short title beside its icon, and every background
//       tab reveals its full name on hover without changing its accessible name
#[test]
fn execution_tabs_show_text_only_in_front_and_reveal_background_names_on_hover() {
    let [width, height] = crate::window::DEFAULT_INNER_SIZE;
    let mut screen = screen(egui::vec2(width, height));
    {
        let mut shared = screen.shared.lock().unwrap();
        for index in 0..10 {
            let run: RunSummary = view(json!({"id": format!("run-1-{index}"),
                "thread": "thr-1", "parent_run": "run-1", "role": "worker",
                "phase": "done", "revision": "1"}));
            shared.cache.runs.insert(run.id.as_str().into(), run);
        }
    }
    screen.harness.ctx.all_styles_mut(|style| {
        style.interaction.tooltip_delay = 0.0;
        style.interaction.show_tooltips_only_when_still = false;
    });
    screen.serve_execution(&|_| None);

    let execution = CoreTab::Feature(FeatureId::Execution);
    let tabs = [
        ("Subagents(10)", execution, icons::ROBOT, "Agents 9+"),
        ("Shell jobs", CoreTab::ShellJobs, icons::TERMINAL, "Jobs"),
        ("Working note", CoreTab::WorkingNote, icons::NOTEPAD, "Note"),
        (
            "Teams",
            CoreTab::Feature(FeatureId::Teams),
            icons::USERS_THREE,
            "Teams",
        ),
    ];
    assert_eq!(screen.front_of_leaf(execution), execution);
    screen.capture("agents-front");
    for (name, front, _, _) in tabs.iter().cycle().skip(1).take(tabs.len()) {
        let label = format!("{name} tab");
        assert!(screen.harness.query_by_label(name).is_none());
        screen.harness.get_by_label(&label).hover();
        screen.harness.run_steps(2);
        screen.harness.get_by_label(name);
        assert_ne!(screen.front_of_leaf(*front), *front);
        screen.harness.get_by_label(&label).click();
        screen.harness.hover_at(egui::pos2(0.0, height));
        screen.harness.run_steps(3);
        assert_eq!(screen.front_of_leaf(*front), *front);

        let shapes = &screen.harness.output().shapes;
        for (name, tab, icon, short) in tabs {
            let rect = screen.harness.get_by_label(&format!("{name} tab")).rect();
            let expected = if tab == *front {
                icons::with_icon(icon, short)
            } else {
                icon.to_owned()
            };
            let title = shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if rect.contains(text.pos) => Some(text.galley.text()),
                _ => None,
            });
            assert_eq!(
                title,
                Some(expected.as_str()),
                "{name} with {front:?} active"
            );
        }
        if *front == CoreTab::ShellJobs {
            screen.capture("jobs-front");
        }
    }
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

// Given: thr-1's root has written a note of 150 list items, far more than the tab shows
// When: the Working note tab is opened and the wheel is turned over it
// Then: the last item lies below the tab to begin with, and the tab scrolls inside itself
//       until the last item is in the window; the head of the note scrolled out of it
#[test]
fn a_working_note_longer_than_the_tab_scrolls_to_its_end() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let items: String = (1..=150).map(|n| format!("- item number {n}\n")).collect();
    let ledger = json!({"run": "run-1", "seq": "7", "truncated": false,
        "body": format!("# Long plan\n\n{items}")});
    let answer = move |query: &ExecutionQuery| match query {
        ExecutionQuery::GetThreadExecution(_) => Some(thread_execution(Some(ledger.clone()))),
        _ => None,
    };
    screen.serve_execution(&answer);
    screen.open_from_panels("Working note");
    screen.serve_execution(&answer);
    let window = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1440.0, 900.0));
    let head = screen.harness.get_by_label("Long plan").rect();
    assert!(
        screen
            .harness
            .query_by_label("item number 150")
            .is_none_or(|last| last.rect().top() >= window.bottom()),
        "the last item is in the window before any scrolling"
    );

    screen
        .harness
        .event(egui::Event::PointerMoved(head.center()));
    screen.harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -1_000_000.0),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
    });
    screen.harness.run_steps(10);

    let last = screen.harness.get_by_label("item number 150").rect();
    assert!(
        last.top() >= window.top() && last.bottom() <= window.bottom(),
        "the last item is not in the window: {last:?}"
    );
    assert!(
        screen
            .harness
            .query_by_label("Long plan")
            .is_none_or(|scrolled| scrolled.rect().top() < head.top()),
        "the head of the note did not scroll"
    );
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
