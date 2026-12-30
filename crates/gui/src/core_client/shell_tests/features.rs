//! The Features modal in the full window: the ⚙ menu opens it over the core's view, one Save
//! sends the changed sections, the restart band follows the view, and the Pull requests tab
//! opens it and follows its result.
use super::*;
use egui::accesskit::Role;
use egui_kittest::kittest::NodeT;
use std::cell::Cell;
use workbench_protocol::{
    commands::{CommandReply, CommandResult},
    namespaces::{
        pull_requests::{PullRequestsQuery, PullRequestsReply},
        settings::{
            BrowserFeature, FeatureSection, FeatureSettingsView, FeatureValues, PullRequestFeature,
            SettingsCommand, SettingsOperationKind, SettingsOperationView, SettingsQuery,
            SettingsReply, SettingsResult, SettingsRevision, ThreadCleanupFeature,
        },
    },
    operation::{OperationState, OperationView},
};

pub(super) fn values(pull_requests_on: bool) -> FeatureValues {
    FeatureValues {
        pull_requests: PullRequestFeature {
            enabled: pull_requests_on,
            auto_fix_enabled: false,
            include_in_review: true,
            pending_poll_seconds: 30,
            stable_poll_seconds: 300,
            timeout_seconds: 30,
        },
        agent_web_tools: true,
        sandbox_escalation: Default::default(),
        browser: BrowserFeature {
            enabled: true,
            executable: None,
            max_pages: 8,
            max_tabs: 4,
            coordinate_actions: false,
        },
        thread_cleanup: ThreadCleanupFeature {
            auto_archive_after_days: 0,
            closed_lane_archive_after_days: 1,
            archived_delete_after_days: 30,
        },
        self_improvement: workbench_protocol::namespaces::settings::SelfImprovementFeature {
            enabled: false,
            boundary_learning: false,
            max_candidates: 200,
            daily_limit: 20,
        },
        issue_reporting:
            workbench_protocol::namespaces::improvement::submission::ReportingMode::Confirm,
        idle_compaction: workbench_protocol::namespaces::settings::IdleCompactionFeature {
            enabled: false,
            threshold_percent: 40,
            compaction_enabled: true,
            providers: vec![],
        },
        web_access: workbench_protocol::namespaces::settings::WebAccessFeature {
            enabled: false,
            port: 7878,
            allowed_hosts: Some(Vec::new()),
            allowed_hosts_count: 0,
            allowed_origins_count: 0,
        },
        run_js: workbench_protocol::namespaces::settings::RunJsFeature {
            enabled: false,
            scopes: Some(vec!["worker:wide".into(), "worker:focused".into()]),
            scopes_count: 2,
        },
    }
}

/// What the core offers run_js to: the Worker's categories and the Reviewer's.
pub(super) fn run_js_options(
    available: bool,
) -> workbench_protocol::namespaces::settings::RunJsOptions {
    use workbench_protocol::namespaces::settings::{RunJsOptions, RunJsRoleOption};
    RunJsOptions {
        available,
        roles: vec![
            RunJsRoleOption {
                role: "worker".into(),
                categories: vec!["quick".into(), "wide".into(), "focused".into()],
            },
            RunJsRoleOption {
                role: "reviewer".into(),
                categories: vec!["plan-review".into()],
            },
        ],
    }
}

pub(super) fn view(
    revision: char,
    saved: FeatureValues,
    restart: &[FeatureSection],
) -> FeatureSettingsView {
    let mut running = saved.clone();
    // What the core runs differs from the file in the sections that wait for a restart.
    if restart.contains(&FeatureSection::Browser) {
        running.browser.enabled = false;
    }
    FeatureSettingsView {
        revision: SettingsRevision::new(revision.to_string().repeat(64)).unwrap(),
        saved,
        running,
        restart_pending: restart.to_vec(),
        idle_defaults: vec![],
        problem: None,
        web_access: None,
        run_js: run_js_options(true),
    }
}

fn thread_read(thread: &ThreadId, tracking: bool) -> ThreadPullRequest {
    let mut read = pull_request_read(thread);
    read.tracking_enabled = tracking;
    read.links.clear();
    read.focus = None;
    read
}

