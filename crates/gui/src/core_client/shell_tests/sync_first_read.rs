//! A tab opened while the cut on screen is being replaced: what it reads by itself is not
//! asked of the connection (which would refuse it as a lost connection), and is asked once the
//! new cut is installed, for the selection that is current then. Time is the frame's injected
//! clock and completion is the install and the replies, never a wait.
use std::cell::RefCell;
use std::time::Duration;
use web_time::Instant;

use super::*;
use crate::core_client::{SYNC_VISIBLE_AFTER, features::FeatureView};
use workbench_protocol::{
    commands::{Command, CommandReply, CommandResult, ThreadTarget},
    events::UiEvent,
    namespaces::{
        ExecutionQuery, LanesQuery, WorkspaceEvent,
        artifacts::ArtifactsQuery,
        diagnostics::{
            DiagnosticsQuery, DiagnosticsReply, ReadOutcome, UsageRange, UsageSummary, UsageTotals,
        },
        mcp::{
            McpCommand, McpOperationId, McpOperationKind, McpOperationState, McpOperationView,
            McpOrigin, McpOutcome, McpQuery, McpReply, McpResult, McpRevision, McpServerDefinition,
            McpServerState, McpServerStatus, McpServerView, McpSettings, McpTemplate,
            McpTemplatePart, McpTransport,
        },
        pull_requests::PullRequestsQuery,
    },
    operation::{OperationState, OperationView},
};

/// Shorter than the time a replacement takes to be shown: no band yet.
const BEFORE_BAND: Duration = Duration::from_millis(50);

/// A window whose cut starts being replaced, `elapsed` ago, with `tab` brought to the front
/// and another thread selected, both after the replacement began. Nothing is answered;
/// `offered_while_syncing` holds what the features asked the queue for.
fn open_during_sync(tab: CoreTab, elapsed: Duration) -> Screen {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    let start = Instant::now();
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.begin_resync_at(start);
        shared.offered_while_syncing.clear();
    }
    screen.harness.state_mut().clock_at = Some(start + elapsed);
    shell::focus(&mut screen.harness.state_mut().dock, tab);
    screen.harness.run_steps(4);
    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    screen.harness.run_steps(4);
    screen
}

fn offered(screen: &Screen) -> Vec<(FeatureId, &'static str)> {
    screen.shared.lock().unwrap().offered_while_syncing.clone()
}

/// Installs a new cut and runs the frames after it without answering: what the features ask.
fn asked_after_install(screen: &mut Screen) -> Vec<FeatureAction> {
    super::history_refresh::replace_with_snapshot(screen, |_| {});
    let mut asked = Vec::new();
    for _ in 0..6 {
        screen.harness.run_steps(1);
        while let Ok(action) = screen.actions.try_recv() {
            if let Action::Feature(action) = action {
                asked.push(action);
            }
        }
    }
    asked
}

/// Answers what the features ask, from the fixture for the workspace and from `answer` for the
/// rest, until a pass asks nothing more; returns everything that was asked.
fn serve(
    screen: &mut Screen,
    patch: &dyn Fn(&WorkspaceQuery, &mut WorkspaceReply),
    answer: &dyn Fn(&FeatureAction) -> Option<FeatureReply>,
) -> Vec<FeatureAction> {
    let mut asked = Vec::new();
    for _ in 0..8 {
        let mut round: Vec<FeatureAction> = Vec::new();
        for action in screen.settle_with(patch) {
            if let Action::Feature(action) = action {
                round.push(action);
            }
        }
        round.extend(
            HELD_LANE_QUERIES
                .take()
                .into_iter()
                .map(|(tag, query)| FeatureAction {
                    feature: FeatureId::Lanes,
                    tag,
                    request: FeatureRequest::Query(query),
                }),
        );
        if round.is_empty() {
            break;
        }
        for action in round {
            if let Some(reply) = answer(&action) {
                screen
                    .shared
                    .lock()
                    .unwrap()
                    .features
                    .reply(action.feature, action.tag, reply);
            }
            asked.push(action);
        }
    }
    asked
}

fn nothing(_: &WorkspaceQuery, _: &mut WorkspaceReply) {}

