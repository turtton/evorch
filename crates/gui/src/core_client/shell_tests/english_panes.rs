use super::*;
use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::collections::HashMap;

use egui_kittest::kittest::NodeT;
#[cfg(target_os = "linux")]
use renderer_ipc::{FramePool, ReceivedFrame, Viewport as RendererViewport, ids::TabId};
use workbench_protocol::{
    commands::{Command, CommandReply, CommandResult},
    handshake::Capability,
    ids::RestartId,
    namespaces::{
        artifacts::{ArtifactMetadata, ArtifactRef, ArtifactsQuery, ArtifactsReply},
        lifecycle::{
            AdminId, LifecycleQuery, LifecycleReply, RestartPhase,
            restart::{
                AdminAuditDiagnostics, InterruptBinding, NotInterruptibleReason, RestartBlocker,
                RestartBlockerKind, RestartCause, RestartCauseTool, RestartCommand,
                RestartDiagnostic, RestartFailureReason, RestartManagementStatus, RestartQuery,
                RestartReply, RestartRequest, RestartStage, RestartStatus, RestartTarget,
                RestartTargets, ShellBlocker, ShellBlockers, StopTerminal,
            },
        },
        mcp::{
            McpCommand, McpErrorCode, McpOperationId, McpOperationKind, McpOperationState,
            McpOperationView, McpOrigin, McpOutcome, McpQuery, McpReply, McpResult, McpRevision,
            McpSecretState, McpServerDefinition, McpServerState, McpServerStatus, McpServerView,
            McpSettings, McpTemplate, McpTemplatePart, McpTransport, McpValueSource,
        },
    },
};

use crate::core_client::connection::html_artifact::HtmlAction;
#[cfg(target_os = "linux")]
use crate::core_client::local_preview::{
    Action as LocalAction, ActionResult, LocalPreview, fake::Served,
};

fn has_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(c, '\u{3000}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{ff00}'..='\u{ffef}')
    })
}

fn assert_english(screen: &Screen) {
    for node in screen.harness.root().children_recursive() {
        let node = node.accesskit_node();
        for text in [node.label(), node.value()].into_iter().flatten() {
            let text = text.to_string();
            assert!(!has_cjk(&text), "{text}");
        }
    }
    let mut painted = Vec::new();
    for shape in &screen.harness.output().shapes {
        collect_text(&shape.shape, &mut painted);
    }
    for text in painted {
        assert!(!has_cjk(&text), "{text}");
    }
}

fn collect_text(shape: &egui::Shape, out: &mut Vec<String>) {
    match shape {
        egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
        egui::Shape::Vec(shapes) => {
            for shape in shapes {
                collect_text(shape, out);
            }
        }
        _ => {}
    }
}

impl Screen {
    // A fixed number of frames: some panes poll, so the queue never runs dry.
    pub(super) fn serve(&mut self, core: &mut dyn FnMut(&mut Shared, Action)) {
        for _ in 0..24 {
            self.harness.run_steps(1);
            while let Ok(action) = self.actions.try_recv() {
                let mut shared = self.shared.lock().unwrap();
                match action {
                    Action::Feature(FeatureAction {
                        feature: FeatureId::Workspace,
                        tag,
                        request: FeatureRequest::Query(Query::Workspace(query)),
                    }) => {
                        let reply = FeatureReply::Query(Ok(QueryReply::Workspace(answer(&query))));
                        shared.features.reply(FeatureId::Workspace, tag, reply);
                    }
                    other => core(&mut shared, other),
                }
            }
        }
        self.harness
            .event(egui::Event::PointerMoved(egui::pos2(1.0, 899.0)));
        self.harness.run_steps(2);
    }

    /// The session is up for the Browser pane, with a renderer a test plays by hand when `local`.
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
    pub(super) fn browser_online(&mut self, local: bool) {
        let mut shared = self.shared.lock().unwrap();
        let browser = shared.features.browser_mut().expect("the browser feature");
        crate::core_client::features::Feature::reset(browser);
        #[cfg(target_os = "linux")]
        if local {
            browser.attach_test_preview(LocalPreview::detached());
        }
    }

