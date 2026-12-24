//! The View pane's mode: Preview or Agent browser, what decides it, what it costs the
//! connection, and how the pane looks in each. The core is a script answering what the
//! feature asks; the agents' list of runs is read again on a clock the test moves by hand.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use web_time::Instant;

use egui::Role;
use egui_kittest::kittest::NodeT;
use workbench_protocol::{
    commands::{Command, CommandReply, CommandResult},
    ids::RunId,
    namespaces::browser::{
        BrowserCommand, BrowserQuery, BrowserReply, BrowserResult,
        observation::{
            ObservationId, ObservationReply, ObservationResult, ObservationScope,
            ObservationSnapshot, ObservationState, ObservationTab,
        },
    },
    queries::QueryReply,
};

use super::*;
use crate::core_client::{
    features::{
        FeatureAction, FeatureRequest,
        data::{DataKey, DataRequest},
    },
    transcript::artifacts::OpenArtifact,
};
use mode::ViewMode;

fn oid(n: u64) -> ObservationId {
    ObservationId::new(format!("{n:032x}")).unwrap()
}

fn scope(run: &str) -> ObservationScope {
    ObservationScope {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new("t").unwrap(),
        run: RunId::new(run).unwrap(),
        incarnation: RunId::new("i1").unwrap(),
        core_epoch: 7,
        browser_generation: 1,
        page_generation: 1,
    }
}

fn image(n: u8) -> OpenArtifact {
    OpenArtifact {
        reference: ArtifactRef {
            project: ProjectId::new("p").unwrap(),
            thread: ThreadId::new("t").unwrap(),
            artifact_id: format!("artifact-{}", format!("{n:02x}").repeat(16)),
            digest: format!("{n:02x}").repeat(32),
        },
        title: format!("shot-{n}.png"),
        media_type: "image/png".to_owned(),
    }
}

struct Rig {
    feature: BrowserFeature,
    selection: Selection,
    cache: Cache,
    inbox: DataInbox,
    frame: FeatureFrame,
    scopes: Vec<ObservationScope>,
    subscriptions: HashMap<ObservationId, ObservationScope>,
    serial: u64,
    asked: Vec<FeatureRequest>,
    keys: HashMap<u64, DataKey>,
    clock: Arc<Mutex<Instant>>,
    /// The Subagents tab draws panes that show these runs.
    watching: Vec<RunId>,
    /// The room the dock gave the feature on its last pass.
    room: egui::Rect,
}

impl Rig {
    fn new(runs: &[&str]) -> Self {
        let clock = Arc::new(Mutex::new(Instant::now()));
        let reads = Arc::clone(&clock);
        let mut feature =
            BrowserFeature::with_clock(Clock::from_fn(move || *reads.lock().unwrap()));
        Feature::reset(&mut feature);
        Self {
            feature,
            selection: selection_of("t"),
            cache: Cache::default(),
            inbox: DataInbox::default(),
            frame: FeatureFrame::default(),
            scopes: runs.iter().map(|run| scope(run)).collect(),
            subscriptions: HashMap::new(),
            serial: 0,
            asked: Vec::new(),
            keys: HashMap::new(),
            clock,
            watching: Vec::new(),
            room: egui::Rect::NOTHING,
        }
    }

    fn pass(&mut self, ui: &mut egui::Ui) {
        self.room = ui.max_rect();
        let visibility = Visibility {
            available: true,
            expanded: true,
            minimized: false,
        };
        let view = FeatureView {
            reads_held: false,
            connected: true,
            capabilities: &[Capability::Queries, Capability::Commands],
            cache: &self.cache,
            selection: &self.selection,
        };
        let mut ctx = FeatureContext {
            feature: FeatureId::Browser,
            view,
            frame: &mut self.frame,
            data: &mut self.inbox,
        };
        if !self.watching.is_empty() {
            self.feature.observation.band_begin(&mut ctx, ui.ctx());
            self.feature.observation.band_watch(self.watching.clone());
        }
        self.feature.maintain(&mut ctx, visibility);
        self.feature.render(ui, &mut ctx);
    }