fn thread_of(action: &FeatureAction) -> Option<String> {
    match &action.request {
        FeatureRequest::Query(Query::Execution(ExecutionQuery::GetThreadExecution(
            ThreadTarget { thread },
        ))) => Some(thread.to_string()),
        FeatureRequest::Query(Query::Artifacts(ArtifactsQuery::List { thread, .. })) => {
            Some(thread.to_string())
        }
        FeatureRequest::Query(Query::PullRequests(PullRequestsQuery::GetThreadPullRequest {
            thread,
            ..
        })) => Some(thread.to_string()),
        _ => None,
    }
}

const OLD_FIXTURE_THREAD: &str = "thr-1";
const SELECTED_THREAD: &str = "thr-2";

/// The tab of each owner that reads by itself, and the owner.
fn owners() -> [(&'static str, CoreTab, FeatureId); 11] {
    let tab = |name, id| (name, CoreTab::Feature(id), id);
    [
        tab("lanes", FeatureId::Lanes),
        tab("usage", FeatureId::Diagnostics),
        tab("mcp", FeatureId::Mcp),
        tab("execution", FeatureId::Execution),
        tab("browser", FeatureId::Browser),
        tab("artifacts", FeatureId::Artifacts),
        tab("settings", FeatureId::Settings),
        tab("memory", FeatureId::Memory),
        tab("improvement", FeatureId::Improvement),
        tab("evaluation", FeatureId::Evaluation),
        tab("pull_requests", FeatureId::PullRequests),
    ]
}

// Given: a replacement that has not been shown yet, and one that has
// When: each tab that reads by itself is opened and another thread is selected during it
// Then: no owner offers the queue a query, command, data start or HTML read, whatever its kind;
//       the first frames after the install ask for the owner's own reads, and what is bound to a
//       thread names the thread that is selected then, never the one that was shown before
#[test]
fn a_tab_opened_during_the_replacement_asks_nothing_then_reads_for_the_selection() {
    for elapsed in [BEFORE_BAND, SYNC_VISIBLE_AFTER] {
        for (name, tab, owner) in owners() {
            let mut screen = open_during_sync(tab, elapsed);
            if owner == FeatureId::PullRequests {
                // The Pull requests tab reads the threads that a row or the selection asked
                // about; the selection of the frames above does.
                screen
                    .shared
                    .lock()
                    .unwrap()
                    .features
                    .pull_requests_mut()
                    .unwrap()
                    .enqueue_sidebar(
                        crate::core_client::features::pull_requests::PullRequestIntent::Want(
                            ThreadId::new(SELECTED_THREAD).unwrap(),
                        ),
                    );
                screen.harness.run_steps(3);
            }
            assert_eq!(
                offered(&screen),
                [],
                "{name} at {elapsed:?}: asked while the cut was replaced"
            );
            assert_eq!(
                screen.harness.state().selected,
                Some(ThreadId::new(SELECTED_THREAD).unwrap())
            );

            let asked = asked_after_install(&mut screen);
            assert!(
                asked.iter().any(|action| action.feature == owner),
                "{name} at {elapsed:?}: nothing asked after the install ({} requests)",
                asked.len()
            );
            // The sidebar rows ask about their own threads (pull requests, lanes), so only the
            // reads bound to the selection are held to it.
            for action in asked.iter().filter(|action| {
                matches!(action.feature, FeatureId::Execution | FeatureId::Artifacts)
            }) {
                if let Some(thread) = thread_of(action) {
                    assert_ne!(
                        thread, OLD_FIXTURE_THREAD,
                        "{name} at {elapsed:?}: a read of the thread shown before: {action:?}"
                    );
                }
            }
            if matches!(
                owner,
                FeatureId::Execution | FeatureId::Artifacts | FeatureId::PullRequests
            ) {
                assert!(
                    asked
                        .iter()
                        .any(|action| thread_of(action).as_deref() == Some(SELECTED_THREAD)),
                    "{name} at {elapsed:?}: the selected thread was not read"
                );
            }
        }
    }
}

// Given: a replacement under way, and the window minimized
// When: the features are maintained for a pass without a UI
// Then: nothing is asked while the cut is replaced; the same pass asks for the selected thread's
//       reads once it is installed
#[test]
fn a_minimized_window_asks_nothing_while_the_cut_is_replaced() {
    let mut shared = populated();
    let selection = crate::core_client::features::Selection {
        project: Some(ProjectId::new("proj-1").unwrap()),
        thread: Some(ThreadId::new(SELECTED_THREAD).unwrap()),
    };
    let mut pass = |reads_held: bool| {
        let s = &mut shared;
        s.features
            .maintain_minimized(FeatureView {
                reads_held,
                connected: true,
                capabilities: &s.capabilities,
                cache: &s.cache,
                selection: &selection,
            })
            .actions
    };
    let held = pass(true);
    assert!(held.is_empty(), "{} requests while held", held.len());
    let after = pass(false);
    assert!(
        after
            .iter()
            .any(|action| thread_of(action).as_deref() == Some(SELECTED_THREAD)),
        "the selected thread is read once nothing is held"
    );
}

const POST_INSTALL_LANE: &str = "Lane read after the install";

fn lanes_reply(payload: serde_json::Value) -> QueryReply {
    view(json!({"type": "lanes", "payload": payload}))
}

fn answer_lanes(action: &FeatureAction) -> Option<FeatureReply> {
    let FeatureRequest::Query(query) = &action.request else {
        return None;
    };
    let reply = match query {
        Query::Lanes(LanesQuery::ListLanes(list)) => {
            let items = if list.detached || list.lead_thread.as_str() != SELECTED_THREAD {
                vec![]
            } else {
                vec![json!({"lane_id": "lane-9", "thread_id": "thr-9",
                    "lead_thread_id": SELECTED_THREAD,
                    "policy": "attached", "management_revision": "5", "brief_revision": "2",
                    "objective_preview": POST_INSTALL_LANE, "generation": "1",
                    "start": "started", "last_activity_at": "1",
                    "latest_report_status": "working", "revision": "1"})]
            };
            lanes_reply(json!({"type": "lanes", "payload": {"items": items,
                "snapshot_revision": "1"}}))
        }
        Query::Execution(ExecutionQuery::ListRunDetails(_)) => view(json!({
            "type": "execution",
            "payload": {"type": "run_details", "payload": {"items": [],
                "snapshot_revision": "1"}}})),
        _ => return None,
    };
    Some(FeatureReply::Query(Ok(reply)))
}

// Given: the Lanes tab opened and another thread selected while the cut is replaced
// When: the new cut is installed and the core answers the reads that follow
// Then: no failure or retry is shown meanwhile, and the lane the core lists for the selected
//       thread appears
#[test]
fn the_lanes_tab_opened_during_the_replacement_lists_the_lanes_after_it() {
    let mut screen = open_during_sync(CoreTab::Feature(FeatureId::Lanes), BEFORE_BAND);
    assert_eq!(offered(&screen), []);
    assert!(
        screen
            .harness
            .query_by_label("Retry loading lanes")
            .is_none()
    );
    assert!(screen.harness.query_by_label(POST_INSTALL_LANE).is_none());

    super::history_refresh::replace_with_snapshot(&screen, |_| {});
    let asked = serve(&mut screen, &nothing, &answer_lanes);
    screen.harness.run_steps(3);
    assert!(asked.iter().any(|action| matches!(&action.request,
        FeatureRequest::Query(Query::Lanes(LanesQuery::ListLanes(list)))
            if list.lead_thread.as_str() == SELECTED_THREAD && !list.detached)));
    screen.harness.get_by_label(POST_INSTALL_LANE);
    assert!(
        screen
            .harness
            .query_by_label("Retry loading lanes")
            .is_none()
    );
}

// Given: a read that was refused for a lost connection, outside any replacement
// When: the Lanes tab shows it
// Then: it is still a failure with its retry: only the replacement is told apart
#[test]
fn a_refused_read_outside_a_replacement_is_still_a_failure() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    shell::focus(
        &mut screen.harness.state_mut().dock,
        CoreTab::Feature(FeatureId::Lanes),
    );
    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    let refuse = |action: &FeatureAction| {
        matches!(
            &action.request,
            FeatureRequest::Query(Query::Lanes(LanesQuery::ListLanes(_)))
        )
        .then(|| FeatureReply::Query(Err(FeatureError::new("disconnected"))))
    };
    serve(&mut screen, &nothing, &refuse);
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Retry loading lanes");
}