    fn open_feature(&mut self, feature: FeatureId, core: &mut dyn FnMut(&mut Shared, Action)) {
        let asked = self.settle();
        self.show_feature(feature);
        for action in asked {
            core(&mut self.shared.lock().unwrap(), action);
        }
        self.serve(core);
    }

    fn show_feature(&mut self, feature: FeatureId) {
        let tab = CoreTab::Feature(feature);
        let dock = &mut self.harness.state_mut().dock;
        shell::focus(dock, tab);
        let path = dock
            .find_tab(&tab)
            .expect("the tab is in the dock")
            .node_path();
        if let Some(parent) = path.node.parent() {
            let top = path.node.is_left();
            if let egui_dock::Node::Vertical(split) =
                &mut dock[egui_dock::NodePath::new(path.surface, parent)]
            {
                split.fraction = if top { 0.85 } else { 0.15 };
            }
        }
    }
}

pub(super) const PAGE: &str = "<!doctype html>\n<html lang=\"en\">\n<head>\n  <meta charset=\"utf-8\">\n  <title>Login redirect report</title>\n</head>\n<body>\n  <h1>Login redirect</h1>\n  <p>The handler now honours <code>next</code>.</p>\n  <ul>\n    <li>auth::redirect — 12 passed</li>\n    <li>auth::session — 8 passed</li>\n  </ul>\n</body>\n</html>\n";

pub(super) fn reference(n: u8) -> ArtifactRef {
    ArtifactRef {
        project: ProjectId::new("proj-1").unwrap(),
        thread: ThreadId::new("thr-1").unwrap(),
        artifact_id: format!("artifact-{}", format!("{n:02x}").repeat(16)),
        digest: format!("{n:02x}").repeat(32),
    }
}

fn artifacts() -> Vec<ArtifactMetadata> {
    [
        (1, "redirect-report.html", "text/html", PAGE.len() as u64),
        (2, "login-before.png", "image/png", 245_760),
        (3, "test-summary.txt", "text/plain", 2_048),
    ]
    .into_iter()
    .map(|(n, title, media, len)| ArtifactMetadata {
        reference: reference(n),
        title: title.into(),
        media_type: media.into(),
        byte_len: len,
    })
    .collect()
}

fn answer_artifacts(shared: &mut Shared, action: &Action) -> bool {
    let Action::Feature(FeatureAction {
        feature: FeatureId::Artifacts,
        tag,
        request: FeatureRequest::Query(Query::Artifacts(query)),
    }) = action
    else {
        return false;
    };
    let reply = match query {
        ArtifactsQuery::List { .. } => ArtifactsReply::List {
            artifacts: artifacts(),
            next: Some("cursor-2".into()),
        },
        ArtifactsQuery::Get { artifact } => ArtifactsReply::Metadata(
            artifacts()
                .into_iter()
                .find(|meta| &meta.reference == artifact)
                .expect("a listed artifact"),
        ),
        ArtifactsQuery::ReadContent { artifact, .. } => ArtifactsReply::Content {
            artifact: artifact.clone(),
            offset: 0,
            text: PAGE.into(),
            eof: true,
        },
    };
    let reply = FeatureReply::Query(Ok(QueryReply::Artifacts(reply)));
    shared.features.reply(FeatureId::Artifacts, *tag, reply);
    true
}

pub(super) fn open_the_report(screen: &mut Screen) {
    screen.open_feature(FeatureId::Artifacts, &mut |shared, action| {
        answer_artifacts(shared, &action);
    });
    screen
        .harness
        .get_by_label(&format!(
            "redirect-report.html  (text/html, {} B)",
            PAGE.len()
        ))
        .click();
    screen.serve(&mut |shared, action| {
        answer_artifacts(shared, &action);
    });
}

