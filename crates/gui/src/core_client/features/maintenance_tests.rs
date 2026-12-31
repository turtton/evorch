//! Exercise the production composition, not direct lifecycle-hook calls.
use super::*;
use crate::core_client::{CoreClientScreen, Shared};
use std::sync::{Arc, Mutex};

#[derive(Debug, PartialEq)]
enum Observed {
    Selection(Option<ProjectId>, Option<ThreadId>),
    Maintain(Visibility, bool),
    Render,
    Disconnected,
    Preview,
}
type Log = Arc<Mutex<Vec<Observed>>>;
struct Probe {
    log: Log,
    availability: Availability,
}
impl Feature for Probe {
    fn id(&self) -> FeatureId {
        FeatureId::Browser
    }
    fn title(&self) -> &'static str {
        "maintenance probe"
    }
    fn availability(&self) -> Availability {
        self.availability
    }
    fn disconnected(&mut self) {
        self.log.lock().unwrap().push(Observed::Disconnected);
    }
    fn open_preview(&mut self, _artifact: ArtifactRef) {
        self.log.lock().unwrap().push(Observed::Preview);
    }
    fn selection_changed(&mut self, ctx: &mut FeatureContext<'_>) {
        self.log.lock().unwrap().push(Observed::Selection(
            ctx.selection().project.clone(),
            ctx.selection().thread.clone(),
        ));
    }
    fn maintain(&mut self, ctx: &mut FeatureContext<'_>, visibility: Visibility) {
        self.log
            .lock()
            .unwrap()
            .push(Observed::Maintain(visibility, ctx.connected()));
        if !visibility.is_visible() {
            ctx.cancel_data(9);
        }
    }
    fn render(&mut self, _ui: &mut egui::Ui, _ctx: &mut FeatureContext<'_>) {
        self.log.lock().unwrap().push(Observed::Render);
    }
}
fn features(log: &Log, availability: Availability) -> Features {
    Features {
        grants: Default::default(),
        features: vec![Box::new(Probe {
            log: log.clone(),
            availability,
        })],
        data: DataInbox::default(),
        selection: None,
        expanded: Default::default(),
        pins: Default::default(),
    }
}
fn take(log: &Log) -> Vec<Observed> {
    std::mem::take(&mut *log.lock().unwrap())
}
fn input(minimized: bool) -> egui::RawInput {
    let mut input = egui::RawInput::default();
    input
        .viewports
        .get_mut(&egui::ViewportId::ROOT)
        .unwrap()
        .minimized = Some(minimized);
    input
}
fn compose(
    ctx: &egui::Context,
    screen: &mut CoreClientScreen,
    input: egui::RawInput,
) -> egui::FullOutput {
    let mut output = ctx.run_ui(input, |ui| {
        screen.logic(ui.ctx());
        screen.ui(ui);
    });
    output.textures_delta.clear();
    output
}