fn answer_todays_cost(action: &FeatureAction) -> Option<FeatureReply> {
    let FeatureRequest::Query(Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(get))) =
        &action.request
    else {
        return None;
    };
    (get.range == UsageRange::Today).then(|| {
        FeatureReply::Query(Ok(QueryReply::Diagnostics(DiagnosticsReply::Usage(
            Box::new(ReadOutcome {
                operation: OperationView {
                    operation_id: get.operation_id.clone(),
                    state: OperationState::Ready,
                    revision: Revision(1),
                    result: None,
                },
                data: Some(UsageSummary {
                    range: UsageRange::Today,
                    from_day: "2026-11-25".into(),
                    to_day: "2026-11-25".into(),
                    totals: UsageTotals {
                        requests: 3,
                        recorded_cost_micro_usd: 3_250_000,
                        ..Default::default()
                    },
                    days: vec![],
                    days_omitted: 0,
                    models: vec![],
                    models_omitted: 0,
                    facets: Default::default(),
                    rolled_up_requests_excluded: 0,
                    older_requests_excluded: 0,
                }),
            }),
        ))))
    })
}

// Given: the Usage tab opened during the replacement, and the footer without a cost of today
// When: the new cut is installed and the core answers what the diagnostics ask
// Then: the cost of today is read once after the install, and the footer shows it
#[test]
fn the_usage_tab_opened_during_the_replacement_reads_the_cost_after_it() {
    let mut screen = open_during_sync(CoreTab::Feature(FeatureId::Diagnostics), BEFORE_BAND);
    assert_eq!(offered(&screen), []);
    assert!(screen.harness.query_by_label("$3.25 today").is_none());

    super::history_refresh::replace_with_snapshot(&screen, |_| {});
    let asked = serve(&mut screen, &nothing, &answer_todays_cost);
    screen.harness.run_steps(3);
    let today_reads = asked
        .iter()
        .filter(|action| {
            matches!(
                &action.request,
                FeatureRequest::Query(Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(get)))
                    if get.range == UsageRange::Today
            )
        })
        .count();
    assert_eq!(today_reads, 1, "once, after the install");
    screen.harness.get_by_label("$3.25 today");
}

