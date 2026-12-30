use std::path::Path;

use egui::{Key, Modifiers};
use workbench_protocol::{commands::Command, namespaces::ExecutionQuery};

use super::*;
use crate::core_client::persistence::{ClientStateStore, SavedSelection, SavedState};

fn selection(project: &str, thread: Option<&str>) -> SavedSelection {
    SavedSelection {
        project: ProjectId::new(project).unwrap(),
        thread: thread.map(|thread| ThreadId::new(thread).unwrap()),
    }
}

fn save_selection(dir: &Path, saved: SavedSelection) -> ClientStateStore {
    let store = ClientStateStore::in_config_dir(dir);
    store
        .save(&SavedState {
            selection: Some(saved),
            ..SavedState::default()
        })
        .unwrap();
    store
}

pub(super) fn restored(store: ClientStateStore, connected: bool) -> Screen {
    restored_from(store, connected, populated())
}

fn restored_from(store: ClientStateStore, connected: bool, shared: Shared) -> Screen {
    let (tx, actions) = tokio::sync::mpsc::channel(256);
    let shared = Arc::new(Mutex::new(Shared {
        connected,
        ..shared
    }));
    let screen = CoreClientScreen::new(shared.clone(), tx, None, None)
        .with_local_panes(super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ))
        .with_state_store(store);
    let harness = Harness::builder()
        // egui_dock 0.23 draws its separators as unnamed splitters.
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .with_size(egui::vec2(1440.0, 900.0))
        .build_ui_state(|ui, screen: &mut CoreClientScreen| screen.ui(ui), screen);
    crate::theme::style::install_preset(&harness.ctx, crate::theme::style::ThemePreset::Graphite);
    Screen {
        harness,
        shared,
        actions,
    }
}

fn first_pages(actions: &[Action]) -> Vec<&ThreadId> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::History(thread, None, false) => Some(thread),
            _ => None,
        })
        .collect()
}

fn connect(screen: &mut Screen) -> Vec<Action> {
    screen.shared.lock().unwrap().connected = true;
    screen.settle()
}

// Given: a session file that kept thr-2 of proj-1, and a window not yet connected
// When: the window draws, then the first snapshot is in
// Then: nothing is selected or read before; after, thr-2 is selected and its history is
//       asked for once
#[test]
fn the_kept_thread_is_selected_once_the_core_is_connected() {
    let dir = tempfile::tempdir().unwrap();
    let store = save_selection(dir.path(), selection("proj-1", Some("thr-2")));
    let mut screen = restored(store, false);

    screen.harness.run_steps(2);
    let mut before = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        before.push(action);
    }
    assert!(first_pages(&before).is_empty());
    assert_eq!(screen.harness.state().selected, None);

    let actions = connect(&mut screen);

    let thr_2 = ThreadId::new("thr-2").unwrap();
    assert_eq!(first_pages(&actions), [&thr_2]);
    let state = screen.harness.state();
    assert_eq!(state.selected, Some(thr_2));
    assert_eq!(state.project, Some(ProjectId::new("proj-1").unwrap()));
}

// Given: a session file that kept a thread the core no longer has
// When: the window connects
// Then: only its project is selected, and no history is asked for
#[test]
fn a_kept_thread_the_core_lost_selects_only_its_project() {
    let dir = tempfile::tempdir().unwrap();
    let store = save_selection(dir.path(), selection("proj-1", Some("thr-gone")));
    let mut screen = restored(store, false);
    screen.harness.run_steps(1);

    let actions = connect(&mut screen);

    assert!(first_pages(&actions).is_empty());
    let state = screen.harness.state();
    assert_eq!(state.selected, None);
    assert_eq!(state.project, Some(ProjectId::new("proj-1").unwrap()));
}

// Given: a window with a session file, Lanes closed
// When: Ctrl+S is pressed, then Ctrl+Shift+R
// Then: the file keeps the layout without Lanes, and the reset brings Lanes back
#[test]
fn ctrl_s_saves_the_layout_and_ctrl_shift_r_resets_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    let mut screen = restored(store.clone(), true);
    screen.settle();
    let lanes = CoreTab::Feature(FeatureId::Lanes);
    let dock = &mut screen.harness.state_mut().dock;
    let path = dock.find_tab(&lanes).unwrap();
    dock.remove_tab(path);

    screen
        .harness
        .key_press_modifiers(Modifiers::COMMAND, Key::S);
    screen.harness.run_steps(1);

    let saved = store.load().expect("a saved file");
    let mut files = super::super::local::files::FileTabs::default();
    let dock = crate::core_client::persistence::restore_dock(saved.layout.as_ref(), &mut files);
    assert!(dock.find_tab(&lanes).is_none());
    assert!(dock.find_tab(&CoreTab::Conversation).is_some());

    screen
        .harness
        .key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::R);
    screen.harness.run_steps(1);
    assert!(screen.harness.state().dock.find_tab(&lanes).is_some());
}