#[test]
fn compact_defers_reads_for_hidden_chrome_until_it_can_be_seen() {
    use crate::core_client::web_shell::{Layout, WebShell};
    use workbench_protocol::namespaces::{
        diagnostics::{DiagnosticsEvent, DiagnosticsQuery, DiagnosticsReply, ProviderQuotas},
        improvement::ImprovementQuery,
    };

    let mut features = Features::default();
    let ctx = egui::Context::default();
    let cache = Cache::default();
    let selection = Selection::default();
    let view = FeatureView {
        connected: true,
        reads_held: false,
        capabilities: &[Capability::Commands, Capability::Queries],
        cache: &cache,
        selection: &selection,
    };
    let mut web = WebShell::default();
    enum Pane {
        Hidden,
        Context,
        Usage,
    }
    let mut draw = |features: &mut Features, layout, pane: Pane| {
        let mut frame = None;
        let mut output = ctx.run_ui(input(false), |ui| {
            web.begin_frame(ui.ctx(), layout);
            let mut pass = features.begin_dock_pass(false, view);
            match pane {
                Pane::Hidden => {}
                Pane::Context => assert!(pass.render_context_tab(ui)),
                Pane::Usage => assert!(pass.render_tab(FeatureId::Diagnostics, ui)),
            }
            frame = Some(pass.finish(ui));
        });
        output.textures_delta.clear();
        frame.unwrap().actions
    };
    let reads = |actions: &[FeatureAction]| {
        actions
            .iter()
            .filter_map(|action| match &action.request {
                FeatureRequest::Query(Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(q)))
                    if q.operation_id.as_str().starts_with("diagnostics-today-") =>
                {
                    Some("today")
                }
                FeatureRequest::Query(Query::Diagnostics(DiagnosticsQuery::GetProviderQuotas(
                    _,
                ))) => Some("quota"),
                FeatureRequest::Query(Query::Improvement(ImprovementQuery::GetIssueReporting(
                    _,
                ))) => Some("report"),
                _ => None,
            })
            .collect::<BTreeSet<_>>()
    };
    assert!(reads(&draw(&mut features, Layout::Compact, Pane::Hidden)).is_empty());
    assert!(reads(&draw(&mut features, Layout::Compact, Pane::Context)).is_empty());
    let diagnostics = features.diagnostics().unwrap();
    assert_eq!(
        diagnostics.quotas.refresh_in(web_time::Instant::now()),
        None
    );
    assert_eq!(diagnostics.today_refresh_in(web_time::Instant::now()), None);

    let opened = draw(&mut features, Layout::Compact, Pane::Usage);
    assert_eq!(reads(&opened), BTreeSet::from(["quota", "today"]));
    let quota = opened
        .iter()
        .find(|action| {
            matches!(
                action.request,
                FeatureRequest::Query(Query::Diagnostics(DiagnosticsQuery::GetProviderQuotas(_)))
            )
        })
        .unwrap();
    features.reply(
        FeatureId::Diagnostics,
        quota.tag,
        FeatureReply::Query(Ok(QueryReply::Diagnostics(
            DiagnosticsReply::ProviderQuotas(ProviderQuotas::default()),
        ))),
    );
    assert!(reads(&draw(&mut features, Layout::Compact, Pane::Hidden)).is_empty());
    features.event(&UiEvent::Diagnostics(
        DiagnosticsEvent::ProviderQuotasChanged {},
    ));
    assert!(reads(&draw(&mut features, Layout::Compact, Pane::Hidden)).is_empty());
    let diagnostics = features.diagnostics().unwrap();
    assert_eq!(
        diagnostics.quotas.refresh_in(web_time::Instant::now()),
        None
    );
    assert_eq!(diagnostics.today_refresh_in(web_time::Instant::now()), None);

    let mut dock = reads(&draw(&mut features, Layout::Dock, Pane::Hidden));
    // Today's total may also be due for a periodic refresh.
    dock.remove("today");
    assert_eq!(dock, BTreeSet::from(["quota", "report"]));
}