use workbench_protocol::namespaces::pull_requests::ThreadPullRequest;

fn pull_request_read(thread: &ThreadId) -> ThreadPullRequest {
    serde_json::from_value(json!({
        "thread": thread.as_str(),
        "tracking_enabled": true,
        "lifecycle_revision": "3",
        "transition_seq": "1",
        "links": [],
        "candidates": [],
    }))
    .unwrap()
}

/// What the core answers: the feature view in `current`, and the pull request reads with
/// tracking as `tracking` says. Returns the settings commands sent.
struct Core {
    current: std::cell::RefCell<FeatureSettingsView>,
    tracking: Cell<bool>,
    reads: Cell<usize>,
}

impl Screen {
    fn serve_features(&mut self, core: &Core) -> Vec<SettingsCommand> {
        let mut commands = Vec::new();
        for _ in 0..16 {
            self.harness.run_steps(1);
            while let Ok(action) = self.actions.try_recv() {
                let Action::Feature(FeatureAction {
                    feature,
                    tag,
                    request,
                }) = action
                else {
                    continue;
                };
                let reply = match request {
                    FeatureRequest::Query(Query::Workspace(query)) => {
                        FeatureReply::Query(Ok(QueryReply::Workspace(answer(&query))))
                    }
                    FeatureRequest::Query(Query::PullRequests(
                        PullRequestsQuery::GetThreadPullRequest { thread, .. },
                    )) => {
                        core.reads.set(core.reads.get() + 1);
                        FeatureReply::Query(Ok(QueryReply::PullRequests(
                            PullRequestsReply::Thread(Box::new(thread_read(
                                &thread,
                                core.tracking.get(),
                            ))),
                        )))
                    }
                    FeatureRequest::Query(Query::Settings(
                        SettingsQuery::GetFeatureSettings {},
                    )) => FeatureReply::Query(Ok(QueryReply::Settings(
                        SettingsReply::FeatureSettings(Box::new(core.current.borrow().clone())),
                    ))),
                    FeatureRequest::Command(workbench_protocol::commands::Command::Settings(
                        command @ SettingsCommand::SaveFeatureSettings(_),
                    )) => {
                        let SettingsCommand::SaveFeatureSettings(save) = &command else {
                            unreachable!()
                        };
                        let reply = FeatureReply::Command(Ok(CommandReply::with_result(
                            CommandResult::Settings(SettingsResult::Operation(
                                SettingsOperationView {
                                    route_append: None,
                                    operation: OperationView {
                                        operation_id: save.operation_id.clone(),
                                        state: OperationState::Ready,
                                        revision: Revision(1),
                                        result: None,
                                    },
                                    kind: SettingsOperationKind::SaveFeatureSettings,
                                    revision: None,
                                    message: None,
                                },
                            )),
                        )));
                        commands.push(command);
                        reply
                    }
                    _ => continue,
                };
                self.shared
                    .lock()
                    .unwrap()
                    .features
                    .reply(feature, tag, reply);
            }
        }
        commands
    }

    fn open_features_from_menu(&mut self, core: &Core) {
        self.serve_features(core);
        self.harness.get_by_label("⚙").click();
        self.harness.run_steps(2);
        self.harness.get_by_label_contains("Features").click();
        self.serve_features(core);
        self.harness.run_steps(8);
    }

    fn switch(&mut self, label: &str) {
        // The cards below the first screenful are reached by scrolling, as by a person.
        self.harness
            .get_by_role_and_label(Role::CheckBox, label)
            .scroll_to_me();
        self.harness.run_steps(6);
        self.harness
            .get_by_role_and_label(Role::CheckBox, label)
            .click();
        self.harness.run_steps(4);
    }

    fn enabled(&self, label: &str) -> bool {
        !self
            .harness
            .get_by_role_and_label(Role::Button, label)
            .accesskit_node()
            .is_disabled()
    }
}