#[test]
fn restart_is_neither_saved_nor_restored_as_a_dock_tab() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    let restart = CoreTab::Feature(FeatureId::Restart);
    let mut screen = restored(store.clone(), true);
    shell::focus(&mut screen.harness.state_mut().dock, restart);
    assert!(screen.harness.state().dock.find_tab(&restart).is_some());
    screen.harness.state().save_state();

    let mut saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.path()).unwrap()).unwrap();
    assert!(!saved["layout"].to_string().contains("\"restart\""));

    // A pre-modal layout can contain Restart, even as the active tab of a leaf.
    saved["layout"] = json!({"main": {"type": "tabs", "active": 3, "tabs": [
        {"kind": "projects"},
        {"kind": "conversation"},
        {"kind": "notifications"},
        {"kind": "feature", "feature": "restart"},
        {"kind": "plan"},
    ]}});
    std::fs::write(store.path(), serde_json::to_vec(&saved).unwrap()).unwrap();
    let loaded = store.load().unwrap().layout.expect("the layout is valid");
    let dock = crate::core_client::persistence::restore_dock(
        Some(&loaded),
        &mut crate::core_client::local::files::FileTabs::default(),
    );
    assert!(dock.find_tab(&restart).is_none());
    assert!(dock.find_tab(&CoreTab::Plan).is_some());
}

// Given: Settings in front of the conversation's leaf, the Terminal folded
// When: Ctrl+1 is pressed, then Ctrl+2
// Then: the Conversation comes to the front of its leaf, then the Terminal opens in front
#[test]
fn ctrl_1_and_ctrl_2_bring_the_conversation_and_the_terminal_forward() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    shell::focus(
        &mut screen.harness.state_mut().dock,
        CoreTab::Feature(FeatureId::Settings),
    );
    assert_ne!(
        screen.front_of_leaf(CoreTab::Conversation),
        CoreTab::Conversation
    );
    assert!(screen.terminal_collapsed());

    screen
        .harness
        .key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    screen.harness.run_steps(1);
    assert_eq!(
        screen.front_of_leaf(CoreTab::Conversation),
        CoreTab::Conversation
    );

    screen
        .harness
        .key_press_modifiers(Modifiers::COMMAND, Key::Num2);
    screen.harness.run_steps(1);
    assert!(!screen.terminal_collapsed());
    assert_eq!(screen.front_of_leaf(CoreTab::Terminal), CoreTab::Terminal);
}

// Given: a restored window that never connected
// When: its state is saved
// Then: the kept selection is saved again, not lost
#[test]
fn saving_before_connecting_keeps_the_kept_selection() {
    let dir = tempfile::tempdir().unwrap();
    let kept = selection("proj-1", Some("thr-2"));
    let store = save_selection(dir.path(), kept.clone());
    let mut screen = restored(store.clone(), false);
    screen.harness.run_steps(1);

    screen.harness.state().save_state();

    assert_eq!(store.load().unwrap().selection, Some(kept));
}

// Given: a session file that kept a layout without Lanes and Memory, a wider sidebar, a
//        local file in front of the right-hand area, and thr-1 selected
// When: the window opens and connects
// Then: the dock is that layout, the file is shown in its tab, and thr-1's conversation
//       is back
#[test]
fn a_kept_layout_reopens_with_its_file_tab_and_thread() {
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("NOTES.md");
    std::fs::write(
        &notes,
        "# Redirect fix\n\n- honour `next` after login\n- fall back to /home\n",
    )
    .unwrap();
    let mut dock = shell::default_dock();
    for feature in [FeatureId::Lanes, FeatureId::Memory] {
        let path = dock.find_tab(&CoreTab::Feature(feature)).unwrap();
        dock.remove_tab(path);
    }
    if let Ok(egui_dock::Node::Horizontal(split)) = dock.node_mut(egui_dock::NodePath::new(
        egui_dock::SurfaceIndex::main(),
        egui_dock::NodeIndex::root(),
    )) {
        split.fraction = 0.36;
    }
    let mut files = super::super::local::files::FileTabs::default();
    let file = CoreTab::File(files.open(notes));
    shell::place_beside(&mut dock, file, CoreTab::Feature(FeatureId::Execution));
    shell::focus(&mut dock, file);
    let store = ClientStateStore::in_config_dir(&dir.path().join("config"));
    store
        .save(&SavedState {
            layout: crate::core_client::persistence::extract(
                &dock,
                &files,
                &crate::core_client::persistence::WindowRects::default(),
            ),
            selection: Some(selection("proj-1", Some("thr-1"))),
            ..SavedState::default()
        })
        .unwrap();
    let mut screen = restored(store, false);
    screen.harness.run_steps(1);

    connect(&mut screen);
    screen.capture("restored");

    let state = screen.harness.state();
    assert_eq!(state.selected, Some(ThreadId::new("thr-1").unwrap()));
    for feature in [FeatureId::Lanes, FeatureId::Memory] {
        assert!(state.dock.find_tab(&CoreTab::Feature(feature)).is_none());
    }
    let front = screen.front_of_leaf(CoreTab::Feature(FeatureId::Execution));
    assert!(matches!(front, CoreTab::File(_)), "{front:?}");
    assert!(screen.terminal_collapsed());
    screen.harness.get_by_label("Redirect fix");
}