const POST_INSTALL_SERVER: &str = "docs-after-install";

fn mcp_revision() -> McpRevision {
    McpRevision::new("a".repeat(64)).unwrap()
}

fn mcp_settings() -> McpSettings {
    let literal = |value: &str| {
        McpTemplate(vec![McpTemplatePart::Literal {
            value: value.into(),
        }])
    };
    McpSettings {
        project: ProjectId::new("proj-1").unwrap(),
        revision: mcp_revision(),
        preparation_blocked: false,
        diagnostics: vec![],
        servers: vec![McpServerView {
            server_id: POST_INSTALL_SERVER.into(),
            origin: McpOrigin::ProjectToml,
            imported_exists: false,
            tombstone: false,
            definition: Some(McpServerDefinition {
                enabled: true,
                roles: vec!["orchestrator".into()],
                transport: McpTransport::Stdio {
                    command: literal("npx"),
                    args: vec![literal("docs")],
                    cwd: None,
                    env: Default::default(),
                },
                startup_timeout_ms: 10_000,
                request_timeout_ms: 30_000,
            }),
            diagnostics: vec![],
            state: McpServerState {
                status: McpServerStatus::Ready,
                reason: None,
            },
            secret_references: vec![],
            secret_states: Default::default(),
        }],
    }
}

fn answer_mcp(action: &FeatureAction) -> Option<FeatureReply> {
    let reply = match &action.request {
        FeatureRequest::Query(Query::Mcp(McpQuery::GetSettings { .. })) => FeatureReply::Query(Ok(
            QueryReply::Mcp(McpReply::Settings(Box::new(mcp_settings()))),
        )),
        FeatureRequest::Command(Command::Mcp(McpCommand::Refresh(refresh))) => {
            let operation: &McpOperationId = &refresh.operation_id;
            FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Mcp(
                McpResult::Operation(McpOperationView {
                    operation_id: operation.clone(),
                    project: ProjectId::new("proj-1").unwrap(),
                    kind: McpOperationKind::Refresh,
                    server_id: None,
                    state: McpOperationState::Succeeded {
                        outcome: McpOutcome::Settings {
                            revision: mcp_revision(),
                        },
                    },
                }),
            ))))
        }
        _ => return None,
    };
    Some(reply)
}