    fn with_context<T>(
        &mut self,
        f: impl FnOnce(&mut BrowserFeature, &mut FeatureContext<'_>) -> T,
    ) -> T {
        let view = FeatureView {
            reads_held: false,
            connected: true,
            capabilities: &[Capability::Queries, Capability::Commands],
            cache: &self.cache,
            selection: &self.selection,
        };
        let mut ctx = FeatureContext {
            feature: FeatureId::Browser,
            view,
            frame: &mut self.frame,
            data: &mut self.inbox,
        };
        f(&mut self.feature, &mut ctx)
    }

    fn answer(&mut self, request: &FeatureRequest) -> FeatureReply {
        let observation = |reply| {
            FeatureReply::Query(Ok(QueryReply::Browser(BrowserReply::AgentObservation(
                reply,
            ))))
        };
        let command = |result| {
            FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Browser(
                BrowserResult::AgentObservation(result),
            ))))
        };
        match request {
            FeatureRequest::Query(Query::Browser(BrowserQuery::ListAgentRuns { .. })) => {
                observation(ObservationReply::Runs {
                    scopes: self.scopes.clone(),
                })
            }
            FeatureRequest::Query(Query::Browser(BrowserQuery::GetAgentObservation { scope })) => {
                observation(ObservationReply::Snapshot(Box::new(ObservationSnapshot {
                    scope: scope.clone(),
                    revision: 1,
                    state: ObservationState::Live,
                    tabs: vec![ObservationTab {
                        id: oid(1),
                        title: "Example".into(),
                        url: "https://example.test".into(),
                    }],
                    active_tab: Some(oid(1)),
                    activity: Vec::new(),
                })))
            }
            FeatureRequest::Query(Query::Browser(BrowserQuery::GetAgentSubscription {
                subscription,
            })) => {
                self.serial += 1;
                observation(ObservationReply::Subscription {
                    subscription: subscription.clone(),
                    scope: self.subscriptions[subscription].clone(),
                    token: Some(oid(900 + self.serial)),
                    state: ObservationState::Starting,
                })
            }
            FeatureRequest::Command(Command::Browser(BrowserCommand::SubscribeAgentFrames {
                scope,
            })) => {
                self.serial += 1;
                let id = oid(100 + self.serial);
                self.subscriptions.insert(id.clone(), scope.clone());
                command(ObservationResult::Subscribed {
                    subscription: id,
                    state: ObservationState::Starting,
                })
            }
            FeatureRequest::Command(Command::Browser(BrowserCommand::UnsubscribeAgentFrames {
                subscription,
            })) => {
                self.subscriptions.remove(subscription);
                command(ObservationResult::Unsubscribed {})
            }
            other => panic!("the browser feature asked {other:?}"),
        }
    }

    fn subscribes(&self) -> usize {
        self.count(|request| {
            matches!(
                request,
                FeatureRequest::Command(Command::Browser(
                    BrowserCommand::SubscribeAgentFrames { .. }
                ))
            )
        })
    }

    fn unsubscribes(&self) -> usize {
        self.count(|request| {
            matches!(
                request,
                FeatureRequest::Command(Command::Browser(
                    BrowserCommand::UnsubscribeAgentFrames { .. }
                ))
            )
        })
    }

    fn lists(&self) -> usize {
        self.count(|request| {
            matches!(
                request,
                FeatureRequest::Query(Query::Browser(BrowserQuery::ListAgentRuns { .. }))
            )
        })
    }

    fn count(&self, which: impl Fn(&FeatureRequest) -> bool) -> usize {
        self.asked.iter().filter(|request| which(request)).count()
    }
}

type Screen = Harness<'static, Rig>;