// Given: a session file that kept run tabs of thr-2 and of a thread the core no longer has
// When: the window connects and its state is saved
// Then: only thr-2's tab is kept; before connecting both were kept
#[test]
fn run_tabs_of_threads_the_core_lost_are_dropped_once_connected() {
    let dir = tempfile::tempdir().unwrap();
    let pane = |thread: &str, run: &str| crate::core_client::run_tabs::RunPane {
        thread: ThreadId::new(thread).unwrap(),
        run: RunId::new(run).unwrap(),
        name: String::new(),
        child: true,
    };
    let kept = pane("thr-2", "run-kept");
    let store = ClientStateStore::in_config_dir(dir.path());
    store
        .save(&SavedState {
            run_tabs: vec![pane("thr-gone", "run-gone"), kept.clone()],
            ..SavedState::default()
        })
        .unwrap();
    let mut screen = restored(store.clone(), false);
    screen.harness.run_steps(1);
    screen.harness.state().save_state();
    assert_eq!(store.load().unwrap().run_tabs.len(), 2);

    connect(&mut screen);
    screen.harness.state().save_state();

    assert_eq!(store.load().unwrap().run_tabs, [kept]);
}

// Given: a session file a newer build wrote
// When: the window draws and its state is saved as it closes
// Then: the file's bytes are left as they were
#[test]
fn closing_keeps_a_file_this_build_cannot_read() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    let bytes = format!(
        r#"{{"version": {}, "layout": null}}"#,
        crate::core_client::persistence::VERSION + 1
    )
    .into_bytes();
    std::fs::write(store.path(), &bytes).unwrap();
    let mut screen = restored(store.clone(), true);
    screen.harness.run_steps(1);

    screen.harness.state().save_state();

    assert_eq!(std::fs::read(store.path()).unwrap(), bytes);
}

// Given: a session file whose JSON is broken: cut off in the middle, and not JSON at all
// When: the window draws and its state is saved as it closes
// Then: the file's bytes are left as they were, so that what can be read of it is not lost
#[test]
fn closing_keeps_a_file_whose_json_is_broken() {
    let cut_off = format!(
        r#"{{"version": {}, "layout": {{"main": {{"type": "tabs", "tabs": [{{"kind": "proj"#,
        crate::core_client::persistence::VERSION
    );
    for broken in [cut_off.as_str(), "this is not json"] {
        let dir = tempfile::tempdir().unwrap();
        let store = ClientStateStore::in_config_dir(dir.path());
        std::fs::write(store.path(), broken.as_bytes()).unwrap();
        let mut screen = restored(store.clone(), true);
        screen.harness.run_steps(1);

        screen.harness.state().save_state();

        assert_eq!(
            std::fs::read(store.path()).unwrap(),
            broken.as_bytes(),
            "{broken}"
        );
    }
}