#[test]
fn compact_refreshes_the_visible_pull_request_after_external_settings_change() {
    use crate::core_client::{
        apply_frame,
        web_shell::{Layout, WebShell},
    };
    use settings::tests::feature_view;
    use workbench_protocol::{
        namespaces::{
            pull_requests::{PullRequestsQuery, PullRequestsReply, ThreadPullRequest},
            settings::{SettingsEvent, SettingsQuery, SettingsReply, SettingsRevision},
        },
        wire::{Revision, Sequence},
    };

    let mut shared = Shared {
        connected: true,
        capabilities: vec![Capability::Commands, Capability::Queries],
        ..Shared::default()
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let ctx = egui::Context::default();
    let mut web = WebShell::default();
    let thread = ThreadId::new("thr-1").unwrap();
    let mut selected = Some(thread.clone());
    let mut project = None;
    let mut draw = |shared: &mut Shared| {
        let selection = Selection {
            project: project.clone(),
            thread: selected.clone(),
        };
        let mut frame = None;
        let mut output = ctx.run_ui(input(false), |ui| {
            web.begin_frame(ui.ctx(), Layout::Compact);
            let view = FeatureView {
                connected: true,
                reads_held: false,
                capabilities: &shared.capabilities,
                cache: &shared.cache,
                selection: &selection,
            };
            let mut pass = shared.features.begin_dock_pass(false, view);
            assert!(pass.render_tab(FeatureId::PullRequests, ui));
            frame = Some(pass.finish(ui));
        });
        output.textures_delta.clear();
        apply_frame(&tx, shared, &mut project, &mut selected, frame.unwrap());
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|action| match action {
                super::super::connection::Action::Feature(action) => Some(action),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let settings_read = |actions: &[FeatureAction]| {
        actions.iter().find_map(|action| {
            matches!(
                action.request,
                FeatureRequest::Query(Query::Settings(SettingsQuery::GetFeatureSettings {}))
            )
            .then_some(action.tag)
        })
    };
    let pr_read = |actions: &[FeatureAction]| {
        actions.iter().find_map(|action| matches!(
            &action.request,
            FeatureRequest::Query(Query::PullRequests(PullRequestsQuery::GetThreadPullRequest { thread: target, .. }))
                if target == &thread
        ).then_some(action.tag))
    };
    let initial = draw(&mut shared);
    let initial_settings =
        settings_read(&initial).expect("Compact keeps the live settings projection");
    shared.features.reply(
        FeatureId::Settings,
        initial_settings,
        feature_view('a', true),
    );
    let initial_pr = pr_read(&initial).expect("the open PR pane reads its conversation");
    let mut pr = ThreadPullRequest {
        thread: thread.clone(),
        tracking_enabled: false,
        lifecycle_revision: Revision(0),
        transition_seq: Sequence(0),
        links: vec![],
        omitted_links: 0,
        focus: None,
        candidates: vec![],
    };
    let pr_reply = |view| {
        FeatureReply::Query(Ok(QueryReply::PullRequests(PullRequestsReply::Thread(
            Box::new(view),
        ))))
    };
    shared
        .features
        .reply(FeatureId::PullRequests, initial_pr, pr_reply(pr.clone()));
    assert!(pr_read(&draw(&mut shared)).is_none());
    assert!(
        !shared
            .features
            .pull_requests_mut()
            .unwrap()
            .menu()
            .link_offered()
    );

    let revision = SettingsRevision::new("b".repeat(64)).unwrap();
    shared
        .features
        .event(&UiEvent::Settings(SettingsEvent::SettingsSnapshotChanged {
            revision: revision.clone(),
            applied_revision: Some(revision),
        }));
    let refreshed_settings =
        settings_read(&draw(&mut shared)).expect("external change reads settings again");
    let mut reply = feature_view('b', true);
    let FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::FeatureSettings(view)))) =
        &mut reply
    else {
        unreachable!()
    };
    view.saved.pull_requests.enabled = true;
    view.running.pull_requests.enabled = true;
    shared
        .features
        .reply(FeatureId::Settings, refreshed_settings, reply);
    draw(&mut shared);
    let refreshed_pr =
        pr_read(&draw(&mut shared)).expect("the already-open pane re-reads its PR view");
    pr.tracking_enabled = true;
    shared
        .features
        .reply(FeatureId::PullRequests, refreshed_pr, pr_reply(pr));
    assert!(
        shared
            .features
            .pull_requests_mut()
            .unwrap()
            .menu()
            .link_offered()
    );
}
// The probe's tab as drawn while behind the Artifacts tab, which shows its icon alone.
fn probe_tab() -> String {
    crate::core_client::shell::feature_icon(FeatureId::Browser).to_owned()
}
// The Artifacts tab as drawn while the probe is in front of it.
fn artifacts_tab() -> String {
    crate::core_client::shell::feature_icon(FeatureId::Artifacts).to_owned()
}
fn title_position(shapes: &[egui::epaint::ClippedShape]) -> egui::Pos2 {
    text_position(shapes, &probe_tab())
}
fn text_position(shapes: &[egui::epaint::ClippedShape], wanted: &str) -> egui::Pos2 {
    try_text_position(shapes, wanted).unwrap_or_else(|| panic!("{wanted:?} was drawn"))
}
fn try_text_position(shapes: &[egui::epaint::ClippedShape], wanted: &str) -> Option<egui::Pos2> {
    fn find(shape: &egui::Shape, wanted: &str) -> Option<egui::Pos2> {
        match shape {
            egui::Shape::Text(text) if text.galley.text() == wanted => {
                Some(text.pos + text.galley.rect.center().to_vec2())
            }
            egui::Shape::Vec(shapes) => shapes.iter().find_map(|s| find(s, wanted)),
            _ => None,
        }
    }
    shapes.iter().find_map(|s| find(&s.shape, wanted))
}
fn assert_cancels(
    rx: &mut tokio::sync::mpsc::Receiver<crate::core_client::connection::Action>,
    expected: usize,
) {
    let mut count = 0;
    while let Ok(action) = rx.try_recv() {
        match action {
            crate::core_client::connection::Action::Data(action) => {
                assert_eq!((action.feature, action.tag), (FeatureId::Browser, 9));
                assert!(matches!(action.request, DataRequest::Cancel));
                count += 1;
            }
            _ => panic!("maintenance must not create unrelated actions"),
        }
    }
    assert_eq!(
        count, expected,
        "cancel_data must reach the shared actor queue"
    );
}