fn screen_of(rig: Rig, size: egui::Vec2) -> Screen {
    Harness::builder()
        .allow_missing_glyphs()
        .with_size(size)
        .build_ui_state(|ui, rig: &mut Rig| rig.pass(ui), rig)
}

fn screen(runs: &[&str]) -> Screen {
    screen_of(Rig::new(runs), SIZE)
}

/// Draws and answers what the feature asked, until a pass asks for nothing more.
fn pump(screen: &mut Screen) {
    for _ in 0..40 {
        screen.run_steps(2);
        let (actions, data): (Vec<FeatureAction>, Vec<_>) = {
            let frame = &mut screen.state_mut().frame;
            (
                std::mem::take(&mut frame.actions),
                std::mem::take(&mut frame.data),
            )
        };
        if actions.is_empty() && data.is_empty() {
            return;
        }
        for action in data {
            let rig = screen.state_mut();
            match &action.request {
                DataRequest::Start(source) => {
                    let key = rig.inbox.claim(&action, source.clone()).expect("claim");
                    rig.keys.insert(action.tag, key);
                }
                DataRequest::Cancel => {
                    rig.keys.remove(&action.tag);
                    rig.inbox.remove(FeatureId::Browser, action.tag);
                }
            }
        }
        for action in actions {
            let rig = screen.state_mut();
            rig.asked.push(action.request.clone());
            let reply = rig.answer(&action.request);
            rig.feature.reply(action.tag, reply);
        }
    }
    panic!("the feature kept asking");
}

fn mode(screen: &Screen) -> ViewMode {
    screen.state().feature.mode
}

fn advance(screen: &mut Screen, by: Duration) {
    *screen.state().clock.lock().unwrap() += by;
}

fn is_selected(screen: &Screen, label: &str) -> bool {
    screen
        .get_by_role_and_label(Role::Button, label)
        .accesskit_node()
        .toggled()
        .is_some_and(|toggled| toggled == egui::accesskit::Toggled::True)
}

// Given: a conversation with no artifact open, whose list of agent pages has a run
// Then: the first list decides Agent browser; the pane started at Preview and the run is
//       not watched by that
#[test]
fn the_first_list_with_a_run_decides_agent_browser() {
    let mut screen = screen(&["run-1"]);
    screen.run_steps(2);
    assert_eq!(mode(&screen), ViewMode::Preview);
    assert!(!screen.state().feature.settled);
    pump(&mut screen);
    assert_eq!(mode(&screen), ViewMode::AgentBrowser);
    assert!(screen.state().feature.settled);
    assert!(is_selected(&screen, "Show Agent browser"));
    assert_eq!(
        screen.state().subscribes(),
        0,
        "a list does not watch a run"
    );
}

// Given: a conversation with no artifact open and no agent page
// Then: the first list decides Preview
#[test]
fn the_first_list_without_a_run_decides_preview() {
    let mut screen = screen(&[]);
    pump(&mut screen);
    assert_eq!(mode(&screen), ViewMode::Preview);
    assert!(screen.state().feature.settled);
}

// Given: an image opened before the list arrives
// Then: the pane shows Preview, and the run that appears later does not take it over: a
//       dot beside Agent browser says it is there
#[test]
fn an_open_before_the_list_keeps_preview_and_the_dot_says_an_agent_page_is_there() {
    let mut screen = screen(&["run-1"]);
    screen.state_mut().feature.open_image(image(1));
    screen.run_steps(2);
    assert_eq!(mode(&screen), ViewMode::Preview);
    assert!(screen.state().feature.settled);
    assert!(screen.query_by_label("An agent page is open").is_none());
    pump(&mut screen);
    assert_eq!(mode(&screen), ViewMode::Preview);
    screen.get_by_label("An agent page is open");
}