// Given: a session file with Plan in a window at 400x300 and Diff in one saved too small
// When: the window draws, Plan's window is folded, and the state is saved
// Then: Plan's window keeps the rect it had open, and Diff's is saved at the usable size
//       egui opened it at
#[test]
fn a_floating_window_keeps_its_open_rect() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    let window = |kind: &str, width: f32, height: f32| {
        serde_json::json!({
            "rect": {"x": 200.0, "y": 150.0, "width": width, "height": height},
            "root": {"type": "tabs", "tabs": [{"kind": kind}]},
        })
    };
    let main = serde_json::json!({
        "type": "split", "direction": "horizontal", "fraction": 0.3,
        "first": {"type": "tabs", "tabs": [{"kind": "projects"}]},
        "second": {"type": "tabs", "tabs": [{"kind": "conversation"}, {"kind": "notifications"}]},
    });
    let file = serde_json::json!({"version": crate::core_client::persistence::VERSION, "layout": {
        "main": main,
        "windows": [window("plan", 400.0, 300.0), window("diff", 1.0, 1.0)],
    }});
    std::fs::write(store.path(), serde_json::to_vec(&file).unwrap()).unwrap();
    let mut screen = restored(store.clone(), true);
    screen.settle();
    let dock = &mut screen.harness.state_mut().dock;
    let plan = dock.find_tab(&CoreTab::Plan).unwrap();
    dock.leaf_mut(plan.node_path()).unwrap().collapsed = true;
    screen.harness.run_steps(1);

    screen.harness.state().save_state();

    let windows = store.load().unwrap().layout.unwrap().windows;
    let rect = |kind: &str| {
        windows
            .iter()
            .find(|window| serde_json::to_value(&window.root).unwrap()["tabs"][0]["kind"] == kind)
            .and_then(|window| window.rect)
            .unwrap_or_else(|| panic!("{kind} has a rect"))
    };
    let plan = rect("plan");
    assert_eq!((plan.x, plan.y), (200.0, 150.0));
    assert!((plan.width - 400.0).abs() < 1.0, "{plan:?}");
    assert!((plan.height - 300.0).abs() < 1.0, "{plan:?}");
    let diff = rect("diff");
    assert!(diff.width >= 64.0 && diff.height >= 64.0, "{diff:?}");
}

const LANE_ROW: &str = "↳ Auth regression tests";

// Given: a session file that kept thr-1, the lane's lead, folded
// When: the window opens and connects
// Then: the lane stays hidden under it, while without the fold it is shown
#[test]
fn a_thread_folded_before_the_restart_stays_folded() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    store
        .save(&SavedState {
            folded_threads: vec![ThreadId::new("thr-1").unwrap()],
            ..SavedState::default()
        })
        .unwrap();
    let mut folded = restored(store, true);
    folded.settle();
    folded.harness.get_by_label("Expand children of thr-1");
    assert!(folded.harness.query_by_label(LANE_ROW).is_none());

    let dir = tempfile::tempdir().unwrap();
    let mut open = restored(ClientStateStore::in_config_dir(dir.path()), true);
    open.settle();
    open.harness.get_by_label(LANE_ROW);
}

// Given: a window whose lead thread is shown unfolded
// When: the person folds it and the state is saved, then a new window reads the file
// Then: the new window shows the thread folded, and unfolding it there saves it unfolded
#[test]
fn folding_and_unfolding_a_thread_is_kept_across_windows() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    store.save(&SavedState::default()).unwrap();
    let mut first = restored(store.clone(), true);
    first.settle();
    first
        .harness
        .get_by_label("Collapse children of thr-1")
        .click();
    first.settle();
    first.harness.state().save_state();
    assert_eq!(
        store.load().unwrap().folded_threads,
        [ThreadId::new("thr-1").unwrap()]
    );

    let mut second = restored(store.clone(), true);
    second.settle();
    second
        .harness
        .get_by_label("Expand children of thr-1")
        .click();
    second.settle();
    second.harness.state().save_state();
    assert!(store.load().unwrap().folded_threads.is_empty());
}

#[test]
fn folding_and_unfolding_a_project_is_kept_across_windows() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    let mut first = restored(store.clone(), true);
    first.settle();
    first.harness.get_by_label("Refactor storage writer");
    first
        .harness
        .get_by_label("Collapse threads of evorch")
        .click();
    first.settle();
    first.harness.state().save_state();
    let folded = [ProjectId::new("proj-1").unwrap()].into();
    assert_eq!(store.load().unwrap().collapsed_projects, folded);

    let snapshot = std::mem::take(&mut first.shared.lock().unwrap().cache);
    let mut second = restored_from(
        store.clone(),
        false,
        Shared {
            cache: Default::default(),
            ..populated()
        },
    );
    second.harness.run_steps(2);
    second.harness.state().save_state();
    assert_eq!(store.load().unwrap().collapsed_projects, folded);

    second.shared.lock().unwrap().cache = snapshot;
    connect(&mut second);
    second.harness.get_by_label("Expand threads of evorch");
    second.harness.get_by_label("Collapse threads of website");
    second.harness.get_by_label("Landing page copy");
    assert!(
        second
            .harness
            .query_by_label("Refactor storage writer")
            .is_none()
    );
    second.capture("restored-fold");

    second
        .harness
        .get_by_label("Expand threads of evorch")
        .click();
    second.settle();
    second.harness.run_steps(1);
    second.harness.get_by_label("Refactor storage writer");
    second.harness.state().save_state();
    assert!(store.load().unwrap().collapsed_projects.is_empty());
}