// Given: the MCP tab opened during the replacement, before its servers were read
// When: the new cut is installed and the core answers the refresh and the settings read
// Then: the tab says the servers are loading meanwhile (no failure), and lists the servers of the
//       answer afterwards
#[test]
fn the_mcp_tab_opened_during_the_replacement_lists_the_servers_after_it() {
    let mut screen = open_during_sync(CoreTab::Feature(FeatureId::Mcp), BEFORE_BAND);
    assert_eq!(offered(&screen), []);
    screen.harness.get_by_label("Loading MCP servers…");
    assert!(screen.harness.query_by_label(POST_INSTALL_SERVER).is_none());

    super::history_refresh::replace_with_snapshot(&screen, |_| {});
    let asked = serve(&mut screen, &nothing, &answer_mcp);
    screen.harness.run_steps(3);
    let refreshes = asked
        .iter()
        .filter(|action| {
            matches!(
                &action.request,
                FeatureRequest::Command(Command::Mcp(McpCommand::Refresh(_)))
            )
        })
        .count();
    assert_eq!(refreshes, 1, "the tab refreshes once after the install");
    screen.harness.get_by_label_contains(POST_INSTALL_SERVER);
    assert!(
        screen
            .harness
            .query_by_label("Loading MCP servers…")
            .is_none()
    );
}

const REINSTALLED_PROJECT: &str = "Project named by the new cut";

fn renames_the_project(_: &WorkspaceQuery, reply: &mut WorkspaceReply) {
    if let WorkspaceReply::Projects(page) = reply {
        for project in &mut page.items {
            if project.id.as_str() == "proj-1" {
                project.display_name = REINSTALLED_PROJECT.into();
            }
        }
    }
}

fn first_page_of(items: Vec<FamilyView>, next: Option<&str>) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::Families(Page {
        items,
        next_cursor: next.map(|cursor| workbench_protocol::ids::PageCursor::new(cursor).unwrap()),
        snapshot_revision: Revision(1),
    }))))
}

// Given: the first page of the family list read on the old cut, whose reply asks for a next page
//        with an old cursor that is not sent before a replacement starts, a change the core
//        reported on the old cut, and a project that the new cut names differently
// When: the sidebar passes during the replacement, the new cut is installed and the core answers
// Then: the sidebar asks nothing during the replacement, the old cursor is never asked after it,
//       the new cut's first pages build the lists (the project shows the new name, nothing of the
//       old page is in the families), and no request is left waiting
#[test]
fn the_sidebar_rebuilds_its_lists_from_the_new_cut_without_the_old_pages() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
            revision: Revision(9),
        }));
    screen.harness.run_steps(1);
    let mut lists = Vec::new();
    while let Ok(Action::Feature(action)) = screen.actions.try_recv() {
        lists.push(action);
    }
    let families = lists
        .iter()
        .find(|action| {
            matches!(
                &action.request,
                FeatureRequest::Query(Query::Workspace(WorkspaceQuery::ListFamilies(page)))
                    if page.cursor.is_none()
            )
        })
        .expect("the change asked for the family list");
    let old_family = FamilyView {
        key: ThreadId::new("thr-old-page").unwrap(),
        membership_epoch: 0,
        members: 1,
        archived: false,
        archived_at: None,
        archive_revision: Revision(1),
        pinned: false,
        pin_revision: Revision(1),
    };
    // What the change asked for besides the family list is answered when the fixture knows it,
    // and is refused with the old cut otherwise (as the connection does with what it holds when
    // the new cut is installed). The family list's reply asks for the next page, which the
    // sidebar queues for its next frame; the replacement starts before that frame sends it.
    let mut left_open = Vec::new();
    for action in lists.iter().filter(|action| action.tag != families.tag) {
        match &action.request {
            FeatureRequest::Query(Query::Workspace(
                query @ (WorkspaceQuery::ListProjects(_)
                | WorkspaceQuery::GetProjectLayout {}
                | WorkspaceQuery::GetThreadDetail(_)
                | WorkspaceQuery::GetProjectAccess(_)
                | WorkspaceQuery::GetNewThreadDefaults(_)
                | WorkspaceQuery::ListSkills(_)),
            )) => screen.shared.lock().unwrap().features.reply(
                FeatureId::Workspace,
                action.tag,
                FeatureReply::Query(Ok(QueryReply::Workspace(answer(query)))),
            ),
            _ => left_open.push(action.tag),
        }
    }
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Workspace,
        families.tag,
        first_page_of(vec![old_family], Some("old-cursor")),
    );
    let start = Instant::now();
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.begin_resync_at(start);
        shared.offered_while_syncing.clear();
    }
    screen.harness.state_mut().clock_at = Some(start + BEFORE_BAND);
    screen.harness.run_steps(4);
    assert_eq!(
        offered(&screen),
        [],
        "the old page, or any read, was sent while the cut was replaced"
    );

    super::history_refresh::replace_with_snapshot(&screen, |_| {});
    for tag in left_open {
        screen.shared.lock().unwrap().features.reply(
            FeatureId::Workspace,
            tag,
            FeatureReply::Query(Err(FeatureError::new("disconnected"))),
        );
    }
    let cursors = RefCell::new(Vec::new());
    screen.settle_with(&|query, reply| {
        if let WorkspaceQuery::ListFamilies(page) = query {
            cursors.borrow_mut().push(
                page.cursor
                    .as_ref()
                    .map(|cursor| cursor.as_str().to_owned()),
            );
        }
        renames_the_project(query, reply);
    });
    screen.harness.run_steps(3);
    let cursors = cursors.into_inner();
    assert!(!cursors.is_empty(), "the lists were read after the install");
    assert!(
        cursors.iter().all(Option::is_none),
        "an old cursor was asked: {cursors:?}"
    );
    {
        let shared = screen.shared.lock().unwrap();
        let workspace = shared.features.workspace().unwrap();
        assert!(
            !workspace.model().families.contains_key("thr-old-page"),
            "a page of the old list is in the new one"
        );
        assert!(!workspace.model().families.is_empty());
        assert!(workspace.settled(), "a request is left waiting");
    }
    assert!(
        screen
            .harness
            .query_all_by_label_contains(REINSTALLED_PROJECT)
            .next()
            .is_some(),
        "the project shows the name the new cut gave it"
    );
}