// Given: thr-1 with an HTML report, a screenshot and a text file, and more on the next page
// When: the Artifacts tab lists them and the report is opened
// Then: the header, the rows, the paging button and the opened source read in English
#[test]
fn the_artifacts_tab_lists_and_opens_a_report_in_english() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    open_the_report(&mut screen);
    screen.harness.get_by_label(&crate::theme::icons::with_icon(
        crate::theme::icons::IMAGES,
        "Artifacts (3)",
    ));
    for label in [
        "Reload artifacts",
        "Loading…",
        "Open preview",
        "Showing the HTML source; it is not run here.",
        "login-before.png  (image/png, 245760 B)",
    ] {
        screen.harness.get_by_label(label);
    }
    assert_english(&screen);
    screen.capture("artifacts");
}

/// The core's answers for the Browser pane (the page it reads) and the local renderer it
/// drives, played by hand: the helper is whatever the test says it is.
#[derive(Default)]
pub(super) struct Renderer {
    #[cfg(target_os = "linux")]
    pub(super) viewports: HashMap<TabId, RendererViewport>,
    /// Page input the renderer was given (method, params), oldest first.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) inputs: Vec<(String, serde_json::Value)>,
}

impl Renderer {
    pub(super) fn serve(&mut self, shared: &mut Shared, action: Action) {
        if answer_artifacts(shared, &action) {
            return;
        }
        if let Action::Html(HtmlAction::Read(scope, artifact)) = action {
            shared
                .features
                .html_read(scope, Ok((artifact, PAGE.as_bytes().to_vec())));
        }
    }

    /// The renderer sends one more frame of every tab it has opened.
    #[cfg(target_os = "linux")]
    pub(super) fn publish_frames(&self, shared: &mut Shared) {
        let Some(local) = shared
            .features
            .browser_mut()
            .and_then(|browser| browser.test_preview())
        else {
            return;
        };
        let pool = FramePool::new(64 << 20);
        for (tab, size) in &self.viewports {
            local.publish(*tab, page_frame(&pool, *tab, *size));
        }
    }

    #[cfg(target_os = "linux")]
    /// The renderer does what it was asked, in the order the owner asked.
    pub(super) fn play(&mut self, shared: &mut Shared) {
        let Some(local) = shared
            .features
            .browser_mut()
            .and_then(|browser| browser.test_preview())
        else {
            return;
        };
        let pool = FramePool::new(64 << 20);
        while let Some(served) = local.serve_next() {
            match served {
                Served::Open { tab, viewport, .. } => {
                    self.viewports.insert(tab, viewport);
                }
                Served::Resize { tab, viewport } => {
                    self.viewports.insert(tab, viewport);
                }
                Served::Streaming { tab, enabled: true } => {
                    let size = self.viewports[&tab];
                    local.publish(tab, page_frame(&pool, tab, size));
                }
                Served::Action { tab, action } => {
                    let result = match action {
                        LocalAction::Notices => ActionResult::Notices(renderer_ipc::Notices {
                            blocked: vec!["https://tracker.example/pixel.gif".into()],
                            dialogs: vec!["alert: Saved the redirect target".into()],
                        }),
                        LocalAction::Inspect(kind) => ActionResult::Inspect(
                            kind,
                            json!({
                                "cssLayoutViewport": {"pageX": 0, "pageY": 0, "clientWidth": 960, "clientHeight": 540},
                                "cssContentSize": {"x": 0, "y": 0, "width": 960, "height": 812},
                            }),
                        ),
                        LocalAction::Capture { .. } => ActionResult::Capture(Vec::new()),
                    };
                    local.answer(tab, Ok(result));
                }
                Served::Input { input, .. } => {
                    if let Some((method, params)) = input.cdp() {
                        self.inputs.push((method.to_owned(), params));
                    }
                }
                Served::Streaming { .. }
                | Served::Close
                | Served::Closing { .. }
                | Served::Snapshot { .. } => {}
            }
        }
    }
}