// Given: a core whose browser is saved on but runs off (a restart is waiting)
// When: ⚙ → Features
// Then: the nine cards and nothing else are drawn, each with its one-line summary and an ⓘ, the band
//       names the browser and offers the way to the Restart screen, the web tools, run_js and PR view
//       say they apply now, and nothing is sent before Save
#[test]
fn the_features_modal_shows_nine_cards_and_the_restart_band() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let core = Core {
        current: view('a', values(true), &[FeatureSection::Browser]).into(),
        tracking: Cell::new(true),
        reads: Cell::new(0),
    };
    let fronts = screen.dock_fronts();
    screen.open_features_from_menu(&core);
    let harness = &screen.harness;
    for title in [
        "Sandbox review",
        "Pull request view",
        "Agent web tools",
        "run_js (experimental)",
        "Agent browser",
        "Thread cleanup",
        "Idle compaction",
        "Web access",
        "Cloud (Fly.io)",
    ] {
        assert!(harness.get_all_by_label(title).count() >= 1, "{title}");
        harness.get_by_label(&format!("About {title}"));
    }
    assert_eq!(harness.get_all_by_label_contains("Applies now").count(), 7);
    assert!(
        harness
            .query_all_by_label_contains("Restart to apply")
            .count()
            >= 2
    );
    harness.get_by_label("Agent browser: restart to apply");
    harness.get_by_label("Restart core");
    assert!(
        harness.query_by_label("Session only").is_none(),
        "no session-only switch"
    );
    assert!(!screen.enabled("Save"), "nothing to save yet");
    screen.capture("features");
    assert!(screen.serve_features(&core).is_empty());

    screen.harness.get_by_label("Restart core").click();
    screen.harness.run_steps(3);
    assert!(
        !std::iter::from_fn(|| screen.actions.try_recv().ok())
            .any(|action| super::footer::is_lifecycle_action(&action))
    );
    assert!(screen.harness.query_by_label("Agent browser").is_none());
    screen.harness.get_by_label("Core");
    screen.core_tab("Stop tab");
    screen.harness.get_by_label("Confirm core stop");
    assert_eq!(screen.dock_fronts(), fronts);
    assert!(
        screen
            .harness
            .state()
            .dock
            .find_tab(&CoreTab::Feature(FeatureId::Restart))
            .is_none()
    );
}

// Given: the Features modal on a view whose web tools are saved on
// When: the draft is flipped, and then on a view whose running value differs from the saved one
// Then: the card names the running value only when it differs from the saved one, whatever
//       the unsaved draft says, and the ⓘ of a card carries the full words on hover
#[test]
fn the_web_tools_card_names_the_running_value_only_when_it_differs_from_the_saved_one() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let core = Core {
        current: view('a', values(true), &[]).into(),
        tracking: Cell::new(true),
        reads: Cell::new(0),
    };
    screen.open_features_from_menu(&core);
    assert_eq!(
        screen.harness.query_all_by_label_contains("Now:").count(),
        0
    );
    screen.switch("Agent web tools");
    screen.harness.get_by_label_contains("1 unsaved change");
    assert_eq!(
        screen.harness.query_all_by_label_contains("Now:").count(),
        0,
        "an unsaved draft is not compared"
    );
    assert!(
        screen
            .harness
            .query_by_label_contains("Running core")
            .is_none()
    );
    screen.harness.get_by_label("About Agent web tools").hover();
    screen.harness.run_steps(4);
    screen.harness.get_by_label(
        "Each call still follows the tool policy. A run that already started keeps the tools it was sent.",
    );

    let mut differs = view('a', values(true), &[]);
    differs.running.agent_web_tools = false;
    let mut screen = self::screen(egui::vec2(1440.0, 900.0));
    let core = Core {
        current: differs.into(),
        tracking: Cell::new(true),
        reads: Cell::new(0),
    };
    screen.open_features_from_menu(&core);
    screen.harness.get_by_label("Now: off");
}