fn run_scope(
    thread: &str,
) -> workbench_protocol::namespaces::browser::observation::ObservationScope {
    workbench_protocol::namespaces::browser::observation::ObservationScope {
        project: ProjectId::new("proj-1").unwrap(),
        thread: ThreadId::new(thread).unwrap(),
        run: workbench_protocol::ids::RunId::new("run-1").unwrap(),
        incarnation: workbench_protocol::ids::RunId::new("inc-1").unwrap(),
        core_epoch: 1,
        browser_generation: 1,
        page_generation: 1,
    }
}

fn answer_browser(action: &FeatureAction) -> Option<FeatureReply> {
    use workbench_protocol::namespaces::browser::{
        BrowserCommand, BrowserQuery, BrowserReply, BrowserResult,
        observation::{ObservationId, ObservationReply, ObservationResult, ObservationState},
    };
    let subscription = || ObservationId::new(format!("{:032x}", 7)).unwrap();
    match &action.request {
        FeatureRequest::Query(Query::Browser(BrowserQuery::ListAgentRuns { thread, .. })) => {
            Some(FeatureReply::Query(Ok(QueryReply::Browser(
                BrowserReply::AgentObservation(ObservationReply::Runs {
                    scopes: vec![run_scope(thread.as_str())],
                }),
            ))))
        }
        FeatureRequest::Command(Command::Browser(BrowserCommand::SubscribeAgentFrames {
            ..
        })) => Some(FeatureReply::Command(Ok(CommandReply::with_result(
            CommandResult::Browser(BrowserResult::AgentObservation(
                ObservationResult::Subscribed {
                    subscription: subscription(),
                    state: ObservationState::Starting,
                },
            )),
        )))),
        _ => None,
    }
}