impl Screen {
    /// Frames until quiet, then the renderer's turn, then frames again.
    pub(super) fn run_preview(&mut self, renderer: &mut Renderer) {
        self.serve(&mut |shared, action| renderer.serve(shared, action));
        #[cfg(target_os = "linux")]
        renderer.play(&mut self.shared.lock().unwrap());
        self.serve(&mut |shared, action| renderer.serve(shared, action));
    }
}

#[cfg(target_os = "linux")]
fn page_frame(pool: &Arc<FramePool>, tab: TabId, size: RendererViewport) -> Arc<ReceivedFrame> {
    let (w, h) = (size.width, size.height);
    let mut bgra = vec![0xff_u8; (w * h * 4) as usize];
    let mut fill = |x0: u32, y0: u32, x1: u32, y1: u32, [r, g, b]: [u8; 3]| {
        for y in y0.min(h)..y1.min(h) {
            for x in x0.min(w)..x1.min(w) {
                let at = ((y * w + x) * 4) as usize;
                bgra[at..at + 4].copy_from_slice(&[b, g, r, 0xff]);
            }
        }
    };
    fill(0, 0, w, 48, [0x1f, 0x29, 0x37]);
    fill(24, 16, 140, 32, [0xe5, 0xe7, 0xeb]);
    fill(32, 80, w * 2 / 5, 104, [0x11, 0x18, 0x27]);
    for line in 0..4 {
        let y = 128 + line * 22;
        fill(32, y, w * (9 - line) / 12, y + 10, [0x9c, 0xa3, 0xaf]);
    }
    fill(32, 230, w / 2, 300, [0xdc, 0xfc, 0xe7]);
    fill(44, 250, w / 3, 262, [0x16, 0x65, 0x34]);
    fill(44, 274, w / 4, 284, [0x16, 0x65, 0x34]);
    let reserved = pool.reserve(bgra.len()).expect("the pool has room");
    pool.finish(reserved, bgra, tab, 1, w, h)
}

// Given: the HTML report of thr-1 opened in Artifacts
// When: its preview is opened (the core is asked for the page, the local renderer shows it),
//       streams a frame, and the page notices and its layout are read
// Then: the Browser tab, its toolbar and the results read in English
#[cfg(target_os = "linux")]
#[test]
fn the_browser_tab_previews_a_report_in_english() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    open_the_report(&mut screen);
    screen.browser_online(true);
    let mut renderer = Renderer::default();
    screen.harness.get_by_label("Open preview").click();
    screen.run_preview(&mut renderer);
    screen.harness.get_by_label("Notices").click();
    screen.run_preview(&mut renderer);
    screen.harness.get_by_label("Inspect").click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Layout").click();
    screen.run_preview(&mut renderer);
    let id = reference(1).artifact_id;
    for label in [
        "Capture".to_owned(),
        "Notices".to_owned(),
        "Inspect".to_owned(),
        "Page notices".to_owned(),
        "Blocked: https://tracker.example/pixel.gif".to_owned(),
        "Dialog: alert: Saved the redirect target".to_owned(),
        "Inspection: Layout".to_owned(),
        format!("Close {id}"),
    ] {
        screen.harness.get_by_label(&label);
    }
    assert!(
        screen
            .harness
            .query_by_label_contains("Unexpected reply")
            .is_none()
    );
    assert_english(&screen);
    screen.capture("browser");
}

// Given: the HTML report of thr-1 opened in Artifacts, in a window with no renderer
// When: its preview is opened
// Then: the pane says why in English and shows the report's source, which nothing runs
#[test]
fn a_report_without_a_renderer_shows_its_reason_and_source_in_english() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    open_the_report(&mut screen);
    screen.browser_online(false);
    let mut renderer = Renderer::default();
    screen.harness.get_by_label("Open preview").click();
    screen.run_preview(&mut renderer);
    for label in [
        "Offline preview unavailable: this window has no renderer",
        "Open again",
    ] {
        screen.harness.get_by_label_contains(label);
    }
    // The Browser tab is in front of the Artifacts tab, which shows the same source: one copy.
    for label in [
        "Showing the HTML source; it is not run here.",
        "<h1>Login redirect</h1>",
    ] {
        assert_eq!(
            screen.harness.get_all_by_label_contains(label).count(),
            1,
            "{label}"
        );
    }
    assert_english(&screen);
}