#[test]
fn collapsed_selection_and_minimized_disconnect_run_maintenance_through_screen_composition() {
    let log = Log::default();
    let shared = Arc::new(Mutex::new(Shared {
        connected: true,
        features: features(&log, Availability::Implemented { required: &[] }),
        ..Shared::default()
    }));
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let mut screen = CoreClientScreen::new(shared.clone(), tx, None, None);
    let ctx = egui::Context::default();
    let first = compose(&ctx, &mut screen, input(false));
    let expanded = Visibility {
        available: true,
        expanded: true,
        minimized: false,
    };
    let collapsed = Visibility {
        expanded: false,
        ..expanded
    };
    // The probe's tab starts behind the Artifacts tab of the right-hand bottom leaf.
    assert_eq!(
        take(&log),
        [
            Observed::Selection(None, None),
            Observed::Maintain(collapsed, true)
        ]
    );
    assert_cancels(&mut rx, 1);
    // Real pointer input on the production tab bar brings the area forward.
    click(&ctx, &mut screen, title_position(&first.shapes));
    take(&log);
    while rx.try_recv().is_ok() {}
    let shown = compose(&ctx, &mut screen, input(false));
    assert_eq!(
        take(&log),
        [Observed::Maintain(expanded, true), Observed::Render]
    );
    assert_cancels(&mut rx, 0);
    // ...and on the Artifacts tab hides it again.
    click(
        &ctx,
        &mut screen,
        text_position(&shown.shapes, &artifacts_tab()),
    );
    take(&log);
    while rx.try_recv().is_ok() {}
    let project = ProjectId::new("new-project").unwrap();
    let thread = ThreadId::new("new-thread").unwrap();
    screen.project = Some(project.clone());
    screen.selected = Some(thread.clone());
    compose(&ctx, &mut screen, input(false));
    assert_eq!(
        take(&log),
        [
            Observed::Selection(Some(project), Some(thread)),
            Observed::Maintain(collapsed, true)
        ]
    );
    assert_cancels(&mut rx, 1);
    // Same selection: maintain repeats, selection_changed does not.
    compose(&ctx, &mut screen, input(true));
    assert_eq!(
        take(&log),
        [Observed::Maintain(
            Visibility {
                minimized: true,
                ..collapsed
            },
            true
        )]
    );
    assert_cancels(&mut rx, 1);
    shared.lock().unwrap().disconnect();
    assert_eq!(
        take(&log),
        [Observed::Disconnected],
        "no composition is needed for immediate invalidation"
    );
    shared.lock().unwrap().disconnect();
    assert!(
        take(&log).is_empty(),
        "only the true -> false transition notifies"
    );
    compose(&ctx, &mut screen, input(true));
    assert_eq!(
        take(&log),
        [Observed::Maintain(
            Visibility {
                available: false,
                minimized: true,
                ..collapsed
            },
            false
        )]
    );
    assert_cancels(&mut rx, 1);
    // Restoring the viewport keeps the tab hidden; the body is still not rendered.
    compose(&ctx, &mut screen, input(false));
    assert_eq!(
        take(&log),
        [Observed::Maintain(
            Visibility {
                available: false,
                ..collapsed
            },
            false
        )]
    );
    assert_cancels(&mut rx, 1);
}

#[test]
fn unavailable_and_placeholder_features_still_maintain_on_each_render_all_pass() {
    for availability in [
        Availability::Placeholder,
        Availability::Implemented {
            required: &[Capability::Queries],
        },
    ] {
        let log = Log::default();
        let mut features = features(&log, availability);
        let ctx = egui::Context::default();
        let cache = Cache::default();
        let selection = Selection::default();
        for pass in 0..2 {
            let mut frame = None;
            let mut output = ctx.run_ui(input(false), |ui| {
                frame = Some(features.render(
                    ui,
                    FeatureView {
                        reads_held: false,
                        connected: true,
                        capabilities: &[],
                        cache: &cache,
                        selection: &selection,
                    },
                ))
            });
            output.textures_delta.clear();
            let mut expected = vec![];
            if pass == 0 {
                expected.push(Observed::Selection(None, None));
            }
            expected.push(Observed::Maintain(
                Visibility {
                    available: false,
                    expanded: true,
                    minimized: false,
                },
                true,
            ));
            assert_eq!(take(&log), expected);
            let frame = frame.unwrap();
            assert_eq!(frame.data.len(), 1);
            assert!(matches!(frame.data[0].request, DataRequest::Cancel));
            assert!(frame.actions.is_empty());
        }
    }
}

