//! The band and the panel drawn headless from the fixture plans: they show the
//! server's figures, open on request, select and page, and edit nothing.

use super::*;

// Given: every preset / When: the plan paints a task's state
// Then: an interrupted task is the preset's `WARNING_FG` (the foreground a stopped thread and a
// waiting question use), still named "Interrupted" with its own glyph, and the other states keep
// their colours.
#[test]
fn an_interrupted_task_is_the_warning_foreground_of_every_preset() {
    use crate::theme::{style::ThemePreset, tokens::install_palette};
    for preset in [
        ThemePreset::Graphite,
        ThemePreset::HighContrast,
        ThemePreset::TokyoNight,
    ] {
        let p = preset.palette();
        install_palette(p);
        let (icon, name, color) = status_style(PlanTaskStatus::Interrupted);
        assert_eq!((icon, name), (icons::WARNING_CIRCLE, "Interrupted"));
        assert_eq!(color, p.WARNING_FG, "{preset:?}");
        assert_eq!(status_style(PlanTaskStatus::Completed).2, p.SUCCESS);
        assert_eq!(status_style(PlanTaskStatus::InProgress).2, p.RUNNING);
        assert_eq!(status_style(PlanTaskStatus::Pending).2, p.TEXT_MUTED);
        assert_eq!(status_style(PlanTaskStatus::Blocked).2, p.ERROR_FG);
    }
}

#[test]
fn a_removed_task_is_named_by_the_title_its_history_saved() {
    let entry = |revision, change| PlanHistoryEntry {
        revision: workbench_protocol::wire::Revision(revision),
        event_id: workbench_protocol::wire::Sequence(revision),
        change: Some(
            workbench_protocol::namespaces::execution::plan::PlanHistoryChange {
                cause: PlanChangeCause::ModelUpdate,
                source_run_id: None,
                changes: vec![change],
                progress: PlanProgress::default(),
            },
        ),
        updated_at_unix_ms: None,
    };
    let renamed = |title: &str| PlanChange::Updated {
        task_id: "gone".into(),
        title: Some(title.into()),
        description: None,
        result: None,
        blocker: None,
        weight: None,
        status: None,
    };
    let added = PlanChange::Added {
        task_id: "gone".into(),
        parent_id: None,
        position: 0,
        title: "First name".into(),
        description: String::new(),
        weight: 1,
        status: PlanTaskStatus::Pending,
    };
    // Newest first, as a page is.
    let entries = vec![
        entry(
            3,
            PlanChange::SubtreeRemoved {
                task_id: "gone".into(),
                task_ids: vec!["gone".into()],
            },
        ),
        entry(2, renamed("Second name")),
        entry(1, added),
    ];

    assert_eq!(task_title(&entries, &[], "gone"), Some("Second name"));
    assert_eq!(task_title(&entries[..1], &[], "gone"), None);
    assert_eq!(task_title(&entries, &[], "other"), None);
}