fn lifecycle(reply: RestartReply) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Lifecycle(LifecycleReply::Restart(reply))))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RestartView {
    Ready,
    Blocked,
    Reopened,
}

fn answer_restart_status(shared: &mut Shared, action: Action, state: RestartView) {
    let Action::Feature(FeatureAction {
        feature: FeatureId::Restart,
        tag,
        request: FeatureRequest::Query(Query::Lifecycle(LifecycleQuery::Restart(query))),
    }) = action
    else {
        return;
    };
    let blocked = state == RestartView::Blocked;
    let reopened = state == RestartView::Reopened;
    let admin = |text: &str| AdminId::new(text).unwrap();
    let reply = match query {
        RestartQuery::Targets => RestartReply::Targets(RestartTargets {
            core_epoch: InstanceEpoch(7),
            revision: Revision(1),
            targets: ["current", "fixed-id", "command-id"]
                .into_iter()
                .map(|id| RestartTarget {
                    id: admin(id),
                    revision: Revision(11),
                })
                .collect(),
            truncated: false,
        }),
        RestartQuery::Status | RestartQuery::StatusFor { .. } => {
            RestartReply::Status(Box::new(RestartManagementStatus {
                audit: AdminAuditDiagnostics::default(),
                core_epoch: InstanceEpoch(7),
                status: RestartStatus {
                    restart_id: blocked.then(|| RestartId::new("r1").unwrap()),
                    phase: if blocked {
                        RestartPhase::WaitingSafePoint
                    } else {
                        RestartPhase::Running
                    },
                    revision: 4,
                    blockers: if blocked {
                        vec![RestartBlocker {
                            run: RunId::new("run-1").unwrap(),
                            kind: RestartBlockerKind::ApprovalPending,
                        }]
                    } else {
                        vec![]
                    },
                    blocker_total: u64::from(blocked),
                    blocker_omitted: 0,
                    active_producers: 1,
                    cancel_reason: None,
                },
                diagnostic: (state != RestartView::Ready).then(|| RestartDiagnostic {
                    operation_id: Some(admin("restart-operator")),
                    restart_id: RestartId::new("r1").unwrap(),
                    stage: RestartStage::SafePoints,
                    reason: reopened.then_some(RestartFailureReason::Deadline),
                    causes: vec![RestartCause {
                        run: Some(RunId::new("run-6").unwrap()),
                        blocker: Some(RestartBlockerKind::ShellRunning),
                        tool: Some(RestartCauseTool {
                            name: Some(admin("shell")),
                            call_id: Some(admin(&format!("call-{}", "0123456789".repeat(12)))),
                            job_id: Some(admin("job-6")),
                            not_interruptible: Some(
                                NotInterruptibleReason::ShellDescendantsUnconfirmed,
                            ),
                        }),
                        reason: None,
                    }],
                    total: 4,
                    omitted: 3,
                    admission_reopened: reopened,
                }),
                resolving: None,
                refusal: None,
            }))
        }
        RestartQuery::ShellBlockers if !blocked => RestartReply::ShellBlockers(ShellBlockers {
            blockers: vec![],
            total: Revision(0),
            omitted: Revision(0),
        }),
        RestartQuery::ShellBlockers => RestartReply::ShellBlockers(ShellBlockers {
            blockers: vec![ShellBlocker {
                run: RunId::new("run-6").unwrap(),
                teardown_confirmed: false,
                observed: false,
                binding: InterruptBinding {
                    restart_id: admin("r1"),
                    core_epoch: InstanceEpoch(7),
                    connection_epoch: InstanceEpoch(1),
                    run_incarnation: admin("inc"),
                    blocker_identity: admin("blk"),
                    revision: Revision(4),
                    phase: RestartPhase::WaitingSafePoint,
                },
            }],
            total: Revision(1),
            omitted: Revision(0),
        }),
    };
    shared
        .features
        .reply(FeatureId::Restart, tag, lifecycle(reply));
}