#[test]
fn expanded_minimize_restore_and_disconnect_preserve_visibility_and_invalidate_data() {
    use workbench_protocol::namespaces::browser::RendererId;
    let log = Log::default();
    let shared = Arc::new(Mutex::new(Shared {
        connected: true,
        features: features(&log, Availability::Implemented { required: &[] }),
        ..Shared::default()
    }));
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let mut screen = CoreClientScreen::new(shared.clone(), tx, None, None);
    let ctx = egui::Context::default();
    let first = compose(&ctx, &mut screen, input(false));
    click(&ctx, &mut screen, title_position(&first.shapes));
    compose(&ctx, &mut screen, input(false));
    take(&log);
    while rx.try_recv().is_ok() {}
    let expanded = Visibility {
        available: true,
        expanded: true,
        minimized: false,
    };
    compose(&ctx, &mut screen, input(true));
    assert_eq!(
        take(&log),
        [Observed::Maintain(
            Visibility {
                minimized: true,
                ..expanded
            },
            true
        )]
    );
    assert_cancels(&mut rx, 1);
    compose(&ctx, &mut screen, input(false));
    assert_eq!(
        take(&log),
        [Observed::Maintain(expanded, true), Observed::Render]
    );
    assert_cancels(&mut rx, 0);
    let old_action = {
        let mut state = shared.lock().unwrap();
        let data = &mut state.features.data;
        let source = DataSource::Capture {
            operation_id: RendererId::new("a".repeat(32)).unwrap(),
            capture_id: RendererId::new("b".repeat(32)).unwrap(),
        };
        let action = DataAction {
            feature: FeatureId::Browser,
            tag: 9,
            generation: data.generation(FeatureId::Browser),
            request: DataRequest::Start(source.clone()),
        };
        let key = data.claim(&action, source).unwrap();
        state.disconnect();
        assert!(!state.features.data.contains(key));
        assert!(
            !state.features.data.current(&action),
            "old queued starts/cancels are stale"
        );
        action
    };
    assert_eq!(take(&log), [Observed::Disconnected]);
    // A disconnected selection change still precedes maintain with a usable ctx.
    let project = ProjectId::new("disconnected-project").unwrap();
    screen.project = Some(project.clone());
    compose(&ctx, &mut screen, input(false));
    assert_eq!(
        take(&log),
        [
            Observed::Selection(Some(project), None),
            Observed::Maintain(
                Visibility {
                    available: false,
                    ..expanded
                },
                false
            )
        ]
    );
    let crate::core_client::connection::Action::Data(cancel) = rx.try_recv().unwrap() else {
        panic!("expected cancellation")
    };
    assert!(matches!(cancel.request, DataRequest::Cancel));
    assert_ne!(cancel.generation, old_action.generation);
    assert!(shared.lock().unwrap().features.data.current(&cancel));
    assert!(rx.try_recv().is_err());
}

#[test]
fn native_logic_only_minimization_delivers_maintenance_and_cancel_without_a_ui_pass() {
    use crate::core_client::CoreClientApp;
    use eframe::App;

    fn native_ui(
        ctx: &egui::Context,
        app: &mut CoreClientApp,
        frame: &mut eframe::Frame,
        input: egui::RawInput,
    ) -> egui::FullOutput {
        // eframe::Integration::update runs these in this order in each UI pass.
        let mut output = ctx.run_ui(input, |ui| {
            app.logic(ui.ctx(), frame);
            app.ui(ui, frame);
        });
        output.textures_delta.clear();
        output
    }
    fn native_logic(ctx: &egui::Context, app: &mut CoreClientApp, frame: &mut eframe::Frame) {
        // eframe::Integration::update_logic_only uses run_logic, not run_ui.
        // The unchanged pass number proves this is not another forced UI pass.
        let before = ctx.cumulative_pass_nr();
        let _ = ctx.run_logic(&input(true), |ctx| app.logic(ctx, frame));
        assert_eq!(ctx.cumulative_pass_nr(), before);
    }

    let log = Log::default();
    let shared = Arc::new(Mutex::new(Shared {
        connected: true,
        features: features(&log, Availability::Implemented { required: &[] }),
        ..Shared::default()
    }));
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let task = runtime.spawn(async {});
    let mut app = CoreClientApp {
        screen: CoreClientScreen::new(shared, tx, None, None),
        _runtime: runtime,
        task,
    };
    let ctx = egui::Context::default();
    let mut frame = eframe::Frame::_new_kittest();
    let minimized = Visibility {
        available: true,
        expanded: true,
        minimized: true,
    };

    // Starting minimized must also work before there has ever been a UI pass.
    native_logic(&ctx, &mut app, &mut frame);
    assert_eq!(
        take(&log),
        [
            Observed::Selection(None, None),
            Observed::Maintain(minimized, true)
        ]
    );
    assert_cancels(&mut rx, 1);
    let project = ProjectId::new("hidden-selection").unwrap();
    app.screen.project = Some(project.clone());
    native_logic(&ctx, &mut app, &mut frame);
    assert_eq!(
        take(&log),
        [
            Observed::Selection(Some(project), None),
            Observed::Maintain(minimized, true)
        ]
    );
    assert_cancels(&mut rx, 1);

    // The first UI pass finds the probe's tab behind the Artifacts tab.
    let hidden = Visibility {
        expanded: false,
        minimized: false,
        ..minimized
    };
    let output = native_ui(&ctx, &mut app, &mut frame, input(false));
    assert_eq!(take(&log), [Observed::Maintain(hidden, true)]);
    assert_cancels(&mut rx, 1);
    let pos = title_position(&output.shapes);
    for pressed in [true, false] {
        let mut input = input(false);
        input.events = vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::default(),
            },
        ];
        native_ui(&ctx, &mut app, &mut frame, input);
    }
    take(&log);
    while rx.try_recv().is_ok() {}
    // A logic-only pass remembers that the tab was in front.
    native_logic(&ctx, &mut app, &mut frame);
    assert_eq!(take(&log), [Observed::Maintain(minimized, true)]);
    assert_cancels(&mut rx, 1);

    // A visible child can make eframe run UI even with the root minimized.
    // Calling BOTH actual App entry points must still maintain/cancel only once.
    native_ui(&ctx, &mut app, &mut frame, input(true));
    assert_eq!(take(&log), [Observed::Maintain(minimized, true)]);
    assert_cancels(&mut rx, 1);
    native_ui(&ctx, &mut app, &mut frame, input(false));
    assert_eq!(
        take(&log),
        [
            Observed::Maintain(
                Visibility {
                    minimized: false,
                    ..minimized
                },
                true
            ),
            Observed::Render
        ]
    );
    assert_cancels(&mut rx, 0);
}