// Given: the Features modal with PR view on, at a wide window, the minimum one and a narrower one
// When: Polling is opened
// Then: each label stays on one line with its own number on its row, and no label or number
//       overlaps another
#[test]
fn the_polling_row_keeps_each_label_with_its_number_at_any_width() {
    for width in [1440.0, 960.0, 560.0] {
        let mut screen = screen(egui::vec2(width, 900.0));
        let core = Core {
            current: view('a', values(true), &[]).into(),
            tracking: Cell::new(true),
            reads: Cell::new(0),
        };
        screen.open_features_from_menu(&core);
        screen.harness.get_by_label("Polling").scroll_to_me();
        screen.harness.run_steps(6);
        screen.harness.get_by_label("Polling").click();
        screen.harness.run_steps(6);
        let mut rects = Vec::new();
        for (label, number) in [
            ("Pending", "Pending poll seconds"),
            ("Stable", "Stable poll seconds"),
            ("Timeout", "Fetch timeout seconds"),
        ] {
            let label = screen.harness.get_by_label(label).rect();
            let number = screen.harness.get_by_label(number).rect();
            assert!(
                label.height() < 1.6 * number.height(),
                "{width}: a label is one line: {label:?}"
            );
            assert!(
                (label.center().y - number.center().y).abs() < label.height(),
                "{width}: {label:?} and {number:?} share a row"
            );
            assert!(
                number.left() >= label.right(),
                "{width}: {label:?} {number:?}"
            );
            assert!(number.right() <= width, "{width}: {number:?}");
            rects.extend([label, number]);
        }
        for (index, rect) in rects.iter().enumerate() {
            for other in &rects[index + 1..] {
                assert!(
                    !rect.intersects(*other),
                    "{width}: {rect:?} overlaps {other:?}"
                );
            }
        }
    }
}

// Given: the Features modal on a view with PR view off
// When: PR view and cleanup are changed and Save is pressed
// Then: one command carries only those two sections, quoting the revision read; Discard
//       before it restores the view
#[test]
fn one_save_sends_only_the_changed_sections_against_the_revision_read() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let core = Core {
        current: view('a', values(false), &[]).into(),
        tracking: Cell::new(false),
        reads: Cell::new(0),
    };
    screen.open_features_from_menu(&core);
    screen.switch("Pull request view");
    screen.harness.run_steps(4);
    screen.harness.get_by_label_contains("1 unsaved change");
    screen.harness.get_by_label("Discard").click();
    screen.harness.run_steps(4);
    assert!(
        screen
            .harness
            .query_by_label_contains("1 unsaved change")
            .is_none()
    );
    screen.switch("Pull request view");
    screen.switch("Archive inactive threads");
    screen.harness.run_steps(4);
    screen.harness.get_by_label_contains("2 unsaved change");
    screen.harness.get_by_label("Save").click();
    let commands = screen.serve_features(&core);
    let [SettingsCommand::SaveFeatureSettings(save)] = commands.as_slice() else {
        panic!("one save was expected: {commands:?}");
    };
    assert_eq!(save.expected_revision.as_str(), "a".repeat(64));
    assert!(save.changes.pull_requests.is_some_and(|pr| pr.enabled));
    assert!(save.changes.thread_cleanup.is_some());
    assert!(save.changes.browser.is_none());
    assert!(save.changes.agent_web_tools.is_none());
}

// Given: the Pull requests tab of a thread while PR view is off
// When: Open Features is pressed, PR view is switched on and saved
// Then: the Features modal opens, and once the save completes the tab reads the thread
//       again and the "off" message is gone, without selecting another thread
#[test]
fn the_pull_requests_tab_opens_features_and_follows_the_saved_result() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let core = Core {
        current: view('a', values(false), &[]).into(),
        tracking: Cell::new(false),
        reads: Cell::new(0),
    };
    screen.serve_features(&core);
    shell::focus(
        &mut screen.harness.state_mut().dock,
        CoreTab::Feature(FeatureId::PullRequests),
    );
    screen.serve_features(&core);
    screen.harness.get_by_label("Pull request view is off");
    screen.capture("pull-requests-off");
    screen.harness.get_by_label("Open Features").click();
    screen.serve_features(&core);
    screen.harness.run_steps(8);
    assert!(screen.harness.get_all_by_label("Agent web tools").count() >= 1);
    let reads = core.reads.get();

    core.tracking.set(true);
    *core.current.borrow_mut() = view('b', values(true), &[]);
    screen.switch("Pull request view");
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Save").click();
    let commands = screen.serve_features(&core);
    assert_eq!(commands.len(), 1);
    assert!(core.reads.get() > reads, "the tab read the thread again");
    assert!(
        screen
            .harness
            .query_by_label("Pull request view is off")
            .is_none()
    );
}