fn restart_screen(size: egui::Vec2, state: RestartView) -> Screen {
    let local = crate::core_client::local::LocalPanes::new(
        Arc::new(crate::diff::FixtureDiffSource::empty()),
        None,
    );
    let mut screen = screen_from(size, local, |shared| {
        if !shared.capabilities.contains(&Capability::SafeRestart) {
            shared.capabilities.push(Capability::SafeRestart);
        }
        shared.features.begin_session(&[], Vec::new());
    });
    for action in screen.settle() {
        answer_restart_status(&mut screen.shared.lock().unwrap(), action, state);
    }
    screen.open_core_lifecycle();
    assert!(serve_restart(&mut screen, state).is_empty());
    screen
}

fn serve_restart(screen: &mut Screen, state: RestartView) -> Vec<Action> {
    let mut commands = Vec::new();
    screen.serve(&mut |shared, action| {
        if super::footer::is_lifecycle_action(&action) {
            commands.push(action);
        } else if !answer_artifacts(shared, &action) {
            answer_restart_status(shared, action, state);
        }
    });
    commands
}

// The approval, shell blocker and explicit interrupt confirmation share the modal with Stop.
#[test]
fn the_restart_modal_waits_for_a_safe_point_in_english() {
    use workbench_protocol::namespaces::lifecycle::LifecycleCommand;

    let state = RestartView::Blocked;
    let mut screen = restart_screen(egui::vec2(960.0, 600.0), state);
    for label in [
        "Status: Waiting for a safe point (revision 4)",
        "Shells holding up the restart:",
        "run run-6",
        "Restart core…",
        "Cancel restart",
    ] {
        screen.harness.get_by_label(label);
    }
    screen
        .harness
        .get_by_label_contains("Run run-1 is waiting for approval");
    screen.harness.get_by_label_contains("3 not listed");
    screen.harness.get_by_label("Interrupt this shell…").click();
    assert!(serve_restart(&mut screen, state).is_empty());
    screen
        .harness
        .get_by_label_contains("Interrupt the shell of run run-6");
    // Reach the confirmation below the diagnostics.
    let scroll_from = screen
        .harness
        .get_by_label("Status: Waiting for a safe point (revision 4)")
        .rect()
        .center();
    screen.harness.hover_at(scroll_from);
    screen.harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -1_000.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: egui::Modifiers::NONE,
    });
    screen.harness.run_steps(10);
    screen.harness.get_by_label("Interrupt");
    screen.harness.get_by_label("Cancel");
    assert_english(&screen);
    screen.harness.event(egui::Event::PointerGone);
    screen.harness.run_steps(2);
    screen.capture("restart-blocker");
    screen.harness.get_by_label("Interrupt").click();
    assert!(matches!(
        serve_restart(&mut screen, state).as_slice(),
        [Action::Feature(FeatureAction {
            request: FeatureRequest::Command(Command::Lifecycle(LifecycleCommand::Restart(
                RestartCommand::Interrupt(request)
            ))),
            ..
        })] if request.confirmed
    ));
}

#[test]
fn the_restart_modal_keeps_the_terminal_diagnostic_after_reopen() {
    let mut screen = restart_screen(egui::vec2(1440.0, 900.0), RestartView::Reopened);
    screen.harness.get_by_label("Status: Running (revision 4)");
    screen
        .harness
        .get_by_label_contains("the core accepts work again");
    screen.harness.get_by_label_contains("3 not listed");
    assert!(
        screen
            .harness
            .query_by_label("Interrupt this shell…")
            .is_none()
    );
    screen.capture("restart-reopened");
}