// Given: a run the person chose to observe, a Browser tab in front, and a replacement of the cut
//        that began first, with another thread selected during it
// When: the frames run during the replacement (before the band shows and after), the new cut is
//       installed and the core answers the list of runs and the subscription
// Then: nothing, of any kind, is offered during the replacement; after the install the runs are
//       listed and the run is subscribed to exactly once
//       (the list of runs is not answered before the replacement here, so the run cannot be
//       subscribed to during it whatever the gate does: the case where the list was answered
//       first is the test below)
#[test]
fn a_subscription_to_the_chosen_run_waits_for_the_install_and_is_made_once() {
    use workbench_protocol::namespaces::browser::{BrowserCommand, observation::ObservationTarget};
    for elapsed in [BEFORE_BAND, SYNC_VISIBLE_AFTER] {
        let mut screen = open_during_sync(CoreTab::Feature(FeatureId::Browser), elapsed);
        screen
            .shared
            .lock()
            .unwrap()
            .features
            .observe_run(ObservationTarget {
                project: ProjectId::new("proj-1").unwrap(),
                thread: ThreadId::new(SELECTED_THREAD).unwrap(),
                run: workbench_protocol::ids::RunId::new("run-1").unwrap(),
            });
        screen.harness.run_steps(4);
        assert_eq!(
            offered(&screen),
            [],
            "at {elapsed:?}: asked during the replacement"
        );

        super::history_refresh::replace_with_snapshot(&screen, |_| {});
        let asked = serve(&mut screen, &nothing, &answer_browser);
        let subscribes = asked
            .iter()
            .filter(|action| {
                matches!(
                    &action.request,
                    FeatureRequest::Command(Command::Browser(
                        BrowserCommand::SubscribeAgentFrames { .. }
                    ))
                )
            })
            .count();
        assert_eq!(
            subscribes, 1,
            "at {elapsed:?}: the run is subscribed once, after the install"
        );
    }
}

fn subscribes_in(asked: &[FeatureAction]) -> usize {
    use workbench_protocol::namespaces::browser::BrowserCommand;
    asked
        .iter()
        .filter(|action| {
            matches!(
                &action.request,
                FeatureRequest::Command(Command::Browser(
                    BrowserCommand::SubscribeAgentFrames { .. }
                ))
            )
        })
        .count()
}

/// A window with the Browser tab in front whose list of runs was answered, and a run chosen to
/// observe once `elapsed` (if any) of a replacement has passed. What the features asked of the
/// queue since the replacement began is in `offered_while_syncing`; nothing is answered after the
/// choice.
fn browser_with_listed_runs(elapsed: Option<Duration>) -> Screen {
    use workbench_protocol::namespaces::browser::observation::ObservationTarget;
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    shell::focus(
        &mut screen.harness.state_mut().dock,
        CoreTab::Feature(FeatureId::Browser),
    );
    screen.harness.run_steps(4);
    let asked = serve(&mut screen, &nothing, &answer_browser);
    assert_eq!(subscribes_in(&asked), 0, "nothing was chosen yet");
    let thread = screen
        .harness
        .state()
        .selected
        .clone()
        .expect("a thread is selected");
    if let Some(elapsed) = elapsed {
        let start = Instant::now();
        {
            let mut shared = screen.shared.lock().unwrap();
            shared.begin_resync_at(start);
            shared.offered_while_syncing.clear();
        }
        screen.harness.state_mut().clock_at = Some(start + elapsed);
    }
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .observe_run(ObservationTarget {
            project: ProjectId::new("proj-1").unwrap(),
            thread,
            run: workbench_protocol::ids::RunId::new("run-1").unwrap(),
        });
    screen.harness.run_steps(4);
    screen
}

// Given: the runs listed and a run chosen to observe, with the Browser tab in front
// When: nothing is being replaced / a replacement of the cut began before the choice (before the
//       band shows and after), and the new cut is installed
// Then: without a replacement the run is subscribed to at once; during one nothing, of any kind,
//       is offered, and the run is subscribed to exactly once after the install
#[test]
fn a_run_chosen_with_the_runs_listed_is_subscribed_after_the_install_and_not_during_the_replacement()
 {
    let mut control = browser_with_listed_runs(None);
    let asked = serve(&mut control, &nothing, &answer_browser);
    assert_eq!(subscribes_in(&asked), 1, "the control subscribes at once");

    for elapsed in [BEFORE_BAND, SYNC_VISIBLE_AFTER] {
        let mut screen = browser_with_listed_runs(Some(elapsed));
        assert_eq!(
            offered(&screen),
            [],
            "at {elapsed:?}: asked during the replacement"
        );

        super::history_refresh::replace_with_snapshot(&screen, |_| {});
        let asked = serve(&mut screen, &nothing, &answer_browser);
        assert_eq!(
            subscribes_in(&asked),
            1,
            "at {elapsed:?}: subscribed once, after the install"
        );
    }
}