fn click(ctx: &egui::Context, screen: &mut CoreClientScreen, pos: egui::Pos2) {
    for pressed in [true, false] {
        let mut input = input(false);
        input.events = vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::default(),
            },
        ];
        compose(ctx, screen, input);
    }
}

fn shift_button(pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::SHIFT,
    }
}

fn send(ctx: &egui::Context, screen: &mut CoreClientScreen, events: Vec<egui::Event>) {
    let mut input = input(false);
    input.events = events;
    compose(ctx, screen, input);
}

/// A window whose Browser area (the probe) is in front of the right-hand bottom leaf, and the
/// icon of that leaf's Pull requests tab, which is behind it.
fn browser_in_front() -> (CoreClientScreen, egui::Context, Log, egui::Pos2) {
    let log = Log::default();
    let shared = Arc::new(Mutex::new(Shared {
        connected: true,
        features: features(&log, Availability::Implemented { required: &[] }),
        ..Shared::default()
    }));
    let (tx, _rx) = tokio::sync::mpsc::channel(64);
    let mut screen = CoreClientScreen::new(shared, tx, None, None);
    let ctx = egui::Context::default();
    let first = compose(&ctx, &mut screen, input(false));
    click(&ctx, &mut screen, title_position(&first.shapes));
    let shown = compose(&ctx, &mut screen, input(false));
    let pull_requests = text_position(
        &shown.shapes,
        crate::core_client::shell::feature_icon(FeatureId::PullRequests),
    );
    take(&log);
    (screen, ctx, log, pull_requests)
}

fn is_open(screen: &CoreClientScreen, feature: FeatureId) -> bool {
    screen
        .dock
        .find_tab(&crate::core_client::shell::CoreTab::Feature(feature))
        .is_some()
}

// Given: the Browser area in front of the right-hand bottom leaf, with Pull requests behind it
// When: Pull requests is pressed with Shift held, and released, in one frame
// Then: in that very frame the tab is closed and the Browser neither lost its place nor was
//       hidden, which a tab that was brought forward for a frame would have done
#[test]
fn a_shift_click_closes_a_tab_in_the_frame_of_the_release_without_hiding_the_front_one() {
    let (mut screen, ctx, log, pos) = browser_in_front();

    send(
        &ctx,
        &mut screen,
        vec![
            egui::Event::PointerMoved(pos),
            shift_button(pos, true),
            shift_button(pos, false),
        ],
    );

    let observed = take(&log);
    assert!(
        !observed
            .iter()
            .any(|o| matches!(o, Observed::Maintain(visibility, _) if !visibility.expanded)),
        "the Browser was hidden: {observed:?}"
    );
    assert!(observed.contains(&Observed::Render), "{observed:?}");
    assert!(!is_open(&screen, FeatureId::PullRequests));
    assert!(is_open(&screen, FeatureId::Browser));
}

// Given: the same window
// When: Shift is pressed on the Pull requests tab, the pointer is moved far enough to drag a
//       tab, and the button is released over the tab again
// Then: nothing is dragged, the front tab is not hidden, and the tab stays open: a pointer
//       that went that far has not clicked
#[test]
fn a_shift_press_that_went_far_and_came_back_neither_drags_nor_closes() {
    let (mut screen, ctx, log, pos) = browser_in_front();

    send(
        &ctx,
        &mut screen,
        vec![egui::Event::PointerMoved(pos), shift_button(pos, true)],
    );
    let away = pos + egui::vec2(120.0, 90.0);
    send(&ctx, &mut screen, vec![egui::Event::PointerMoved(away)]);
    send(&ctx, &mut screen, vec![egui::Event::PointerMoved(away)]);
    assert!(ctx.dragged_id().is_none(), "a tab is being dragged");
    send(&ctx, &mut screen, vec![egui::Event::PointerMoved(pos)]);
    send(&ctx, &mut screen, vec![shift_button(pos, false)]);
    send(&ctx, &mut screen, vec![]);

    assert!(ctx.dragged_id().is_none(), "a tab is being dragged");
    assert!(is_open(&screen, FeatureId::PullRequests));
    assert!(is_open(&screen, FeatureId::Browser));
    let observed = take(&log);
    assert!(
        !observed
            .iter()
            .any(|o| matches!(o, Observed::Maintain(visibility, _) if !visibility.expanded)),
        "the front tab was hidden: {observed:?}"
    );
}