fn no_workspace_command(actions: Vec<Action>) {
    assert!(
        actions.iter().all(|action| !matches!(
            action,
            Action::Feature(FeatureAction {
                request: FeatureRequest::Command(Command::Workspace(_)),
                ..
            })
        )),
        "local sidebar actions must not send workspace commands"
    );
}

#[test]
fn hidden_projects_can_be_restored_by_id_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = save_selection(dir.path(), selection("proj-1", Some("thr-1")));
    let mut first = restored(store.clone(), true);
    first
        .shared
        .lock()
        .unwrap()
        .features
        .begin_session(&[], vec![]);
    // Leave the access queries unanswered: hiding does not require a core reply.
    first.harness.run_steps(2);
    first
        .harness
        .get_by_label("Collapse threads of evorch")
        .click();
    first.harness.run_steps(2);
    first
        .harness
        .get_all_by_label("Project settings")
        .next()
        .unwrap()
        .click();
    first.harness.run_steps(2);
    first.harness.get_by_label("Trust: …");
    first.harness.get_by_label("Hide from project list").click();
    let untrusted = |_: &WorkspaceQuery, reply: &mut WorkspaceReply| {
        if let WorkspaceReply::ProjectAccess(access) = reply {
            access.trust = TrustLevel::Unapproved;
        }
    };
    no_workspace_command(first.settle_with(&untrusted));
    first.harness.get_by_label("Hidden projects (1)");
    assert!(first.harness.query_by_label("evorch").is_none());
    assert_eq!(
        first.harness.state().selected,
        Some(ThreadId::new("thr-1").unwrap())
    );
    {
        let shared = first.shared.lock().unwrap();
        let model = shared.features.workspace().unwrap().model();
        assert_eq!(
            model
                .project_list(&shared.cache)
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            ["proj-1", "proj-2"]
        );
    }
    for label in ["Collapse all projects", "Expand all projects"] {
        first.harness.get_by_label(label).click();
        no_workspace_command(first.settle_with(&untrusted));
        first.harness.run_steps(1);
    }
    first.harness.get_by_label("Project settings").click();
    no_workspace_command(first.settle_with(&untrusted));
    first.harness.run_steps(2);
    first.harness.get_by_label("Approve project");
    first.harness.get_by_label("Hide from project list").click();
    no_workspace_command(first.settle_with(&untrusted));
    first.harness.run_steps(2);
    first.harness.get_by_label("All projects are hidden");
    assert!(first.harness.query_by_label("No projects yet").is_none());
    first.harness.state().save_state();
    let saved = store.load().unwrap();
    let proj_1 = ProjectId::new("proj-1").unwrap();
    let proj_2 = ProjectId::new("proj-2").unwrap();
    assert_eq!(saved.collapsed_projects, [proj_1.clone()].into());
    assert_eq!(
        saved.hidden_projects,
        [proj_1.clone(), proj_2.clone()].into()
    );
    assert_eq!(saved.selection, Some(selection("proj-1", Some("thr-1"))));

    let mut second = restored(store.clone(), true);
    second
        .shared
        .lock()
        .unwrap()
        .features
        .begin_session(&[], vec![]);
    let renamed = |_: &WorkspaceQuery, reply: &mut WorkspaceReply| {
        if let WorkspaceReply::Projects(page) = reply {
            page.items[0].display_name = "website".into();
        }
    };
    second.settle_with(&renamed);
    second.harness.get_by_label("All projects are hidden");
    second.harness.get_by_label("Hidden projects (2)").click();
    second.settle_with(&renamed);
    second.harness.run_steps(2);
    second.harness.get_by_label("website (proj-2)");
    second.capture("all-hidden");
    second.harness.get_by_label("website (proj-1)").click();
    no_workspace_command(second.settle_with(&renamed));
    second.harness.run_steps(1);
    second.harness.get_by_label("Hidden projects (1)");
    second.harness.get_by_label("Expand threads of website");
    assert!(second.harness.query_by_label("Landing page copy").is_none());
    assert_eq!(
        second.harness.state().selected,
        Some(ThreadId::new("thr-1").unwrap())
    );
    assert_eq!(second.harness.state().project, Some(proj_1));
    second.capture("one-restored");
    second.harness.state().save_state();
    assert_eq!(store.load().unwrap().hidden_projects, [proj_2].into());
}

#[test]
fn fallback_projects_omit_saved_hidden_rows_without_a_connection() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    store
        .save(&SavedState {
            hidden_projects: [ProjectId::new("proj-1").unwrap()].into(),
            ..SavedState::default()
        })
        .unwrap();
    let mut screen = restored(store, false);
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Collapse threads of website");
    assert!(
        screen
            .harness
            .query_by_label("Collapse threads of evorch")
            .is_none()
    );
    assert!(
        screen
            .harness
            .query_by_label("Refactor storage writer")
            .is_none()
    );
}