// Given: a pane at Preview with an agent page open
// When: its last tab is closed
// Then: the pane stays at Preview, and what the person chose stays across passes
#[test]
fn the_last_tab_closing_and_a_pass_change_nothing_and_a_choice_is_kept() {
    let mut screen = screen(&["run-1"]);
    screen.state_mut().feature.open_image(image(1));
    pump(&mut screen);
    let id = screen.state().feature.images.tabs[0].id;
    screen
        .state_mut()
        .feature
        .requests
        .push(UiRequest::Close(id));
    pump(&mut screen);
    assert!(screen.state().feature.images.tabs.is_empty());
    assert_eq!(mode(&screen), ViewMode::Preview);

    screen.get_by_label("Show Agent browser").click();
    pump(&mut screen);
    assert_eq!(mode(&screen), ViewMode::AgentBrowser);
    for _ in 0..3 {
        advance(&mut screen, Duration::from_secs(31));
        pump(&mut screen);
    }
    assert_eq!(mode(&screen), ViewMode::AgentBrowser);

    screen.get_by_label("Show Preview").click();
    pump(&mut screen);
    assert_eq!(mode(&screen), ViewMode::Preview);
}

// Given: a conversation whose mode was chosen
// When: another conversation is selected
// Then: the pane decides again from what that conversation has
#[test]
fn another_conversation_decides_again() {
    let mut screen = screen(&["run-1"]);
    pump(&mut screen);
    assert_eq!(mode(&screen), ViewMode::AgentBrowser);
    screen.state_mut().scopes.clear();
    screen.state_mut().selection = selection_of("other");
    screen
        .state_mut()
        .with_context(|feature, ctx| feature.selection_changed(ctx));
    assert_eq!(mode(&screen), ViewMode::Preview);
    assert!(!screen.state().feature.settled);
    pump(&mut screen);
    assert_eq!(mode(&screen), ViewMode::Preview);
    assert!(screen.state().feature.settled);
}

// Given: a pane at Preview
// When: a run is asked to be viewed (a View intent)
// Then: the pane shows Agent browser
#[test]
fn a_run_asked_for_is_shown() {
    use workbench_protocol::namespaces::browser::observation::ObservationTarget;
    let mut screen = screen(&[]);
    screen.state_mut().feature.open_image(image(1));
    pump(&mut screen);
    assert_eq!(mode(&screen), ViewMode::Preview);
    screen.state_mut().feature.observe_run(ObservationTarget {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new("t").unwrap(),
        run: RunId::new("run-1").unwrap(),
    });
    pump(&mut screen);
    assert_eq!(mode(&screen), ViewMode::AgentBrowser);
}

// Given: a connected pane at Preview, nothing else asking for the agents' observation
// Then: its first pass asks for the list of runs and subscribes to nothing; the list is read
//       again on its period; a run in the list is not subscribed to by Preview
#[test]
fn preview_reads_only_the_list_of_runs() {
    let mut screen = screen(&["run-1"]);
    screen.state_mut().feature.open_image(image(1));
    screen.run_steps(2);
    assert!(
        !screen.state().frame.actions.is_empty(),
        "the list is asked for in the first pass"
    );
    pump(&mut screen);
    assert_eq!(screen.state().lists(), 1);
    advance(&mut screen, Duration::from_secs(31));
    pump(&mut screen);
    assert_eq!(
        screen.state().lists(),
        2,
        "the period goes on behind Preview"
    );
    assert_eq!(screen.state().subscribes(), 0);
}