mod panel {
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };
    use workbench_protocol::ids::ThreadId;
    use workbench_protocol::namespaces::ExecutionReply;
    use workbench_protocol::namespaces::execution::plan::{
        PlanChange, PlanChangeCause, PlanHistoryChange, PlanHistoryEntry, PlanHistoryPage,
        PlanNodeView, PlanProgress, PlanStatusValues, PlanSummary, PlanTaskStatus, PlanTreePage,
    };
    use workbench_protocol::wire::{Revision, Sequence};

    use super::super::*;
    use crate::model::conversation_plan::{PlanState, ReadKind};

    /// The theme takes effect from the next pass; the panel needs its text styles.
    fn themed(ui: &egui::Ui) -> bool {
        crate::theme::install(ui.ctx());
        ui.style()
            .text_styles
            .contains_key(&crate::theme::tokens::text_style_badge())
    }

    fn progress(nodes: u32) -> PlanProgress {
        PlanProgress {
            node_count: nodes,
            leaf_count: nodes,
            leaf_counts: PlanStatusValues {
                pending: nodes,
                ..PlanStatusValues::default()
            },
            weighted_ppm: PlanStatusValues {
                pending: if nodes == 0 { 0 } else { 1_000_000 },
                ..PlanStatusValues::default()
            },
        }
    }

    fn node(task_id: &str) -> PlanNodeView {
        PlanNodeView {
            task_id: task_id.into(),
            parent_id: None,
            position: 0,
            depth: 0,
            title: format!("Task {task_id}"),
            weight: 1,
            status: Some(PlanTaskStatus::Pending),
            child_count: 0,
            progress_ppm: PlanStatusValues::default(),
            link: None,
        }
    }

    fn history_page(revision: u64, change_at_top: Option<PlanChange>) -> PlanHistoryPage {
        let top = revision;
        PlanHistoryPage {
            plan_id: (revision > 0).then(|| "plan-1".into()),
            revision: Revision(revision),
            entries: (top.saturating_sub(9).max(1)..=top)
                .map(|at| PlanHistoryEntry {
                    revision: Revision(at),
                    event_id: Sequence(at),
                    change: (at == top)
                        .then(|| change_at_top.clone())
                        .flatten()
                        .map(|change| PlanHistoryChange {
                            cause: PlanChangeCause::ModelUpdate,
                            source_run_id: None,
                            changes: vec![change],
                            progress: progress(0),
                        }),
                    updated_at_unix_ms: None,
                })
                .collect(),
            next_after_revision: None,
        }
    }

    /// The plan of thread `t1` as the core would have answered every read (history oldest first,
    /// as the protocol sends it).
    fn plan(revision: u64, tasks: &[&str], newest_change: Option<PlanChange>) -> PlanState {
        let nodes = u32::try_from(tasks.len()).unwrap();
        plan_with_progress(revision, tasks, newest_change, progress(nodes))
    }

    fn plan_with_progress(
        revision: u64,
        tasks: &[&str],
        newest_change: Option<PlanChange>,
        progress: PlanProgress,
    ) -> PlanState {
        let nodes = tasks.iter().map(|id| node(id)).collect();
        plan_with_nodes(revision, nodes, newest_change, progress)
    }

    fn plan_with_nodes(
        revision: u64,
        nodes: Vec<PlanNodeView>,
        newest_change: Option<PlanChange>,
        progress: PlanProgress,
    ) -> PlanState {
        let thread = ThreadId::new("t1").expect("thread id");
        let mut state = PlanState::default();
        state.set_thread(Some(thread.clone()));
        // The history is asked at the revision known when it leaves, so a first round that learns
        // the revision leaves it due again.
        for _ in 0..3 {
            for request in state.requests(true) {
                let answer = match request.kind {
                    ReadKind::Summary => ExecutionReply::ConversationPlan(Box::new(PlanSummary {
                        thread: thread.clone(),
                        plan_id: (revision > 0).then(|| "plan-1".into()),
                        revision: Revision(revision),
                        progress,
                        updated_at_unix_ms: None,
                        lane_leaves: 0,
                    })),
                    ReadKind::Tree => {
                        ExecutionReply::ConversationPlanTree(Box::new(PlanTreePage {
                            plan_id: (revision > 0).then(|| "plan-1".into()),
                            revision: Revision(revision),
                            progress,
                            nodes: nodes.clone(),
                            next_cursor: None,
                        }))
                    }
                    ReadKind::History => ExecutionReply::ConversationPlanHistory(Box::new(
                        history_page(revision, newest_change.clone()),
                    )),
                    ReadKind::Task => continue,
                };
                state.apply(request.kind, request.generation, Ok(answer));
            }
        }
        state
    }

    fn cleared() -> PlanState {
        plan(15, &[], Some(PlanChange::Cleared { removed: 10 }))
    }

    fn band(state: PlanState) -> Harness<'static, (PlanState, bool)> {
        let mut harness = Harness::builder().allow_missing_glyphs().build_ui_state(
            |ui, (state, opened): &mut (PlanState, bool)| {
                if !themed(ui) {
                    return;
                }
                *opened |= band_row(
                    ui,
                    PlanBand {
                        summary: state.summary(),
                    },
                );
            },
            (state, false),
        );
        harness.run_steps(3);
        harness
    }

    fn panel(state: PlanState) -> Harness<'static, (PlanState, Vec<PlanPanelAction>)> {
        sized_panel(state, egui::vec2(640.0, 900.0))
    }

    fn sized_panel(
        state: PlanState,
        size: egui::Vec2,
    ) -> Harness<'static, (PlanState, Vec<PlanPanelAction>)> {
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(size)
            .build_ui_state(
                |ui, (state, actions): &mut (PlanState, Vec<PlanPanelAction>)| {
                    if !themed(ui) {
                        return;
                    }
                    if let Some(action) = plan_panel(ui, state) {
                        actions.push(action);
                    }
                },
                (state, Vec::new()),
            );
        harness.run_steps(3);
        harness
    }

    // Given: a plan that had tasks and has none now (revision above 0)
    // When: the band is drawn and its open button used
    // Then: the band says the plan was cleared and asks for the tab, unlike a plan never
    // written to, which has no band row at all
    #[test]
    fn a_cleared_plan_still_opens_from_the_band() {
        let mut harness = band(cleared());
        assert!(harness.query_all_by_label(CLEARED).count() >= 1);
        let open = harness.get_by_label(OPEN_LABEL);
        assert!(!open.accesskit_node().is_disabled());
        open.click();
        harness.run_steps(2);
        assert!(harness.state().1, "the open button asks for the tab");

        let never_planned = band(plan(0, &[], None));
        assert!(
            never_planned
                .query_all_by_label(NOT_PLANNED)
                .next()
                .is_none()
        );
        assert!(
            never_planned
                .query_all_by_label(OPEN_LABEL)
                .next()
                .is_none()
        );
    }

    // Given: the panel of a plan whose every task was deleted
    // Then: it says so and keeps the history, newest change first, and the older page can be
    // asked for
    #[test]
    fn a_cleared_plan_shows_its_history_which_ends_with_the_clearing() {
        let mut harness = panel(cleared());
        assert!(harness.query_all_by_label(NOT_PLANNED).next().is_none());
        assert!(harness.query_all_by_label(CLEARED).next().is_some());
        harness.get_by_label("History");
        let newest = harness.get_by_label_contains("Revision 15, Cleared");
        let text = {
            let node = newest.accesskit_node();
            node.label().or_else(|| node.value()).unwrap_or_default()
        };
        assert!(text.ends_with(", 10 tasks"), "{text:?}");
        assert_eq!(harness.state().0.history_pages(), 2);
        let older = harness.get_by_label("Older changes");
        assert!(!older.accesskit_node().is_disabled());
        older.click();
        harness.run_steps(2);
        assert_eq!(harness.state().1, vec![PlanPanelAction::HistoryPage(1)]);
    }

    // Given: a conversation that never had a plan
    // Then: the panel shows the empty state and nothing to press, and no history
    #[test]
    fn a_plan_never_written_to_shows_the_empty_state_and_no_history() {
        let harness = panel(plan(0, &[], None));
        assert!(harness.query_all_by_label(NOT_PLANNED).count() >= 2);
        assert!(harness.query_all_by_label(CLEARED).next().is_none());
        assert!(harness.query_all_by_label("History").next().is_none());
        assert!(
            harness
                .query_all_by_role(egui::accesskit::Role::Button)
                .next()
                .is_none()
        );
    }

    // Given: a plan whose weight is split unevenly over all five states
    // When: the panel is drawn
    // Then: the legend names each state with its own share of the weight, so a share is never
    // read against another state's name
    #[test]
    fn the_legend_gives_each_states_share_of_the_servers_weight() {
        let weighted_ppm = PlanStatusValues {
            pending: 100_000,
            in_progress: 200_000,
            completed: 400_000,
            blocked: 250_000,
            interrupted: 50_000,
        };
        let progress = PlanProgress {
            node_count: 5,
            leaf_count: 5,
            leaf_counts: PlanStatusValues {
                pending: 1,
                in_progress: 1,
                completed: 1,
                blocked: 1,
                interrupted: 1,
            },
            weighted_ppm,
        };
        let harness = panel(plan_with_progress(
            3,
            &["a", "b", "c", "d", "e"],
            None,
            progress,
        ));
        for expected in [
            "Pending weight: 10%",
            "In progress weight: 20%",
            "Completed weight: 40%",
            "Blocked weight: 25%",
            "Interrupted weight: 5%",
        ] {
            assert!(
                harness.query_all_by_label(expected).next().is_some(),
                "{expected}"
            );
        }
    }

    // Given: a plan with tasks and more than one page of history
    // Then: the newest page has nothing newer to go to, the older page and a task can be asked
    // for, and no other control exists (the panel is read-only for people)
    #[test]
    fn the_history_pages_older_and_the_panel_edits_nothing() {
        let mut harness = panel(plan(15, &["a", "b"], None));
        assert!(harness.state().0.history_pages() > 1);
        let newer = harness.get_by_label("Newer changes");
        assert!(newer.accesskit_node().is_disabled());
        harness.get_by_label("Older changes").click();
        harness.run_steps(2);
        assert_eq!(harness.state().1, vec![PlanPanelAction::HistoryPage(1)]);

        assert!(
            harness
                .query_all_by_role(egui::accesskit::Role::TextInput)
                .next()
                .is_none()
        );
        let rows: Vec<String> = harness
            .state()
            .0
            .tree()
            .unwrap()
            .nodes
            .iter()
            .map(node_label)
            .collect();
        let controls: Vec<_> = harness
            .query_all_by_role(egui::accesskit::Role::Button)
            .filter_map(|node| node.accesskit_node().label())
            .collect();
        assert!(
            controls.iter().all(|label| label == "Older changes"
                || label == "Newer changes"
                || rows.contains(label)),
            "{controls:?}"
        );

        let mut harness = panel(plan(15, &["a", "b"], None));
        let second = harness.state().0.tree().unwrap().nodes[1].clone();
        harness.get_by_label(&node_label(&second)).click();
        harness.run_steps(2);
        assert_eq!(
            harness.state().1,
            vec![PlanPanelAction::Select(second.task_id)]
        );
    }

    fn weighted(completed: u32, pending: u32, blocked: u32, leaves: u32) -> PlanProgress {
        PlanProgress {
            node_count: leaves,
            leaf_count: leaves,
            leaf_counts: PlanStatusValues {
                completed: leaves - pending - blocked,
                pending,
                blocked,
                ..PlanStatusValues::default()
            },
            weighted_ppm: PlanStatusValues {
                completed,
                pending: 1_000_000 - completed,
                ..PlanStatusValues::default()
            },
        }
    }

    // Given: a plan of five tasks, two of them completed and one blocked, holding 40% of the
    // weight completed
    // When: the band is drawn
    // Then: it gives the share, the completed count against all tasks and the blocked count,
    // and reads as one sentence to assistive tools; with no blocked task it names none
    #[test]
    fn the_band_shows_the_servers_progress_counts_and_blocked_tasks() {
        let tasks = ["a", "b", "c", "d", "e"];
        let harness = band(plan_with_progress(
            3,
            &tasks,
            None,
            weighted(400_000, 2, 1, 5),
        ));
        for expected in [
            "40%",
            "Completed tasks: 2/5",
            "Blocked: 1",
            "Plan 40% complete, 2 of 5 tasks completed, 1 blocked",
        ] {
            assert!(
                harness.query_all_by_label(expected).next().is_some(),
                "{expected}"
            );
        }

        let clean = band(plan_with_progress(
            3,
            &tasks,
            None,
            weighted(400_000, 3, 0, 5),
        ));
        assert!(
            clean
                .query_all_by_label_contains("Blocked")
                .next()
                .is_none()
        );
        assert!(
            clean
                .query_all_by_label("Plan 40% complete, 2 of 5 tasks completed")
                .next()
                .is_some()
        );
    }

    // Given: a selected task with a blocker, a description and a result
    // When: the panel is drawn
    // Then: the detail names the task and shows the blocker above the description above the
    // result, each with its text
    #[test]
    fn the_detail_shows_the_blocker_the_description_and_the_result_in_that_order() {
        let harness = panel(blocked_task_selected());
        let top = |label: &str| harness.get_by_label(label).rect().top();
        assert!(top("Blocker") < top("Description"));
        assert!(top("Description") < top("Result"));
        for text in ["Waiting for the review", "Why this exists", "What came out"] {
            assert!(harness.query_all_by_label(text).next().is_some(), "{text}");
        }
    }

    // Given: the same selected task
    // When: the panel is 900px wide, and when it is 420px wide
    // Then: the detail sits beside the tree when wide and below it when narrow
    #[test]
    fn the_detail_sits_beside_the_tree_when_wide_and_below_it_when_narrow() {
        let row_and_blocker = |size: egui::Vec2| {
            let harness = sized_panel(blocked_task_selected(), size);
            let state = &harness.state().0;
            let node = state.tree().unwrap().nodes[1].clone();
            (
                harness.get_by_label(&node_label(&node)).rect(),
                harness.get_by_label("Blocker").rect(),
            )
        };
        let (row, blocker) = row_and_blocker(egui::vec2(900.0, 600.0));
        assert!(row.right() <= blocker.left(), "{row:?} {blocker:?}");
        let (row, blocker) = row_and_blocker(egui::vec2(420.0, 900.0));
        assert!(row.bottom() <= blocker.top(), "{row:?} {blocker:?}");
    }

    fn blocked_task_selected() -> PlanState {
        let mut state = plan(15, &["a", "b"], None);
        state.select("b");
        for request in state.requests(true) {
            if request.kind == ReadKind::Task {
                let node = workbench_protocol::namespaces::execution::plan::PlanNodeDetail {
                    task_id: "b".into(),
                    parent_id: None,
                    position: 1,
                    depth: 0,
                    title: "Task b".into(),
                    description: "Why this exists".into(),
                    result: "What came out".into(),
                    blocker: "Waiting for the review".into(),
                    weight: 1,
                    status: Some(PlanTaskStatus::Blocked),
                    child_ids: Vec::new(),
                    progress_ppm: PlanStatusValues::default(),
                };
                state.apply(
                    request.kind,
                    request.generation,
                    Ok(ExecutionReply::ConversationPlanTask(Box::new(
                        workbench_protocol::namespaces::execution::plan::PlanTaskRead {
                            plan_id: "plan-1".into(),
                            revision: Revision(15),
                            node,
                        },
                    ))),
                );
            }
        }
        state
    }

    // Given: a history whose newest change removed a task that neither the tree nor the page
    // knows a title for
    // Then: the row names the task by its id, visibly and to a screen reader
    #[test]
    fn a_removed_task_is_named_in_the_history_by_its_id_when_no_title_is_saved() {
        let removed = PlanChange::SubtreeRemoved {
            task_id: "band-draft".into(),
            task_ids: vec!["band-draft".into()],
        };
        let harness = panel(plan(15, &["a"], Some(removed)));
        let row = harness.get_by_label_contains("Revision 15, Removed");
        let text = {
            let node = row.accesskit_node();
            node.label().or_else(|| node.value()).unwrap_or_default()
        };
        assert!(text.ends_with(", band-draft"), "{text:?}");
        assert!(harness.query_all_by_label("band-draft").next().is_some());
    }

    // Given: a plan with a task in each state, two of them interrupted
    // When: the band and the panel are drawn
    // Then: they are saved to `EVORCH_CORE_CLIENT_CAPTURE` with `-plan-band` and `-plan-tab` on
    // the stem, when that variable is set.
    #[test]
    fn interrupted_plan_capture() {
        let Ok(path) = std::env::var("EVORCH_CORE_CLIENT_CAPTURE") else {
            return;
        };
        let leaf = |id: &str, title: &str, status| PlanNodeView {
            title: title.into(),
            status: Some(status),
            ..node(id)
        };
        let nodes = vec![
            leaf("a", "Read the migration notes", PlanTaskStatus::Completed),
            leaf("b", "Rewrite the schema loader", PlanTaskStatus::InProgress),
            leaf("c", "Run the migration", PlanTaskStatus::Interrupted),
            leaf("d", "Verify the backfill", PlanTaskStatus::Interrupted),
            leaf("e", "Update the docs", PlanTaskStatus::Pending),
            leaf("f", "Wait for the schema review", PlanTaskStatus::Blocked),
        ];
        let progress = PlanProgress {
            node_count: 6,
            leaf_count: 6,
            leaf_counts: PlanStatusValues {
                completed: 1,
                in_progress: 1,
                interrupted: 2,
                pending: 1,
                blocked: 1,
            },
            weighted_ppm: PlanStatusValues {
                completed: 166_667,
                in_progress: 166_667,
                interrupted: 333_333,
                pending: 166_667,
                blocked: 166_666,
            },
        };
        let make = || plan_with_nodes(4, nodes.clone(), None, progress);
        fn save<S>(harness: &mut Harness<'_, S>, path: &str, scene: &str) {
            let mut path = std::path::PathBuf::from(path);
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            path.set_file_name(format!("{stem}-{scene}.png"));
            harness.render().unwrap().save(path).unwrap();
        }
        let mut band = band(make());
        save(&mut band, &path, "plan-band");
        let mut panel = sized_panel(make(), egui::vec2(640.0, 520.0));
        save(&mut panel, &path, "plan-tab");
    }
}