// Given: the smallest window the shell supports
// When: ⚙ → Features is opened
// Then: the footer (Save and Discard) stays inside the window, and the cards past the
//       visible part of the body are reached by scrolling, not cut off
#[test]
fn at_the_minimum_window_size_save_stays_in_view_and_the_cards_scroll() {
    let size = egui::vec2(960.0, 600.0);
    let mut screen = screen(size);
    let core = Core {
        current: view('a', values(true), &[FeatureSection::Browser]).into(),
        tracking: Cell::new(true),
        reads: Cell::new(0),
    };
    screen.open_features_from_menu(&core);
    let inside =
        |rect: egui::Rect| egui::Rect::from_min_size(egui::Pos2::ZERO, size).contains_rect(rect);
    for label in ["Save", "Discard", "Close"] {
        let node = screen.harness.get_by_label(label);
        let bounds = node.accesskit_node().bounding_box().expect(label);
        let rect = egui::Rect::from_min_max(
            egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
            egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
        );
        assert!(inside(rect), "{label} is outside the window: {rect:?}");
    }
    screen.harness.get_by_label("Thread cleanup").scroll_to_me();
    screen.harness.run_steps(4);
    screen.capture("features-min");
    screen
        .harness
        .get_by_role_and_label(Role::CheckBox, "Archive inactive threads");
}

// Given: the Features modal on a view whose global sandbox review is Auto
// When: Yolo is picked, then Discard is pressed, then Yolo and Save
// Then: the pick is an unsaved change that Discard takes back; Save sends only the mode,
//       against the revision read
#[test]
fn the_sandbox_review_is_a_global_default_saved_with_the_other_features() {
    use workbench_protocol::namespaces::settings::{
        SandboxEscalationMode::Yolo, SandboxEscalationPatch,
    };
    for (width, tag) in [(1440.0, "wide"), (520.0, "narrow")] {
        let mut screen = screen(egui::vec2(width, 900.0));
        let core = Core {
            current: view('a', values(false), &[]).into(),
            tracking: Cell::new(false),
            reads: Cell::new(0),
        };
        screen.open_features_from_menu(&core);
        let pick = |screen: &mut Screen| {
            let radio = screen.harness.get_by_role_and_label(
                Role::RadioButton,
                "Yolo \u{2014} No review or confirmation",
            );
            radio.scroll_to_me();
            screen.harness.run_steps(6);
            screen
                .harness
                .get_by_role_and_label(Role::RadioButton, "Yolo \u{2014} No review or confirmation")
                .click();
            screen.harness.run_steps(4);
        };
        pick(&mut screen);
        screen.harness.get_by_label_contains("1 unsaved change");
        screen
            .harness
            .get_by_label_contains("Yolo runs shell commands without the sandbox");
        screen.capture(&format!("features-sandbox-review-{tag}"));
        screen.harness.get_by_label("Discard").click();
        screen.harness.run_steps(4);
        assert!(
            screen
                .harness
                .query_by_label_contains("unsaved change")
                .is_none()
        );
        pick(&mut screen);
        screen.harness.get_by_label("Save").click();
        let commands = screen.serve_features(&core);
        let [SettingsCommand::SaveFeatureSettings(save)] = commands.as_slice() else {
            panic!("one save was expected: {commands:?}");
        };
        assert_eq!(save.expected_revision.as_str(), "a".repeat(64));
        assert_eq!(
            save.changes.sandbox_escalation,
            Some(SandboxEscalationPatch {
                mode: Some(Yolo),
                escalate_to_user_on_deny: None,
            })
        );
        assert!(save.changes.pull_requests.is_none() && save.changes.thread_cleanup.is_none());
    }
}

fn browser_field(screen: &Screen) -> egui_kittest::Node<'_> {
    screen
        .harness
        .get_by_role_and_label(Role::TextInput, "Browser executable")
}

fn hover_says(screen: &mut Screen, text: &str) -> bool {
    screen.harness.run_steps(6);
    screen
        .harness
        .query_all_by_role_and_label(Role::Label, text)
        .next()
        .is_some()
}