#[test]
fn restart_needs_one_confirmation_in_a_narrow_window() {
    use workbench_protocol::namespaces::lifecycle::LifecycleCommand;

    let state = RestartView::Ready;
    let mut screen = restart_screen(egui::vec2(960.0, 600.0), state);
    screen.harness.get_by_label("Status: Running (revision 4)");
    screen.capture("restart-ready-narrow");
    screen.core_tab("Stop tab");
    screen.capture("stop-tab");
    screen.core_tab("Update tab");
    screen.capture("update-tab");
    screen.core_tab("Restart tab");

    screen.harness.get_by_label("Restart core…").click();
    assert!(serve_restart(&mut screen, state).is_empty());
    screen.harness.get_by_label("Restart now").click();
    assert!(matches!(
        serve_restart(&mut screen, state).as_slice(),
        [Action::Feature(FeatureAction {
            request: FeatureRequest::Command(Command::Lifecycle(LifecycleCommand::Restart(
                RestartCommand::Request(RestartRequest::Planned(request))
            ))),
            ..
        })] if request.confirmed && request.binding.expected_core_epoch == InstanceEpoch(7)
    ));
    assert!(screen.harness.query_by_label("Restart now").is_none());
}

#[test]
fn stop_confirmation_and_result_fit_in_a_narrow_window() {
    let state = RestartView::Blocked;
    let mut screen = restart_screen(egui::vec2(960.0, 600.0), state);
    screen.core_tab("Stop tab");
    screen.harness.get_by_label("Confirm core stop").click();
    assert!(matches!(
        serve_restart(&mut screen, state).as_slice(),
        [Action::CleanStop {
            observation: None,
            ..
        }]
    ));
    assert!(screen.harness.query_by_label("Confirm core stop").is_none());
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.clean_stop.observe(
            workbench_client::StopUpdate {
                decision: None,
                terminal: Some(StopTerminal::Sealed {
                    seal_id: AdminId::new("sealed").unwrap(),
                    seal_revision: Revision(8),
                }),
            },
            false,
        );
        shared.disconnect();
        shared.status =
            "Automatic core connection is paused. Use Reconnect to connect or start again.".into();
    }
    assert!(serve_restart(&mut screen, state).is_empty());
    screen.harness.get_by_label_contains("Seal confirmed.");
    screen.capture("stop-sealed-narrow");
    screen.core_tab("Restart tab");
    screen
        .harness
        .get_by_label("Connect to the core to use Restart or Stop.");
}

fn revision() -> McpRevision {
    McpRevision::new("a".repeat(64)).unwrap()
}

fn literal(value: &str) -> McpTemplate {
    McpTemplate(vec![McpTemplatePart::Literal {
        value: value.into(),
    }])
}

fn server(
    id: &str,
    status: McpServerStatus,
    reason: Option<McpErrorCode>,
    secret: Option<McpSecretState>,
) -> McpServerView {
    let transport = if secret.is_some() {
        McpTransport::Http {
            url: literal("https://mcp.example/github"),
            headers: BTreeMap::new(),
            token: Some(McpValueSource::Keychain {
                name: "token".into(),
            }),
        }
    } else {
        McpTransport::Stdio {
            command: literal("npx"),
            args: vec![literal(id)],
            cwd: None,
            env: BTreeMap::new(),
        }
    };
    McpServerView {
        server_id: id.into(),
        origin: McpOrigin::ProjectToml,
        imported_exists: false,
        tombstone: false,
        definition: Some(McpServerDefinition {
            enabled: status != McpServerStatus::Disabled,
            roles: vec!["orchestrator".into()],
            transport,
            startup_timeout_ms: 10_000,
            request_timeout_ms: 30_000,
        }),
        diagnostics: vec![],
        state: McpServerState { status, reason },
        secret_references: secret.iter().map(|_| "token".to_owned()).collect(),
        secret_states: secret
            .into_iter()
            .map(|state| ("token".to_owned(), state))
            .collect(),
    }
}