// Given: the same window
// When: Shift is pressed on the Pull requests tab, the pointer moves a little, and the button is
//       released
// Then: the tab is closed
#[test]
fn a_shift_click_that_moves_a_little_still_closes() {
    let (mut screen, ctx, _log, pos) = browser_in_front();
    let moved = pos + egui::vec2(3.0, 0.0);

    send(
        &ctx,
        &mut screen,
        vec![egui::Event::PointerMoved(pos), shift_button(pos, true)],
    );
    send(&ctx, &mut screen, vec![egui::Event::PointerMoved(moved)]);
    send(&ctx, &mut screen, vec![shift_button(moved, false)]);

    assert!(!is_open(&screen, FeatureId::PullRequests));
    assert!(is_open(&screen, FeatureId::Browser));
}

// Given: the same window, with Shift pressed on the Pull requests tab
// When: a modal is on screen for some frames and the button is released at the same place
// Then: the tab stays open and the release does not reach what is behind the modal
#[test]
fn a_modal_opened_after_the_press_keeps_the_tab_open() {
    let (mut screen, ctx, _log, pos) = browser_in_front();
    let over_modal = |ctx: &egui::Context, screen: &mut CoreClientScreen, events| {
        let mut input = input(false);
        input.events = events;
        let mut output = ctx.run_ui(input, |ui| {
            screen.logic(ui.ctx());
            screen.ui(ui);
            egui::Modal::new(egui::Id::unique("test-modal")).show(ui.ctx(), |ui| {
                ui.label("a modal");
            });
        });
        output.textures_delta.clear();
    };

    send(
        &ctx,
        &mut screen,
        vec![egui::Event::PointerMoved(pos), shift_button(pos, true)],
    );
    over_modal(&ctx, &mut screen, vec![]);
    over_modal(&ctx, &mut screen, vec![]);
    over_modal(&ctx, &mut screen, vec![shift_button(pos, false)]);
    over_modal(&ctx, &mut screen, vec![]);

    assert!(is_open(&screen, FeatureId::PullRequests));
    assert!(is_open(&screen, FeatureId::Browser));
}

fn picture() -> ArtifactRef {
    ArtifactRef {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new("t").unwrap(),
        artifact_id: format!("artifact-{}", "07".repeat(16)),
        digest: "07".repeat(32),
    }
}

#[test]
fn a_preview_asked_for_behind_another_tab_brings_the_area_forward_so_it_can_start() {
    let log = Log::default();
    let shared = Arc::new(Mutex::new(Shared {
        connected: true,
        features: features(&log, Availability::Implemented { required: &[] }),
        ..Shared::default()
    }));
    let (tx, _rx) = tokio::sync::mpsc::channel(64);
    let mut screen = CoreClientScreen::new(shared.clone(), tx, None, None);
    let ctx = egui::Context::default();
    compose(&ctx, &mut screen, input(false));
    let hidden = take(&log);
    assert!(
        !hidden.contains(&Observed::Render),
        "the area starts behind the Artifacts tab: {hidden:?}"
    );
    // The same route the artifacts feature takes: the frame's reference reaches the
    // browser feature and its tab is brought forward for it.
    shared.lock().unwrap().features.open_preview(picture());
    compose(&ctx, &mut screen, input(false));
    let opened = take(&log);
    assert_eq!(opened.first(), Some(&Observed::Preview));
    assert!(
        opened
            .iter()
            .any(|o| matches!(o, Observed::Maintain(v, true) if v.expanded)),
        "{opened:?}"
    );
    assert!(opened.contains(&Observed::Render), "{opened:?}");
    // Asking once opens once: the user may switch to another tab again.
    let again = compose(&ctx, &mut screen, input(false));
    click(
        &ctx,
        &mut screen,
        text_position(&again.shapes, &artifacts_tab()),
    );
    take(&log);
    compose(&ctx, &mut screen, input(false));
    assert!(
        !take(&log).contains(&Observed::Render),
        "a spent request is not repeated"
    );
}

#[test]
fn a_preview_the_core_cannot_show_is_refused_with_a_message_not_queued() {
    let log = Log::default();
    let mut shared = Shared {
        connected: true,
        capabilities: vec![],
        features: features(
            &log,
            Availability::Implemented {
                required: &[Capability::Queries],
            },
        ),
        ..Shared::default()
    };
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    let (mut project, mut selected) = (None, None);
    crate::core_client::apply_frame(
        &tx,
        &mut shared,
        &mut project,
        &mut selected,
        FeatureFrame {
            previews: vec![picture()],
            ..FeatureFrame::default()
        },
    );
    assert!(take(&log).is_empty(), "nothing reached the feature");
    assert!(shared.status.contains("preview"), "{}", shared.status);
}