// Given: the Features modal with the browser on
// When: the executable field is hovered, the browser is switched off and the field is hovered
//       again, then the browser is switched on and a save of another card is under way
// Then: it says where it looks while it can be edited, to turn the browser on while the browser
//       is off, and only that a save is under way when the browser is on
#[test]
fn the_browser_executable_field_says_why_it_is_off() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let core = Core {
        current: view('a', values(true), &[]).into(),
        tracking: Cell::new(true),
        reads: Cell::new(0),
    };
    screen.open_features_from_menu(&core);
    reveal_browser(&mut screen);
    screen.harness.run_steps(4);
    assert!(!browser_field(&screen).accesskit_node().is_disabled());
    browser_field(&screen).hover();
    assert!(hover_says(&mut screen, "CHROME \u{2192} PATH"));

    screen.switch("Agent browser");
    reveal_browser(&mut screen);
    screen.harness.run_steps(4);
    assert!(browser_field(&screen).accesskit_node().is_disabled());
    browser_field(&screen).hover();
    assert!(hover_says(&mut screen, "Turn on the browser to set this"));
    assert!(!hover_says(&mut screen, "Saving…"));

    screen.switch("Agent browser");
    screen.switch("Agent web tools");
    screen.harness.get_by_label("Save").click();
    screen.harness.run_steps(6);
    reveal_browser(&mut screen);
    screen.harness.run_steps(4);
    assert!(browser_field(&screen).accesskit_node().is_disabled());
    browser_field(&screen).hover();
    assert!(hover_says(&mut screen, "Saving…"));
    assert!(!hover_says(&mut screen, "Turn on the browser to set this"));
}

// Given: the Features modal
// Then: each card's ⓘ is named briefly and carries the full explanation as its description from
//       the first frame, without being hovered
#[test]
fn the_info_marks_of_the_cards_describe_themselves_before_any_hover() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let core = Core {
        current: view('a', values(true), &[]).into(),
        tracking: Cell::new(true),
        reads: Cell::new(0),
    };
    screen.open_features_from_menu(&core);
    for (title, about) in [
        (
            "Agent web tools",
            "Each call still follows the tool policy. A run that already started keeps the tools it was sent.",
        ),
        (
            "Agent browser",
            "Registered when a Chromium or Chrome executable is found.",
        ),
    ] {
        let name = format!("About {title}");
        let mark = screen.harness.get_by_label(&name);
        let node = mark.accesskit_node();
        assert_eq!(node.description().as_deref(), Some(about));
        assert!(
            screen.harness.query_by_label(about).is_none(),
            "{title}: not shown before it is hovered"
        );
    }
}

/// Scrolls the Agent browser card into view, as a person would, before its field is reached.
fn reveal_browser(screen: &mut Screen) {
    screen
        .harness
        .get_by_role_and_label(Role::CheckBox, "Agent browser")
        .scroll_to_me();
    screen.harness.run_steps(6);
}

fn web_values(enabled: bool, hosts: Option<&[&str]>) -> FeatureValues {
    let mut values = values(false);
    values.web_access = workbench_protocol::namespaces::settings::WebAccessFeature {
        enabled,
        port: 7878,
        allowed_hosts: hosts.map(|hosts| hosts.iter().map(|host| (*host).to_owned()).collect()),
        allowed_hosts_count: hosts.map_or(1500, |hosts| hosts.len() as u32),
        allowed_origins_count: 1,
    };
    values
}

fn web_status(
    listening_port: Option<u16>,
    failure: Option<&str>,
    forced: bool,
) -> workbench_protocol::namespaces::settings::WebAccessStatus {
    workbench_protocol::namespaces::settings::WebAccessStatus {
        listening_port,
        failure: failure.map(str::to_owned),
        forced,
    }
}

fn web_core(
    saved: FeatureValues,
    status: workbench_protocol::namespaces::settings::WebAccessStatus,
) -> Core {
    let mut current = view('a', saved, &[]);
    current.web_access = Some(status);
    Core {
        current: current.into(),
        tracking: Cell::new(false),
        reads: Cell::new(0),
    }
}