fn mcp_settings() -> McpSettings {
    McpSettings {
        project: ProjectId::new("proj-1").unwrap(),
        revision: revision(),
        preparation_blocked: false,
        diagnostics: vec![],
        servers: vec![
            server("docs", McpServerStatus::Ready, None, None),
            server(
                "github",
                McpServerStatus::NeedsApproval,
                Some(McpErrorCode::ApprovalRevoked),
                Some(McpSecretState::Present),
            ),
            server("search", McpServerStatus::Connecting, None, None),
            server(
                "browser-tools",
                McpServerStatus::ProcessLimitReached,
                None,
                None,
            ),
            server("analytics", McpServerStatus::Disabled, None, None),
        ],
    }
}

fn answer_mcp(shared: &mut Shared, action: Action) {
    let Action::Feature(FeatureAction {
        feature: FeatureId::Mcp,
        tag,
        request,
    }) = action
    else {
        return;
    };
    let finished =
        |operation_id: &McpOperationId, kind, server: Option<&str>, state| McpOperationView {
            operation_id: operation_id.clone(),
            project: ProjectId::new("proj-1").unwrap(),
            kind,
            server_id: server.map(str::to_owned),
            state,
        };
    let reply = match request {
        FeatureRequest::Query(Query::Mcp(McpQuery::GetSettings { .. })) => FeatureReply::Query(Ok(
            QueryReply::Mcp(McpReply::Settings(Box::new(mcp_settings()))),
        )),
        FeatureRequest::Command(Command::Mcp(command)) => {
            let view = match &command {
                McpCommand::Refresh(refresh) => finished(
                    &refresh.operation_id,
                    McpOperationKind::Refresh,
                    None,
                    McpOperationState::Succeeded {
                        outcome: McpOutcome::Settings {
                            revision: revision(),
                        },
                    },
                ),
                McpCommand::TestConnection(test) => {
                    let state = if test.scope.server_id == "docs" {
                        McpOperationState::Succeeded {
                            outcome: McpOutcome::Tested {
                                status: McpServerStatus::Ready,
                            },
                        }
                    } else {
                        McpOperationState::Running
                    };
                    finished(
                        &test.operation_id,
                        McpOperationKind::TestConnection,
                        Some(&test.scope.server_id),
                        state,
                    )
                }
                _ => return,
            };
            FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Mcp(
                McpResult::Operation(view),
            ))))
        }
        _ => return,
    };
    shared.features.reply(FeatureId::Mcp, tag, reply);
}

// Given: proj-1 with MCP servers that are ready, revoked, connecting, at the process
//        limit and off
// When: the MCP tab reads them, `docs` is tested and a test of `search` is running
// Then: each row shows its legacy badge and the reason, test result and work in words
#[test]
fn the_mcp_tab_shows_each_server_state_in_english() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.open_feature(FeatureId::Mcp, &mut |shared, action| {
        if !answer_artifacts(shared, &action) {
            answer_mcp(shared, action);
        }
    });
    let test_of = |screen: &mut Screen, index: usize| {
        let button = screen
            .harness
            .get_all_by_label("Test connection")
            .nth(index)
            .expect("a Test connection button");
        button.click();
        screen.serve(&mut answer_mcp);
    };
    test_of(&mut screen, 0);
    test_of(&mut screen, 2);
    for label in [
        "ready",
        "needs approval",
        "connecting",
        "process limit",
        "off",
        "Approval was revoked; calls to this server are refused.",
        "Connection test: ready.",
        "Testing the connection…",
        "Keychain entry token: a value is stored",
    ] {
        screen.harness.get_by_label(label);
    }
    assert!(
        screen
            .harness
            .query_by_label_contains("NeedsApproval")
            .is_none()
    );
    assert!(
        screen
            .harness
            .query_by_label_contains("ProcessLimitReached")
            .is_none()
    );
    assert_english(&screen);
    screen.capture("mcp");
}