// Given: a session file that hid the lane list of thr-1, as an earlier version saved it
// When: a window reads it and saves, and a new one reads that and shows the lanes
// Then: the list stays hidden across windows until it is shown, and showing it saves no hidden
//       list again
#[test]
fn a_hidden_lane_list_is_kept_across_windows_until_shown() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    store
        .save(&SavedState {
            closed_lanes: [ThreadId::new("thr-1").unwrap()].into(),
            ..SavedState::default()
        })
        .unwrap();
    let mut first = restored(store.clone(), true);
    first.settle();
    assert!(first.harness.query_by_label(LANE_ROW).is_none());
    first.harness.state().save_state();
    assert_eq!(
        store.load().unwrap().closed_lanes,
        [ThreadId::new("thr-1").unwrap()]
    );

    let mut second = restored(store.clone(), true);
    second.settle();
    assert!(second.harness.query_by_label(LANE_ROW).is_none());
    second.harness.get_by_label("Show lanes (1)").click();
    second.settle();
    second.harness.run_steps(2);
    second.harness.get_by_label(LANE_ROW);
    second.harness.state().save_state();
    assert!(store.load().unwrap().closed_lanes.is_empty());
}

/// The fixture with thr-1's lane list grown to eight lanes: "Lane 1" to "Lane 7" besides
/// "Auth regression tests".
fn populated_with_many_lanes() -> Shared {
    let mut shared = populated();
    for number in 1..=7u64 {
        let id = format!("thr-lane-{number}");
        let thread: ThreadSummary = view(json!({
            "id": id, "project": "proj-1", "title": format!("Lane {number}"), "state": "idle",
            "lead_thread": "thr-1", "revision": "3",
            "updated_at": (1_793_800_000_000 + number * 1000).to_string(),
        }));
        shared.cache.threads.insert(id, thread);
    }
    shared
}

/// How many of thr-1's eight lanes show.
fn lane_rows_shown(screen: &Screen) -> usize {
    [
        "Auth regression tests",
        "Lane 1",
        "Lane 2",
        "Lane 3",
        "Lane 4",
        "Lane 5",
        "Lane 6",
        "Lane 7",
    ]
    .into_iter()
    .filter(|title| {
        let label = format!("↳ {title}");
        screen.harness.query_by_label(&label).is_some()
    })
    .count()
}

// Given: a window whose thr-1 has eight lanes, "See more" pressed so all eight show, its lane
//        list not hidden
// When: the state is saved and a new window reads the file
// Then: nothing is saved as hidden, and the new window shows the list open at five lanes with
//       "See more (3)", not at the eight the first window showed
#[test]
fn what_see_more_showed_is_not_kept_across_windows() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    store.save(&SavedState::default()).unwrap();
    let mut first = restored_from(store.clone(), true, populated_with_many_lanes());
    first.settle();
    assert_eq!(lane_rows_shown(&first), 5);
    first.harness.get_by_label("See more (3)").click();
    first.settle();
    first.harness.run_steps(2);
    assert_eq!(lane_rows_shown(&first), 8);
    first.harness.state().save_state();
    assert!(store.load().unwrap().closed_lanes.is_empty());

    let mut second = restored_from(store, true, populated_with_many_lanes());
    second.settle();
    assert_eq!(lane_rows_shown(&second), 5);
    second.harness.get_by_label("See more (3)");
    assert!(second.harness.query_by_label("Less").is_none());
}

// Given: a session file written before lane lists were open at first, whose only lane
//        field is the old `opened_lanes` naming thr-1 (no `closed_lanes`)
// When: the file is loaded and the window opens and connects
// Then: nothing is hidden and thr-1's lane shows; the old field is not read as hidden lists
#[test]
fn a_session_file_with_the_old_lane_field_shows_every_lane_list() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(crate::core_client::persistence::FILE_NAME),
        format!(
            r#"{{"version": {}, "opened_lanes": ["thr-1"]}}"#,
            crate::core_client::persistence::VERSION
        ),
    )
    .unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    assert!(store.load().unwrap().closed_lanes.is_empty());

    let mut screen = restored(store, true);
    screen.settle();
    screen.harness.get_by_label(LANE_ROW);
}