// Given: the Features modal with Web access saved off and nothing serving
// When: the switch is turned on, and then Save is pressed
// Then: no field shows while it is off; once on, the port, the host names and the origins line
//       show with "Not serving · Save to start", and the one command names only `enabled`
#[test]
fn the_web_access_card_shows_its_fields_only_when_on_and_saves_only_what_changed() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let core = web_core(web_values(false, Some(&[])), web_status(None, None, false));
    screen.open_features_from_menu(&core);
    assert!(screen.harness.get_all_by_label("Web access").count() >= 1);
    screen.harness.get_by_label("About Web access");
    assert!(
        screen
            .harness
            .query_by_label("Allowed host names")
            .is_none()
    );
    screen.reveal_web();
    screen.capture("web-1-off");

    screen.switch("Web access");

    screen.harness.get_by_label("Allowed host names");
    screen
        .harness
        .get_by_label("Comma-separated. Empty allows localhost only.");
    screen
        .harness
        .get_by_label_contains("Allowed origins: 1 in Config file");
    screen
        .harness
        .get_by_label_contains("Not serving \u{b7} Save to start");
    screen.reveal_web();
    screen.capture("web-2-editing");
    screen.harness.get_by_label_contains("1 unsaved change");
    screen.harness.get_by_label("Save").click();
    let commands = screen.serve_features(&core);
    let [SettingsCommand::SaveFeatureSettings(save)] = commands.as_slice() else {
        panic!("one save was expected: {commands:?}");
    };
    let web = save.changes.web_access.clone().expect("a Web access patch");
    assert_eq!(
        (web.enabled, web.port, web.allowed_hosts, web.retry),
        (Some(true), None, None, false)
    );
    assert!(save.changes.pull_requests.is_none() && save.changes.browser.is_none());
}

// Given: the Web access card on a core that serves on 7878
// When: it is drawn, and the address is copied
// Then: it says where it serves, with a Copy button named for the address
#[test]
fn the_web_access_card_says_where_it_serves() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let core = web_core(
        web_values(true, Some(&["evorch.tail1234.ts.net"])),
        web_status(Some(7878), None, false),
    );
    screen.open_features_from_menu(&core);
    screen
        .harness
        .get_by_label("Serving at http://127.0.0.1:7878");
    screen.harness.get_by_label("Copy address");
    screen.reveal_web();
    screen.capture("web-3-serving");
    assert!(
        screen
            .harness
            .query_by_label_contains("Not serving")
            .is_none()
    );
    assert!(screen.harness.query_by_label_contains("Retry").is_none());
}

// Given: a listener that could not start (nothing serves), and one that could not move (still on
//        7878)
// When: Retry is pressed, with and without an unsaved change
// Then: the card says why with a Retry that sends only `enabled` and `retry`, and it is not
//       offered while there are unsaved changes
#[test]
fn a_failed_listener_has_a_retry_that_only_asks_for_the_saved_values_again() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let core = web_core(
        web_values(true, Some(&[])),
        web_status(None, Some("port 7878 is already in use"), false),
    );
    screen.open_features_from_menu(&core);
    screen
        .harness
        .get_by_label_contains("Not serving: port 7878 is already in use");
    screen.reveal_web();
    screen.capture("web-4-failed");
    assert!(
        screen
            .harness
            .query_by_label_contains("Serving at")
            .is_none()
    );
    assert!(screen.enabled("Retry"));
    screen.switch("Agent web tools");
    assert!(!screen.enabled("Retry"), "unsaved changes come first");
    screen.harness.get_by_label("Discard").click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Retry").scroll_to_me();
    screen.harness.run_steps(6);
    screen.harness.get_by_label("Retry").click();
    let commands = screen.serve_features(&core);
    let [SettingsCommand::SaveFeatureSettings(save)] = commands.as_slice() else {
        panic!("one save was expected: {commands:?}");
    };
    assert_eq!(save.expected_revision.as_str(), "a".repeat(64));
    let web = save.changes.web_access.clone().expect("a Web access patch");
    assert_eq!(
        (web.enabled, web.port, web.allowed_hosts, web.retry),
        (Some(true), None, None, true)
    );
    assert!(save.changes.agent_web_tools.is_none());

    let mut screen = self::screen(egui::vec2(1440.0, 900.0));
    let core = web_core(
        web_values(true, Some(&[])),
        web_status(Some(7878), Some("port 8080 is already in use"), false),
    );
    screen.open_features_from_menu(&core);
    screen
        .harness
        .get_by_label_contains("Still on 7878: port 8080 is already in use");
    screen
        .harness
        .get_by_label("Serving at http://127.0.0.1:7878");
    screen.reveal_web();
    screen.capture("web-5-still-on");
}