#[test]
fn the_conversation_header_button_brings_forward_the_area_of_what_the_thread_produced() {
    let log = Log::default();
    let shared = Arc::new(Mutex::new(Shared {
        connected: true,
        features: features(&log, Availability::Implemented { required: &[] }),
        ..Shared::default()
    }));
    let (tx, _rx) = tokio::sync::mpsc::channel(64);
    let mut screen = CoreClientScreen::new(
        shared.clone(),
        tx,
        Some(ProjectId::new("p").unwrap()),
        Some(ThreadId::new("t").unwrap()),
    );
    let ctx = egui::Context::default();
    compose(&ctx, &mut screen, input(false));
    take(&log);
    let hidden = compose(&ctx, &mut screen, input(false));
    assert!(!take(&log).contains(&Observed::Render));
    // The preview button of the conversation header, clicked like a user does.
    click(
        &ctx,
        &mut screen,
        text_position(&hidden.shapes, crate::theme::icons::BROWSER),
    );
    compose(&ctx, &mut screen, input(false));
    assert!(
        take(&log).contains(&Observed::Render),
        "the area the button names is brought forward and drawn"
    );
}

/// An on-demand area that the default layout does not place.
struct OnDemand;
impl Feature for OnDemand {
    fn id(&self) -> FeatureId {
        FeatureId::Settings
    }
    fn title(&self) -> &'static str {
        "on-demand area"
    }
    fn availability(&self) -> Availability {
        Availability::Implemented { required: &[] }
    }
    fn render(&mut self, _ui: &mut egui::Ui, _ctx: &mut FeatureContext<'_>) {}
}

#[test]
fn a_revealed_area_missing_from_the_layout_is_opened_as_a_tab() {
    let log = Log::default();
    let shared = Arc::new(Mutex::new(Shared {
        connected: true,
        features: Features {
            grants: Default::default(),
            features: vec![
                Box::new(OnDemand),
                Box::new(Probe {
                    log: log.clone(),
                    availability: Availability::Implemented { required: &[] },
                }),
            ],
            data: DataInbox::default(),
            selection: None,
            expanded: Default::default(),
            pins: Default::default(),
        },
        ..Shared::default()
    }));
    let (tx, _rx) = tokio::sync::mpsc::channel(64);
    let mut screen = CoreClientScreen::new(shared.clone(), tx, None, None);
    let ctx = egui::Context::default();
    let tab = crate::theme::icons::with_icon(
        crate::core_client::shell::feature_icon(FeatureId::Settings),
        "on-demand area",
    );
    let first = compose(&ctx, &mut screen, input(false));
    assert!(try_text_position(&first.shapes, &tab).is_none());
    shared.lock().unwrap().features.reveal(FeatureId::Settings);
    compose(&ctx, &mut screen, input(false));
    let revealed = compose(&ctx, &mut screen, input(false));
    assert!(
        try_text_position(&revealed.shapes, &tab).is_some(),
        "the request adds a tab for the area"
    );
    // A revealed area that already has a tab is brought to the front of its leaf.
    take(&log);
    shared.lock().unwrap().features.reveal(FeatureId::Browser);
    compose(&ctx, &mut screen, input(false));
    let front = compose(&ctx, &mut screen, input(false));
    assert!(take(&log).contains(&Observed::Render));
    // The request is spent: the user's own tab switch afterwards is not undone.
    click(
        &ctx,
        &mut screen,
        text_position(&front.shapes, &artifacts_tab()),
    );
    take(&log);
    compose(&ctx, &mut screen, input(false));
    assert!(!take(&log).contains(&Observed::Render));
}

// Given: a card's artifact that is an image
// Then: it is queued for the artifacts feature, whose section comes forward; nothing is read,
//       and no browser preview is asked for (a page is opened in the default app instead)
#[test]
fn a_card_sends_an_image_to_the_artifacts_feature() {
    use crate::core_client::transcript::artifacts::OpenArtifact;
    let log = Log::default();
    let mut features = features(&log, Availability::Implemented { required: &[] });
    features
        .features
        .push(Box::new(artifacts::ArtifactsFeature::default()));
    let requested = |features: &mut Features| {
        features
            .features
            .iter_mut()
            .find_map(|f| f.as_artifacts_mut())
            .and_then(|artifacts| artifacts.requested().cloned())
    };
    assert_eq!(requested(&mut features), None);
    features.open_card_artifact(OpenArtifact {
        reference: picture(),
        title: "chart".into(),
        media_type: "image/png".into(),
    });
    assert!(take(&log).is_empty());
    assert_eq!(features.take_focus(), [FeatureId::Artifacts]);
    assert_eq!(requested(&mut features), Some(picture()));
}