/// A window restored on a named subagent tab (run-9, a child of thr-1's root) with a file
/// tab in front of the Subagents tab, so that tab is never drawn; the cache holds run-9 in
/// `phase`. Returns the window with the actions its connecting left.
fn restored_named_subagent(phase: &str) -> (Screen, Vec<Action>) {
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("NOTES.md");
    std::fs::write(&notes, "# Notes\n").unwrap();
    let mut dock = shell::default_dock();
    let mut files = super::super::local::files::FileTabs::default();
    let file = CoreTab::File(files.open(notes));
    shell::place_beside(&mut dock, file, CoreTab::Feature(FeatureId::Execution));
    shell::focus(&mut dock, file);
    let pane = crate::core_client::run_tabs::RunPane {
        thread: ThreadId::new("thr-1").unwrap(),
        run: RunId::new("run-9").unwrap(),
        name: "tester".into(),
        child: true,
    };
    let store = ClientStateStore::in_config_dir(&dir.path().join("config"));
    store
        .save(&SavedState {
            layout: crate::core_client::persistence::extract(
                &dock,
                &files,
                &crate::core_client::persistence::WindowRects::default(),
            ),
            run_tabs: vec![pane],
            selection: Some(selection("proj-1", Some("thr-1"))),
            ..SavedState::default()
        })
        .unwrap();
    let mut screen = restored(store, false);
    set_run_phase(&screen, phase);
    screen.harness.run_steps(1);
    let asked = connect(&mut screen);
    (screen, asked)
}

fn set_run_phase(screen: &Screen, phase: &str) {
    let run: RunSummary = view(json!({
        "id": "run-9", "thread": "thr-1", "parent_run": "run-1",
        "role": "worker", "phase": phase, "revision": "4",
    }));
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .insert("run-9".into(), run);
}

/// Runs frames and answers every read of run-9 with `model` (none for a run only history
/// remains of); returns how many reads were asked for run-9.
fn answer_run_reads(screen: &mut Screen, asked: &mut Vec<Action>, model: Option<&str>) -> usize {
    let mut reads = 0;
    for _ in 0..4 {
        screen.harness.run_steps(2);
        asked.extend(screen.settle());
        for action in std::mem::take(asked) {
            let Action::Feature(FeatureAction {
                feature: FeatureId::Execution,
                tag,
                request: FeatureRequest::Query(Query::Execution(ExecutionQuery::GetRun(target))),
            }) = action
            else {
                continue;
            };
            assert_eq!(target.thread.as_str(), "thr-1");
            let (parent, name, model) = match target.run.as_str() {
                "run-1" => (None, "root", Some("work/root")),
                "run-9" => {
                    reads += 1;
                    (Some("run-1"), "tester", model)
                }
                run => panic!("unexpected GetRun for {run}"),
            };
            let detail = json!({"summary": {"id": target.run, "thread": target.thread,
                    "parent_run": parent, "role": "worker", "phase": "running",
                    "revision": "4"},
                "name": name, "model": model, "lifecycle": "active", "source": "live",
                "child_count": 0, "revision": "4"});
            let reply = FeatureReply::Query(Ok(view(
                json!({"type": "execution", "payload": {"type": "run", "payload": detail}}),
            )));
            screen
                .shared
                .lock()
                .unwrap()
                .features
                .reply(FeatureId::Execution, tag, reply);
        }
    }
    screen.harness.run_steps(2);
    reads
}

fn run_9_model(screen: &Screen) -> Option<String> {
    let state = screen.harness.state();
    let (_, tab) = state
        .run_tabs
        .iter()
        .find(|(_, tab)| tab.run.as_str() == "run-9")
        .unwrap();
    tab.model.clone()
}

// Given: a session file that kept a named subagent tab of thr-1 while a file tab hid the
//        Subagents tab, and run-9 is live
// When: the window connects
// Then: the run is read once although the tab has its name, and the answer's model is the
//       tab's
#[test]
fn a_restored_named_subagent_tab_reads_its_model_while_subagents_stays_hidden() {
    let (mut screen, mut asked) = restored_named_subagent("running");

    let reads = answer_run_reads(&mut screen, &mut asked, Some("work/gpt-5"));

    assert_eq!(reads, 1);
    assert_eq!(run_9_model(&screen).as_deref(), Some("work/gpt-5"));
}

// Given: the same window, but only history remains of run-9 (the core restarted)
// When: the tab's run is read, and then the parent's message resumes the run
// Then: the first read finds no model and is not repeated while the run rests; once the run
//       works it is read once more, and the model it reports is the tab's
#[test]
fn a_history_only_run_that_resumes_gets_its_model_while_subagents_stays_hidden() {
    let (mut screen, mut asked) = restored_named_subagent("done");

    assert_eq!(answer_run_reads(&mut screen, &mut asked, None), 1);
    assert_eq!(answer_run_reads(&mut screen, &mut asked, None), 0);
    assert_eq!(run_9_model(&screen), None);

    set_run_phase(&screen, "running");
    assert_eq!(
        answer_run_reads(&mut screen, &mut asked, Some("work/gpt-5")),
        1
    );
    assert_eq!(run_9_model(&screen).as_deref(), Some("work/gpt-5"));
    assert_eq!(answer_run_reads(&mut screen, &mut asked, None), 0);
}