// Given: a saved host list the view did not carry (too long), and a core started with --web
// When: the card is drawn and saved
// Then: the host names are a count with the way to the Config file and are never sent; --web
//       shows as forced, with the address, whatever the switch says
#[test]
fn an_omitted_host_list_is_never_sent_and_web_is_shown_as_forced() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let core = web_core(web_values(true, None), web_status(Some(7878), None, false));
    screen.open_features_from_menu(&core);
    screen
        .harness
        .get_by_label_contains("Allowed host names: 1500 in Config file");
    assert!(
        screen
            .harness
            .query_by_label("Comma-separated. Empty allows localhost only.")
            .is_none()
    );
    screen.switch("Web access");
    screen.harness.get_by_label("Save").click();
    let commands = screen.serve_features(&core);
    let [SettingsCommand::SaveFeatureSettings(save)] = commands.as_slice() else {
        panic!("one save was expected: {commands:?}");
    };
    let web = save.changes.web_access.clone().expect("a Web access patch");
    assert_eq!((web.enabled, web.allowed_hosts), (Some(false), None));

    let mut screen = self::screen(egui::vec2(1440.0, 900.0));
    let core = web_core(
        web_values(false, Some(&[])),
        web_status(Some(7878), None, true),
    );
    screen.open_features_from_menu(&core);
    screen.harness.get_by_label("Forced on by --web.");
    screen
        .harness
        .get_by_label("Serving at http://127.0.0.1:7878");
    screen.reveal_web();
    screen.capture("web-6-forced");
    assert!(
        screen
            .harness
            .query_by_label_contains("restart to apply")
            .is_none()
    );
}

// Given: a view whose Web access differs from what the core runs, with no failure recorded
// When: the modal is open
// Then: the band names Web access and the card says it waits for a restart
#[test]
fn web_access_waiting_for_a_restart_is_named_by_the_band() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let mut current = view(
        'a',
        web_values(true, Some(&[])),
        &[FeatureSection::WebAccess],
    );
    current.web_access = Some(web_status(Some(7878), None, false));
    let core = Core {
        current: current.into(),
        tracking: Cell::new(false),
        reads: Cell::new(0),
    };
    screen.open_features_from_menu(&core);
    screen.harness.get_by_label("Web access: restart to apply");
    assert!(
        screen
            .harness
            .query_all_by_label_contains("Restart to apply")
            .count()
            >= 1
    );
}

// Given: Web access turned on in the Config file, so the core does not serve it and a restart
//        is pending
// When: Features is opened without any edit
// Then: the card does not invite a save that has nothing to save
#[test]
fn a_web_access_that_waits_for_a_restart_does_not_say_save_to_start() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let mut current = view(
        'a',
        web_values(true, Some(&[])),
        &[FeatureSection::WebAccess],
    );
    current.web_access = Some(web_status(None, None, false));
    let core = Core {
        current: current.into(),
        tracking: Cell::new(false),
        reads: Cell::new(0),
    };
    screen.open_features_from_menu(&core);
    screen.harness.get_by_label("Web access: restart to apply");
    assert!(
        screen
            .harness
            .query_by_label_contains("Save to start")
            .is_none()
    );
}

// Given: the ⚙ menu
// When: it is opened
// Then: the Features entry lists Web access in its hint
#[test]
fn the_features_entry_of_the_menu_names_web_access() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let core = web_core(web_values(false, Some(&[])), web_status(None, None, false));
    screen.serve_features(&core);
    screen.harness.get_by_label("\u{2699}").click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label_contains("Features").hover();
    screen.harness.run_steps(6);
    screen
        .harness
        .get_by_label_contains("Browser \u{b7} Web access");
}

impl Screen {
    /// Scrolls the Web access card into view, as a person would.
    fn reveal_web(&mut self) {
        self.harness
            .get_by_role_and_label(Role::CheckBox, "Web access")
            .scroll_to_me();
        self.harness.run_steps(6);
    }
}