// Given: Agent browser, with a run in the list
// When: the run is pressed, and then Preview is chosen, and then Agent browser again
// Then: the run is subscribed to on the press; Preview releases the stream; Agent browser
//       subscribes afresh
#[test]
fn the_stream_is_watched_only_while_agent_browser_is_shown() {
    let mut screen = screen(&["run-1"]);
    pump(&mut screen);
    assert_eq!(mode(&screen), ViewMode::AgentBrowser);
    assert_eq!(screen.state().subscribes(), 0);
    screen.get_by_label("run-1").click();
    pump(&mut screen);
    assert_eq!(screen.state().subscribes(), 1);
    assert_eq!(screen.state().unsubscribes(), 0);

    screen.get_by_label("Show Preview").click();
    pump(&mut screen);
    assert_eq!(
        screen.state().unsubscribes(),
        1,
        "Preview releases the stream"
    );
    advance(&mut screen, Duration::from_secs(31));
    pump(&mut screen);
    assert_eq!(
        screen.state().subscribes(),
        1,
        "Preview subscribes to nothing"
    );

    screen.get_by_label("Show Agent browser").click();
    pump(&mut screen);
    assert_eq!(screen.state().subscribes(), 2, "subscribed afresh");
}

// Given: a run the Subagents tab shows a pane of
// When: the pane goes from Agent browser to Preview
// Then: the watch is kept, as the Subagents tab needs it
#[test]
fn preview_keeps_the_watch_the_subagents_tab_needs() {
    let mut screen = screen(&["run-1"]);
    screen.state_mut().watching = vec![RunId::new("run-1").unwrap()];
    pump(&mut screen);
    screen.get_by_label("Show Agent browser").click();
    pump(&mut screen);
    screen.get_by_label("run-1").click();
    pump(&mut screen);
    assert_eq!(screen.state().subscribes(), 1);
    screen.get_by_label("Show Preview").click();
    pump(&mut screen);
    assert_eq!(
        screen.state().unsubscribes(),
        0,
        "the Subagents pane still watches"
    );
}

// Given: Agent browser shown and pages open
// Then: each page is told it is hidden
#[test]
fn a_page_is_hidden_while_agent_browser_is_shown() {
    let mut screen = screen(&["run-1"]);
    screen.state_mut().feature.open_preview(flow::artifact(1));
    pump(&mut screen);
    assert_eq!(mode(&screen), ViewMode::Preview);
    screen.get_by_label("Show Agent browser").click();
    pump(&mut screen);
    assert!(screen.state().feature.previews.iter().all(|p| !p.visible));
}

// Given: a pane 150 wide
// Then: the modes are one menu named after the one shown
#[test]
fn a_narrow_pane_has_the_modes_in_one_menu() {
    let mut screen = screen_of(Rig::new(&[]), egui::vec2(150.0, 300.0));
    pump(&mut screen);
    screen.get_by_label("View: Preview");
    assert!(screen.query_by_label("Show Agent browser").is_none());
}

/// The text `label` is drawn in the middle of what the mode row left of the pane.
fn assert_centered(screen: &Screen, label: &str) {
    let text = screen.get_by_label(label).rect();
    let row = screen
        .get_by_role_and_label(Role::Button, "Show Preview")
        .rect();
    let room = screen.state().room;
    let below = egui::Rect::from_min_max(egui::pos2(room.min.x, row.max.y), room.max);
    assert!(
        (text.center().x - below.center().x).abs() <= 1.0,
        "{label}: {text:?} in {below:?}"
    );
    let gap = screen.ctx.global_style().spacing.item_spacing.y;
    assert!(
        (text.center().y - below.center().y).abs() <= gap + 1.0,
        "{label}: {text:?} in {below:?}"
    );
}

// Given: nothing is open, and no agent page
// Then: each mode says so, centered in the area it has
#[test]
fn the_empty_states_are_centered() {
    let mut screen = screen(&[]);
    pump(&mut screen);
    assert_eq!(mode(&screen), ViewMode::Preview);
    assert_centered(&screen, "Nothing is open");

    screen.get_by_label("Show Agent browser").click();
    pump(&mut screen);
    assert_centered(&screen, "No agent page is open");
    assert!(
        screen
            .query_by_label_contains("A page appears here when an agent uses")
            .is_none(),
        "the short words only"
    );
}

fn selection_of(thread: &str) -> Selection {
    Selection {
        project: Some(ProjectId::new("p").unwrap()),
        thread: Some(ThreadId::new(thread).unwrap()),
    }
}