fn right_top_leaf(screen: &Screen) -> Vec<CoreTab> {
    let dock = &screen.harness.state().dock;
    let path = dock
        .find_tab(&CoreTab::Feature(FeatureId::Execution))
        .expect("the Subagents tab");
    dock.leaf(path.node_path()).unwrap().tabs.clone()
}

// Given: a session file of version 1, from before the Shell jobs and Working note tabs,
//        with Subagents and Teams, a selection, a run tab and a folded thread
// When: the window opens, a tab is closed, and its state is saved as it closes (no explicit
//       save), then the window opens again, and the closed tab is opened from Panels
// Then: the first window shows the three default tabs in order, with nothing of the old
//       file used and the file untouched until the close; the file is then of this version;
//       the second window has the tab closed, and Panels brings it back
#[test]
fn an_older_session_file_opens_the_default_tabs_and_a_tab_closed_there_stays_closed() {
    use crate::core_client::persistence::VERSION;
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    let old = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "layout": {"main": {
            "type": "split", "direction": "horizontal", "fraction": 0.3,
            "first": {"type": "tabs", "tabs": [{"kind": "projects"}]},
            "second": {"type": "split", "direction": "horizontal", "fraction": 0.7,
                "first": {"type": "tabs", "tabs": [{"kind": "conversation"}, {"kind": "notifications"}]},
                "second": {"type": "tabs", "active": 1, "tabs": [
                    {"kind": "feature", "feature": "execution"},
                    {"kind": "feature", "feature": "teams"},
                ]},
            },
        }},
        "run_tabs": [{"thread": "thr-2", "run": "run-old"}],
        "selection": {"project": "proj-1", "thread": "thr-2"},
        "folded_threads": ["thr-1"],
    }))
    .unwrap();
    std::fs::write(store.path(), &old).unwrap();
    let execution = CoreTab::Feature(FeatureId::Execution);
    let default_tabs = [
        CoreTab::Decisions,
        execution,
        CoreTab::ShellJobs,
        CoreTab::WorkingNote,
    ];

    let mut screen = restored(store.clone(), true);
    screen.settle();
    assert_eq!(right_top_leaf(&screen), default_tabs);
    assert_eq!(screen.front_of_leaf(execution), CoreTab::Decisions);
    assert_eq!(screen.harness.state().selected, None);
    assert_eq!(std::fs::read(store.path()).unwrap(), old);

    let dock = &mut screen.harness.state_mut().dock;
    let path = dock.find_tab(&CoreTab::ShellJobs).unwrap();
    dock.remove_tab(path);
    screen.harness.run_steps(2);
    screen.harness.state().save_state();

    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.path()).unwrap()).unwrap();
    assert_eq!(saved["version"], serde_json::json!(VERSION));
    assert!(store.load().unwrap().run_tabs.is_empty());

    let mut screen = restored(store.clone(), true);
    screen.settle();
    assert_eq!(
        right_top_leaf(&screen),
        [CoreTab::Decisions, execution, CoreTab::WorkingNote]
    );
    assert!(screen.harness.query_by_label("Shell jobs tab").is_none());

    screen.harness.get_by_label("⚙").click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Panels").click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Shell jobs").click();
    screen.harness.run_steps(2);
    assert_eq!(right_top_leaf(&screen), default_tabs);
}

// Given: a thread of the "website" project is open
// When: the title of the "evorch" project row is clicked, twice
// Then: its threads fold and unfold, and the project and thread shown do not change
#[test]
fn clicking_a_project_title_only_folds_its_threads() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.harness.get_by_label("Landing page copy").click();
    screen.settle();
    let open = (
        screen.harness.state().project.clone(),
        screen.harness.state().selected.clone(),
    );
    assert_eq!(open.0, Some(ProjectId::new("proj-2").unwrap()));
    assert!(open.1.is_some(), "a thread is open");
    screen.harness.get_by_label("Refactor storage writer");

    screen.harness.get_by_label("evorch").click();
    screen.settle();
    screen.harness.get_by_label("Expand threads of evorch");
    assert!(
        screen
            .harness
            .query_by_label("Refactor storage writer")
            .is_none()
    );
    screen.harness.get_by_label("evorch").click();
    screen.settle();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Collapse threads of evorch");
    screen.harness.get_by_label("Refactor storage writer");

    let now = (
        screen.harness.state().project.clone(),
        screen.harness.state().selected.clone(),
    );
    assert_eq!(now, open);
}
