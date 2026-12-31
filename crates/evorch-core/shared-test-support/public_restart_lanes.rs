//! One lane graph through the public, sealed product. Route the concurrent
//! lead/lane/worker requests by their public tool schemas to independent scripted
//! input-derived mock caches, so scheduler order never selects a response.
use super::{product_exec, public_restart_product as common};
use common::{chat, connect};
use mock_openai::{
    ResponseGate, ScriptedResponse,
    cache_contract::{CacheProtocol, assert_append_only},
};
use product_exec::{
    artifact::ProductArtifact,
    env::IsolatedEnv,
    launch::{KEY_ENV, ProductLaunch},
    observe,
    wire::MockProvider,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;
use workbench_client::{
    WorkbenchClient,
    restart::{
        confirmation::confirm,
        intent::{TargetSelector, plan_restart, request_restart},
        session::RestartAdmin,
    },
};
use workbench_protocol::{
    events::*,
    handshake::LocalSurface,
    ids::RunId,
    namespaces::{
        ExecutionEvent,
        lanes::{LaneReportStatus, LanesEvent, LanesQuery, LanesReply, ListLanes},
        lifecycle::AdminId,
    },
    queries::{PageRequest, Query, QueryReply},
    views::RunPhase,
};

struct Release(ResponseGate);
impl Drop for Release {
    fn drop(&mut self) {
        self.0.release();
    }
}
fn tool(id: &str, name: &str, input: Value) -> ScriptedResponse {
    ScriptedResponse::tool_call(id, "mock-model", 0, id, name, [input.to_string()])
}
fn text(id: &str) -> ScriptedResponse {
    ScriptedResponse::text_stream(id, "mock-model", [id])
}
pub(super) struct Router {
    pub(super) base: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Router {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Router {
    pub(super) async fn start(lead: String, lane: String, worker: String) -> Self {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (lead, lane, worker, client) =
                    (lead.clone(), lane.clone(), worker.clone(), client.clone());
                connections.spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let method = line.split_whitespace().next().unwrap().to_owned();
                    let mut length = 0;
                    loop {
                        line.clear();
                        if stream.read_line(&mut line).await.unwrap() == 0 { return; }
                        if line == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).await.unwrap();
                    let response = if method == "GET" {
                        client.get(format!("{lead}/models")).send().await.unwrap()
                    } else {
                        let request: Value = serde_json::from_slice(&body).unwrap();
                        let has = |name: &str| request["tools"].as_array().unwrap().iter()
                            .any(|t| t["function"]["name"].as_str() == Some(name));
                        let target = if has("lane_open") { lead }
                            else if has("lane_report") { lane } else { worker };
                        client.post(format!("{target}/chat/completions"))
                            .header("Content-Type", "application/json").body(body)
                            .send().await.unwrap()
                    };
                    let status = response.status().as_u16();
                    let content_type = response.headers()["content-type"].to_str().unwrap().to_owned();
                    let body = response.bytes().await.unwrap();
                    let header = format!("HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    // Exec/shutdown may close an already serviced socket.
                    if stream.get_mut().write_all(header.as_bytes()).await.is_ok() {
                        let _ = stream.get_mut().write_all(&body).await;
                    }
                });
                // Reap completed connections without waiting for any gated one.
                while let Some(result) = connections.try_join_next() {
                    result.unwrap();
                }
            }
        });
        Self { base, task }
    }
}
async fn subscribe(client: &WorkbenchClient) -> common::Subscription {
    client
        .subscribe(Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .await
        .unwrap()
}
async fn phases(
    client: &WorkbenchClient,
    events: &mut common::Subscription,
    wanted: BTreeMap<String, RunPhase>,
    include_snapshot: bool,
    diagnose: impl Fn() -> String,
) {
    phases_failing(
        client,
        events,
        wanted,
        include_snapshot,
        diagnose,
        &BTreeSet::new(),
    )
    .await;
}
/// [`phases`] for a graph that holds runs which were cancelled before the stop: those runs are
/// expected to read `Failed` in every snapshot, and no other run may.
async fn phases_failing(
    client: &WorkbenchClient,
    events: &mut common::Subscription,
    wanted: BTreeMap<String, RunPhase>,
    include_snapshot: bool,
    diagnose: impl Fn() -> String,
    failed: &BTreeSet<String>,
) {
    let mut pending: BTreeSet<_> = wanted.keys().cloned().collect();
    if include_snapshot {
        observe_snapshot(events, &wanted, &mut pending, &diagnose, failed);
    }
    while !pending.is_empty() {
        let event = events.next().await.expect("core event stream");
        match event.event {
            UiEvent::Execution(ExecutionEvent::RunChanged { run }) => {
                if let Some(phase) = wanted.get(run.id.as_str()) {
                    assert_ne!(run.phase, RunPhase::Failed, "{run:?}\n{}", diagnose());
                    assert_ne!(run.phase, RunPhase::Cancelled, "{run:?}");
                    if &run.phase == phase {
                        pending.remove(run.id.as_str());
                    }
                }
            }
            UiEvent::Projection(
                workbench_protocol::namespaces::ProjectionEvent::ResyncRequired { .. },
            ) => {
                *events = subscribe(client).await;
                observe_snapshot(events, &wanted, &mut pending, &diagnose, failed);
            }
            _ => {}
        }
    }
}
fn observe_snapshot(
    events: &common::Subscription,
    wanted: &BTreeMap<String, RunPhase>,
    pending: &mut BTreeSet<String>,
    diagnose: &impl Fn() -> String,
    failed: &BTreeSet<String>,
) {
    if let Some(page) = &events.started().initial_page {
        for item in &page.items {
            if let SnapshotItem::Run(run) = item {
                if failed.contains(run.id.as_str()) {
                    assert_eq!(run.phase, RunPhase::Failed, "{run:?}\n{}", diagnose());
                } else {
                    assert_ne!(run.phase, RunPhase::Failed, "{run:?}\n{}", diagnose());
                }
            }
            if let SnapshotItem::Run(run) = item
                && wanted.get(run.id.as_str()) == Some(&run.phase)
            {
                pending.remove(run.id.as_str());
            }
        }
    }
}

const CHILD_CALL: &str = "delegate-child";
const OVERSIZE_MARKER: &str = "oversize-fixture-body:";
#[path = "public_restart_lane_shell.rs"]
pub(super) mod shell;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Exit {
    Planned,
    PlannedOversize,
    Cold,
    ColdInterrupt,
    ColdDeadline,
    PublicInterrupt,
    ColdOversize,
}

impl Exit {
    fn is_cold(self) -> bool {
        !matches!(self, Self::Planned | Self::PlannedOversize)
    }
}

pub fn drive(artifact: &ProductArtifact, with_shell: bool) {
    drive_exit(artifact, with_shell, Exit::Planned, None);
}

pub(super) fn drive_planned_oversize(artifact: &ProductArtifact) {
    drive_exit(artifact, false, Exit::PlannedOversize, None);
}

pub(super) fn drive_cold(artifact: &ProductArtifact, exit: Exit) {
    assert!(exit.is_cold());
    drive_exit(artifact, exit != Exit::ColdOversize, exit, None);
}

/// The lane also holds a background child that the lane cancels before the stop. The graph is
/// stopped by `first`, restored by the successor, and the cancelled child is never run again.
/// The stop captures the lane and its live child without excluding any run.
pub(super) fn drive_cancelled_child(artifact: &ProductArtifact, first: Exit) {
    assert!(matches!(first, Exit::Cold | Exit::Planned));
    drive_exit_with(artifact, false, first, None, true, None);
}

/// [`drive_cancelled_child`], then the restored successor is stopped again by `second`. The
/// second stop captures the restored graph, the cancelled child's endpoint included, as the first
/// did, and the lane, its lead and its live child come back a second time.
pub(super) fn drive_cancelled_child_then_second_stop(
    artifact: &ProductArtifact,
    first: Exit,
    second: Exit,
) {
    assert!(matches!(first, Exit::Cold | Exit::Planned));
    assert!(matches!(second, Exit::Cold | Exit::Planned));
    drive_exit_with(artifact, false, first, None, true, Some(second));
}

type RunParents = BTreeMap<RunId, Option<RunId>>;

fn run_parents(events: &common::Subscription) -> RunParents {
    events
        .started()
        .initial_page
        .as_ref()
        .unwrap()
        .items
        .iter()
        .filter_map(|item| match item {
            SnapshotItem::Run(run) => Some((run.id.clone(), run.parent_run.clone())),
            _ => None,
        })
        .collect()
}

async fn wait_for_lane_graph(
    client: &WorkbenchClient,
    events: &mut common::Subscription,
    root: &RunId,
    lane: &RunId,
    ended: &BTreeSet<RunId>,
) -> (RunId, RunParents) {
    // A snapshot can use the last completed projection while a refresh is in
    // flight. Provider arrivals fence the turns, not publication of RunChanged.
    let mut graph = run_parents(events);
    loop {
        if graph.contains_key(root)
            && graph.contains_key(lane)
            && let Some((child, _)) = graph
                .iter()
                .find(|(id, parent)| parent.as_ref() == Some(lane) && !ended.contains(*id))
        {
            return (child.clone(), graph);
        }
        match events.next().await.expect("core event stream").event {
            UiEvent::Execution(ExecutionEvent::RunChanged { run }) => {
                graph.insert(run.id, run.parent_run);
            }
            UiEvent::Projection(
                workbench_protocol::namespaces::ProjectionEvent::ResyncRequired { .. },
            ) => {
                *events = subscribe(client).await;
                graph = run_parents(events);
            }
            _ => {}
        }
    }
}

/// The only run with a parent while just the lane's first child exists (the lead's run and the
/// lane root are both roots), found as runs are published.
async fn wait_for_lane_child(client: &WorkbenchClient, events: &mut common::Subscription) -> RunId {
    let mut graph = run_parents(events);
    loop {
        if let Some((child, _)) = graph.iter().find(|(_, parent)| parent.is_some()) {
            return child.clone();
        }
        match events.next().await.expect("core event stream").event {
            UiEvent::Execution(ExecutionEvent::RunChanged { run }) => {
                graph.insert(run.id, run.parent_run);
            }
            UiEvent::Projection(
                workbench_protocol::namespaces::ProjectionEvent::ResyncRequired { .. },
            ) => {
                *events = subscribe(client).await;
                graph = run_parents(events);
            }
            _ => {}
        }
    }
}

/// Waits until `run` reads as ended without success (a cancelled run reads `Failed`).
async fn wait_for_failed(client: &WorkbenchClient, events: &mut common::Subscription, run: &RunId) {
    let ended = |phase: &RunPhase| matches!(phase, RunPhase::Failed | RunPhase::Cancelled);
    loop {
        match events.next().await.expect("core event stream").event {
            UiEvent::Execution(ExecutionEvent::RunChanged { run: changed })
                if &changed.id == run && ended(&changed.phase) =>
            {
                return;
            }
            UiEvent::Projection(
                workbench_protocol::namespaces::ProjectionEvent::ResyncRequired { .. },
            ) => {
                *events = subscribe(client).await;
                let page = events.started().initial_page.as_ref();
                if page.is_some_and(|page| {
                    page.items.iter().any(|item| {
                        matches!(item, SnapshotItem::Run(r) if &r.id == run && ended(&r.phase))
                    })
                }) {
                    return;
                }
            }
            _ => {}
        }
    }
}

/// The durable intent of a run the lane cancelled: inactive, stopped by the cancellation.
fn assert_cancelled_intent(env: &IsolatedEnv, run: &RunId) {
    let db = storage::Database::open_read_only(&env.config_dir().join("evorch-events.db")).unwrap();
    let row = db.resume_intent(run.as_str()).unwrap().unwrap();
    let intent: runtime::quiesce::ResumeIntent = serde_json::from_str(&row.payload).unwrap();
    assert!(!intent.active, "{intent:?}");
    assert_eq!(
        intent.stop_reason,
        Some(runtime::quiesce::StopReason::Cancelled),
        "{intent:?}"
    );
}

/// The restart transactions of a config, read without taking part in the core's writes.
fn restart_ids(db_path: &std::path::Path) -> BTreeSet<String> {
    let db =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let mut ids = db
        .prepare("SELECT restart_id FROM restart_transactions")
        .unwrap();
    ids.query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// The one restart transaction the last stop wrote (the ones before it are `known`): every one of
/// `members` is expected by it, and it excluded no run. Returns all ids now known.
fn assert_restart_captured(
    db_path: &std::path::Path,
    known: &BTreeSet<String>,
    members: &[&RunId],
    log: impl Fn() -> String,
) -> BTreeSet<String> {
    let now = restart_ids(db_path);
    let fresh: Vec<&String> = now.difference(known).collect();
    assert_eq!(fresh.len(), 1, "{fresh:?}\n{}", log());
    let id = fresh[0].as_str();
    let db =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let excluded: Vec<(String, String)> = db
        .prepare("SELECT run_id, reason FROM restart_excluded_members WHERE restart_id = ?1")
        .unwrap()
        .query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        excluded.is_empty(),
        "{id} excluded runs: {excluded:?}\n{}",
        log()
    );
    let expected: BTreeSet<String> = db
        .prepare("SELECT run_id FROM restart_expected_members WHERE restart_id = ?1")
        .unwrap()
        .query_map([id], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for member in members {
        assert!(
            expected.contains(member.as_str()),
            "{member} is not expected by {id}: {expected:?}\n{}",
            log()
        );
    }
    now
}

fn check_oversize_diagnostic(log: &str, cold_child: Option<&workbench_protocol::ids::RunId>) {
    let message = if cold_child.is_some() {
        "clean stop proceeding after oversized stream events were rejected"
    } else {
        "planned restart drained storage after oversized stream events were rejected"
    };
    assert!(
        !log.contains(OVERSIZE_MARKER),
        "event body leaked to the log"
    );
    let diagnostics: Vec<_> = log.lines().filter(|line| line.contains(message)).collect();
    assert_eq!(diagnostics.len(), 1, "{log}");
    let line = diagnostics[0];
    assert!(line.contains("rejected=1"), "{line}");
    assert!(
        line.contains("kind=\"Tool\"") && line.contains("subkind=\"ToolStarted\""),
        "{line}"
    );
    if let Some(child) = cold_child {
        assert!(line.contains(&format!("run_id=\"{child}\"")), "{line}");
    } else {
        assert!(
            line.contains("WARN evorch_core::restart_diagnostic:"),
            "{line}"
        );
        for field in ["run_id=", "thread_id=", "call_id="] {
            assert!(!line.contains(field), "{line}");
        }
    }
    let size = |field: &str| {
        line.split_ascii_whitespace()
            .find_map(|word| word.strip_prefix(field))
            .unwrap_or_else(|| panic!("missing {field}: {line}"))
            .parse::<u64>()
            .unwrap()
    };
    assert!(size("actual=") > size("max="), "{line}");
}

type Timings = BTreeMap<&'static str, Vec<f64>>;

pub(super) fn measure(artifact: &ProductArtifact, exit: Exit) {
    let mut measurements = Timings::new();
    for _ in 0..20 {
        drive_exit(artifact, true, exit, Some(&mut measurements));
    }
    for (stage, mut values) in measurements {
        super::public_clean_stop::report_timing(stage, &mut values);
    }
}

fn record_cold_timing(
    env: &IsolatedEnv,
    pid: i32,
    timings: &mut Timings,
    exit_ms: f64,
    ready_ms: f64,
) {
    let log = super::public_clean_stop::core_log(env, pid);
    let stage = |name: &str| -> f64 {
        let field = format!("stage=\"{name}\" elapsed_ms=");
        log.lines()
            .find_map(|line| line.split_once(&field))
            .unwrap_or_else(|| panic!("missing {name} boundary: {log}"))
            .1
            .parse()
            .unwrap()
    };
    let interrupt = stage("interrupt");
    let reap = stage("reap");
    let storage = stage("storage");
    let sealed = stage("sealed");
    for (name, ms) in [
        ("lane_accept_to_interrupt", interrupt),
        ("lane_interrupt_to_reap", reap - interrupt),
        ("lane_reap_to_storage", storage - reap),
        ("lane_storage_to_sealed", sealed - storage),
        ("lane_interrupt_to_sealed", sealed - interrupt),
        ("lane_ingress_plus_exit_tail", (exit_ms - sealed).max(0.0)),
        ("lane_signal_to_waitpid", exit_ms),
        ("lane_successor_to_ready", ready_ms),
    ] {
        timings.entry(name).or_default().push(ms);
    }
}

#[test]
fn cold_unopened_lane_preserves_cache_and_report_close_authority() {
    drive_exit(&ProductArtifact::require(), false, Exit::Cold, None);
}

fn drive_exit(
    artifact: &ProductArtifact,
    with_shell: bool,
    exit: Exit,
    timings: Option<&mut Timings>,
) {
    drive_exit_with(artifact, with_shell, exit, timings, false, None);
}

const CANCELLED_CALL: &str = "delegate-d";
const CANCELLED_PROMPT: &str = "wait to be cancelled by the lane";

fn drive_exit_with(
    artifact: &ProductArtifact,
    with_shell: bool,
    exit: Exit,
    timings: Option<&mut Timings>,
    cancelled: bool,
    second_stop: Option<Exit>,
) {
    assert!(!(cancelled && with_shell));
    let cold = exit.is_cold();
    let oversize = matches!(exit, Exit::ColdOversize | Exit::PlannedOversize);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let env = IsolatedEnv::new();
    std::fs::write(
        env.project_dir().join("child-input.txt"),
        "lane child evidence",
    )
    .unwrap();
    let (gate, arrivals) = ResponseGate::new();
    let (child_notice_gate, child_notice_arrival) = ResponseGate::new();
    let (report_notice_gate, report_notice_arrival) = ResponseGate::new();
    let lead = MockProvider::scripted(vec![
        tool(
            "open",
            "lane_open",
            json!({"brief":{
                "objective":"recover this unopened lane",
                "inputs":[], "deliverables":["result"], "acceptance_criteria":["checked"],
                "constraints":[], "workspace":{}, "report_policy":"attached"
            }}),
        ),
        text("lead-before").with_gate(gate.clone()),
        text("lead-received-report").with_gate(report_notice_gate.clone()),
    ]);
    let mut lane_scripts = vec![tool(
        CHILD_CALL,
        "delegate",
        json!({"target":{"role":"worker"}, "prompt":"run the scripted child tool",
                "background":!with_shell}),
    )];
    if !with_shell {
        lane_scripts.push(text("lane-before").with_gate(gate.clone()));
    }
    lane_scripts.extend([
        // Report from the recovered run without opening its GUI. The trigger
        // is either a restored delegate wait or a background child notice.
        tool("restored-report", "lane_report", json!({
            "status":"ready", "summary":"ready after graph recovery", "artifact_refs":[{"kind":"path","path":"child-input.txt"}]
        })).with_gate(child_notice_gate.clone()),
        text("lane-after-report"),
    ]);
    if with_shell {
        // The awaited result releases the tool call. The child's final reply
        // is a separate relay and can arrive on its own turn.
        lane_scripts.push(text("lane-after-child-reply"));
    }
    // The cancelled child is held in its first request until the lane cancels it; the lane waits
    // at its second request until that child's run is known, so the cancel names it.
    let (cancelled_gate, cancelled_arrival) = ResponseGate::new();
    let (list_gate, list_arrival) = ResponseGate::new();
    let mut rest_of_lane = cancelled.then(|| {
        std::mem::replace(
            &mut lane_scripts,
            vec![
                tool(
                    CANCELLED_CALL,
                    "delegate",
                    json!({"target":{"role":"worker"}, "prompt":CANCELLED_PROMPT,
                            "background":true}),
                ),
                tool("list", "list_agents", json!({})).with_gate(list_gate.clone()),
            ],
        )
    });
    let lane = MockProvider::scripted(lane_scripts);
    let worker = MockProvider::scripted(if with_shell {
        shell::scripts(&env, &gate)
    } else {
        let mut input = json!({"file_path":"child-input.txt"});
        if oversize {
            // Only ToolStarted should be oversized. The unknown argument is
            // rejected by schema validation; its value is not used as a path
            // or returned in the tool error.
            input["oversize_probe"] = json!(format!("{OVERSIZE_MARKER}{}", "x".repeat(300 * 1024)));
        }
        let mut scripts = vec![
            tool("child-read", "read", input).with_gate(gate.clone()),
            text("child-after"),
        ];
        if cancelled {
            scripts.insert(0, text("cancelled-held").with_gate(cancelled_gate.clone()));
        }
        scripts
    });
    let _release = Release(gate.clone());
    let _release_child_notice = Release(child_notice_gate.clone());
    let _release_report_notice = Release(report_notice_gate.clone());
    // The mocks are dropped after these guards, so a failed assertion cannot leave a gated
    // response that the mock's teardown would wait for.
    let _release_cancelled = Release(cancelled_gate.clone());
    let _release_list = Release(list_gate.clone());
    // Providers deliberately refuse HTTP redirects (credential safety), so
    // forward bytes locally instead. Cache accounting remains input-derived
    // and comes from the same mock used by the other public restart scenarios.
    let router = rt.block_on(Router::start(
        lead.base_url(),
        lane.base_url(),
        worker.base_url(),
    ));
    env.write_product_config(&router.base, KEY_ENV);
    if with_shell {
        shell::trust(&env);
    }
    let mut product = ProductLaunch::new(artifact, &env).start().unwrap();
    let ready = product.wait_ready_event().unwrap();
    let pid = product.pid();
    let cancelled_runs = std::cell::RefCell::new(BTreeSet::<RunId>::new());
    let (root, lane_record, child, old_epoch, stop_sent, connections) = rt.block_on(async {
        let desktop = connect(&ready.socket, "lane-desktop", LocalSurface::Desktop).await;
        // Subscribe before starting the runs so this also exercises the live
        // event path when the initial snapshot does not contain the graph.
        let mut events = subscribe(&desktop).await;
        let root = desktop
            .command(chat("open-lane", "start the lane"))
            .await
            .unwrap()
            .run_id
            .unwrap();
        let mut ended = BTreeSet::new();
        if let Some(rest) = rest_of_lane.take() {
            cancelled_arrival.recv().unwrap();
            list_arrival.recv().unwrap();
            let target = wait_for_lane_child(&desktop, &mut events).await;
            let mut script = vec![tool(
                "cancel-d",
                "cancel",
                json!({"run_id": target.to_string()}),
            )];
            script.extend(rest);
            lane.0.enqueue(script);
            list_gate.release();
            wait_for_failed(&desktop, &mut events, &target).await;
            assert_cancelled_intent(&env, &target);
            // The mock's response to the cancelled request goes to a connection that is closed.
            cancelled_gate.release();
            cancelled_runs.borrow_mut().insert(target.clone());
            ended.insert(target);
            // The graph events above were consumed while waiting; a fresh subscription starts
            // from the current snapshot.
            events = subscribe(&desktop).await;
        }
        // Each backend reports arrival after recording its HTTP request. This
        // proves all three runs are inside their provider turn before restart.
        for _ in 0..if with_shell { 2 } else { 3 } {
            arrivals.recv().unwrap();
        }
        if with_shell {
            shell::wait_for_entry(&env, &worker);
        }
        let QueryReply::Lanes(LanesReply::Lanes(list)) = desktop
            .query(Query::Lanes(LanesQuery::ListLanes(ListLanes {
                lead_thread: workbench_protocol::ids::ThreadId::new("restart-thread").unwrap(),
                policy: None,
                detached: false,
                page: PageRequest::default(),
            })))
            .await
            .unwrap()
        else {
            panic!("lane listing")
        };
        assert_eq!(list.items.len(), 1);
        let lane = list.items.into_iter().next().unwrap();
        let lane_run = lane.root_run.as_ref().expect("lane root run");
        let (child, graph) =
            wait_for_lane_graph(&desktop, &mut events, &root, lane_run, &ended).await;
        let cli = connect(&ready.socket, "lane-cli", LocalSurface::Cli).await;
        let admin = RestartAdmin::new(&cli);
        let old_epoch = cli.server_hello().instance_epoch;
        let stop_sent = Instant::now();
        let before = oversize.then(|| {
            assert_eq!(graph.len(), 3, "{graph:?}");
            assert_eq!(graph.get(&root), Some(&None));
            assert_eq!(graph.get(&child), Some(&lane.root_run));
            graph
        });
        if exit == Exit::ColdOversize {
            // Wait for admission before releasing the streams. The child's
            // read runs once and its ToolsApplied safe point precedes the
            // next model request, which must be made by the successor.
            let seal = super::public_clean_stop::stop_on_socket_with(
                &ready.socket,
                "oversize-lane-stop",
                || gate.release(),
            )
            .await;
            return (
                root,
                lane,
                child,
                old_epoch,
                stop_sent,
                ((desktop, cli, events), Some(seal), before),
            );
        }
        if exit == Exit::PublicInterrupt {
            let seal =
                super::public_clean_stop::interrupt_natural_wait(&ready.socket, &cli, &desktop)
                    .await;
            return (
                root,
                lane,
                child,
                old_epoch,
                stop_sent,
                ((desktop, cli, events), Some(Ok(seal)), before),
            );
        }
        if cold {
            assert!(product.process.signal(rustix::process::Signal::TERM));
        } else {
            let binding = plan_restart(
                &admin.targets().await.unwrap(),
                &TargetSelector::Current,
                AdminId::new("lane-restart").unwrap(),
                false,
            )
            .unwrap();
            admin
                .send(request_restart(
                    binding,
                    confirm(false, true, false).unwrap(),
                ))
                .await
                .expect("public restart accepts the unopened lane and its child");
        }
        // The sealed child process exposes no restart phase event/watch. Await
        // existing public status replies until the runtime gate has closed;
        // yielding lets the coordinator advance without elapsed-time assertions.
        let status = loop {
            let status = admin.status().await.unwrap();
            use workbench_protocol::namespaces::lifecycle::RestartPhase;
            match status.status.phase {
                RestartPhase::Requested | RestartPhase::PreparingDrains => {
                    tokio::task::yield_now().await;
                }
                RestartPhase::Running if cold => tokio::task::yield_now().await,
                RestartPhase::ShuttingDown if cold => break status,
                RestartPhase::WaitingSafePoint if !cold => break status,
                _ => panic!("restart left preparation unexpectedly: {status:?}"),
            }
        };
        if !cold {
            for run in [&root, &child]
                .into_iter()
                .chain((!with_shell).then(|| lane.root_run.as_ref().unwrap()))
            {
                assert!(
                    status.status.blockers.iter().any(|b| &b.run == run),
                    "missing held run {run}: {status:?}"
                );
            }
        }
        assert_eq!(cli.server_hello().instance_epoch, old_epoch);
        if with_shell && !cold {
            let jobs = admin.shell_blockers().await.unwrap();
            assert_eq!(
                jobs.blockers.len(),
                1,
                "the live child owns the one shell job"
            );
            assert_eq!(jobs.blockers[0].run, child);
            assert!(!jobs.blockers[0].teardown_confirmed);
        }
        if exit == Exit::ColdInterrupt {
            // The ShuttingDown reply fences the first receipt, so this is
            // another real receipt while both the shell and stream are held.
            assert!(product.process.signal(rustix::process::Signal::INT));
        } else if exit != Exit::ColdDeadline {
            gate.release();
            if with_shell {
                shell::release(&env);
            }
        }
        (
            root,
            lane,
            child,
            old_epoch,
            stop_sent,
            ((desktop, cli, events), None, before),
        )
    });
    let (connections, public_seal, before) = connections;
    let (product, successor) = if cold {
        let exited = super::public_clean_stop::observe_exit(product);
        drop(connections);
        let public_seal = public_seal.map(|result| {
            result.unwrap_or_else(|terminal| {
                panic!(
                    "expected genuine seal, got {terminal:?}\n{}",
                    super::public_clean_stop::core_log(&env, pid)
                )
            })
        });
        let db_path = env.config_dir().join("evorch-events.db");
        if let Some(seal) = &public_seal {
            let db = storage::Database::open_read_only(&db_path).unwrap();
            seal.check_before_boot(&db);
        }
        if oversize {
            check_oversize_diagnostic(&super::public_clean_stop::core_log(&env, pid), Some(&child));
            assert_eq!(
                worker.chat_requests().len(),
                1,
                "no successor request before boot"
            );
        }
        if exit == Exit::PublicInterrupt {
            let db = storage::Database::open_read_only(&db_path).unwrap();
            for id in ["foreign-observation", "late-first-intent"] {
                assert!(
                    db.admin_audit_record(id).unwrap().is_none(),
                    "{id} wrote an audit row"
                );
            }
        }
        if matches!(
            exit,
            Exit::ColdInterrupt | Exit::ColdDeadline | Exit::PublicInterrupt
        ) {
            let log = super::public_clean_stop::core_log(&env, pid);
            let trigger = match exit {
                Exit::ColdInterrupt => "signal",
                Exit::PublicInterrupt => "public_request",
                _ => "deadline",
            };
            assert!(log.contains(&format!("trigger=\"{trigger}\"")), "{log}");
        }
        let (product, ready) = super::public_clean_stop::boot(artifact, &env);
        if oversize {
            let epoch = rt.block_on(async {
                connect(&ready.socket, "oversize-adoption-check", LocalSurface::Cli)
                    .await
                    .server_hello()
                    .instance_epoch
            });
            assert_ne!(epoch, old_epoch);
            let db = storage::Database::open_read_only(&db_path).unwrap();
            public_seal.unwrap().check_adopted(&db, epoch.get());
        }
        if let Some(timings) = timings {
            use product_exec::measure::ms;
            record_cold_timing(
                &env,
                pid,
                timings,
                ms(exited.duration_since(stop_sent)),
                ms(ready.at.duration_since(product.started)),
            );
        }
        assert_ne!(product.pid(), pid);
        if matches!(
            exit,
            Exit::ColdInterrupt | Exit::ColdDeadline | Exit::PublicInterrupt
        ) {
            let db = storage::Database::open_read_only(&env.config_dir().join("evorch-events.db"))
                .unwrap();
            let excluded = db.restart_excluded_run_ids().unwrap();
            let lane_root = lane_record.root_run.as_ref().unwrap();
            for run in [&root, lane_root, &child] {
                assert!(
                    excluded.contains(run.as_str()),
                    "{run}: {excluded:?}\n{}",
                    super::public_clean_stop::core_log(&env, pid)
                );
                let row = db.resume_intent(run.as_str()).unwrap().unwrap();
                let intent: runtime::quiesce::ResumeIntent =
                    serde_json::from_str(&row.payload).unwrap();
                assert!(intent.active);
                assert_eq!(intent.stop_reason, None);
            }
            assert_eq!(lead.chat_requests().len(), 2);
            assert_eq!(lane.chat_requests().len(), 1);
            assert_eq!(worker.chat_requests().len(), 2);
            assert_eq!(
                std::fs::read_to_string(env.project_dir().join("effects")).unwrap(),
                "effect\n"
            );
            gate.release();
            assert!(product.process.signal(rustix::process::Signal::TERM));
            let successor_pid = product.pid();
            super::public_clean_stop::observe_exit(product);
            let log = super::public_clean_stop::core_log(&env, successor_pid);
            assert!(log.contains("cold startup needs attention"), "{log}");
            return;
        }
        (product, ready)
    } else {
        let successor = product
            .wait_ready_event()
            .unwrap_or_else(|e| panic!("successor Ready: {e:?}\n{}", product.process.stderr()));
        if let Some(timings) = timings {
            timings
                .entry("lane_planned_request_to_ready")
                .or_default()
                .push(product_exec::measure::ms(
                    successor.at.duration_since(stop_sent),
                ));
        }
        drop(connections);
        assert_eq!(product.pid(), pid);
        if oversize {
            check_oversize_diagnostic(&super::public_clean_stop::core_log(&env, pid), None);
        }
        (product, successor)
    };
    let mut known = BTreeSet::new();
    if cancelled {
        let lane_root = lane_record.root_run.as_ref().unwrap();
        known = assert_restart_captured(
            &env.config_dir().join("evorch-events.db"),
            &known,
            &[&root, lane_root, &child],
            || super::public_clean_stop::core_log(&env, pid),
        );
    }
    let pid_after = product.pid();
    assert!(observe::same_file(
        std::path::Path::new(&format!("/proc/{pid_after}/exe")),
        &artifact.path,
    ));
    let first_socket = successor.socket.clone();
    rt.block_on(async {
        let diagnose = || {
            format!(
                "provider requests: lead={} lane={} child={}\n{}",
                lead.chat_requests().len(),
                lane.chat_requests().len(),
                worker.chat_requests().len(),
                product.process.stderr()
            )
        };
        let socket = successor.socket;
        let desktop = connect(&socket, "lane-successor", LocalSurface::Desktop).await;
        if cold {
            assert_ne!(desktop.server_hello().instance_epoch, old_epoch);
        } else {
            assert!(desktop.server_hello().instance_epoch > old_epoch);
        }
        let lane_run = lane_record.root_run.as_ref().unwrap();
        let mut reports = if let Some(before) = before {
            let mut events = subscribe(&desktop).await;
            let (_, graph) =
                wait_for_lane_graph(&desktop, &mut events, &root, lane_run, &BTreeSet::new()).await;
            assert_eq!(graph, before);
            Some(events)
        } else {
            None
        };
        // The child completion has reached the original lane and caused its
        // ordinary next turn. The successor is connected before it may report.
        child_notice_arrival.recv().unwrap();
        child_notice_gate.release();
        // The recovered lane reports on its child-completion turn, without any
        // GUI input or PR A's binding/materialization path. Await the actual lead
        // notification turn as well, rather than assuming when outbox delivery runs.
        report_notice_arrival.recv().unwrap();
        if let Some(reports) = &mut reports {
            loop {
                let event = reports.next().await.expect("recovered lane report");
                if matches!(event.event, UiEvent::Lanes(LanesEvent::LaneChanged { lane, .. })
                    if lane.lane_id == lane_record.lane_id
                        && lane.latest_report_status == Some(LaneReportStatus::Ready))
                {
                    break;
                }
            }
        }
        let mut events = subscribe(&desktop).await;
        report_notice_gate.release();
        let failed: BTreeSet<String> = cancelled_runs.borrow().iter().map(ToString::to_string).collect();
        phases_failing(&desktop, &mut events, BTreeMap::from([
            (root.to_string(), RunPhase::WaitingForUser),
            (lane_run.to_string(), RunPhase::WaitingForUser),
            (child.to_string(), RunPhase::Done),
        ]), true, &diagnose, &failed).await;
        if cancelled {
            return;
        }
        let QueryReply::Lanes(LanesReply::LaneClosePreview(preview)) = desktop.query(
            Query::Lanes(LanesQuery::GetLaneClosePreview { lane_id: lane_record.lane_id.clone() })
        ).await.unwrap() else { panic!("close preview") };
        assert_eq!(preview.ready.as_ref().unwrap().summary, "ready after graph recovery");
        if oversize {
            assert_eq!(preview.ready.as_ref().unwrap().report_seq.get(), 1, "lane reported once");
        }
        if !with_shell {
            let (close_gate, close_arrived) = ResponseGate::new();
            let _release_close = Release(close_gate.clone());
            lead.0.enqueue([
                tool("restored-close", "lane_close", json!({
                    "lane_id":lane_record.lane_id, "ready_seq":preview.ready.unwrap().report_seq.get(),
                    "expected_management_revision":preview.management_revision.get(),
                    "expected_request_revision":preview.request_revision.get(), "note":"checked after recovery"
                })),
                text("lead-closed").with_gate(close_gate.clone()), text("lead-close-notice"),
            ]);
            events = subscribe(&desktop).await;
            assert_eq!(desktop.command(chat("close", "close the recovered lane")).await.unwrap().run_id.as_ref(), Some(&root));
            close_arrived.recv().unwrap();
            close_gate.release();
            phases(&desktop, &mut events, BTreeMap::from([(root.to_string(), RunPhase::WaitingForUser)]), false, diagnose).await;
        }
        let QueryReply::Lanes(LanesReply::Lane(detail)) = desktop.query(
            Query::Lanes(LanesQuery::GetLane { lane_id: lane_record.lane_id.clone() })
        ).await.unwrap() else { panic!("lane detail") };
        assert_eq!(detail.summary.current_close.is_some(), !with_shell, "{detail:?}");
        assert_eq!(detail.summary.root_run.as_ref(), Some(lane_run));
        assert_eq!(detail.summary.generation, lane_record.generation, "no ordinary lane re-launch");
    });
    if cancelled {
        let mut product = product;
        if let Some(second_exit) = second_stop {
            // The restored lane is idle (its report reached the lead). The second stop must
            // capture the restored graph, the cancelled child's endpoint included, as the first did.
            let db_path = env.config_dir().join("evorch-events.db");
            let lane_run = lane_record.root_run.clone().unwrap();
            let failed: BTreeSet<String> = cancelled_runs
                .borrow()
                .iter()
                .map(ToString::to_string)
                .collect();
            let first_successor = product.pid();
            let (second, socket) = if second_exit == Exit::Cold {
                assert!(product.process.signal(rustix::process::Signal::TERM));
                super::public_clean_stop::observe_exit(product);
                let (second, ready) = super::public_clean_stop::boot(artifact, &env);
                assert_ne!(second.pid(), first_successor);
                (second, ready.socket)
            } else {
                // The public restart of a restored graph is admitted and handed off in place.
                let admitted = rt.block_on(async {
                    let cli = connect(&first_socket, "lane-second-cli", LocalSurface::Cli).await;
                    let admin = RestartAdmin::new(&cli);
                    let binding = plan_restart(
                        &admin.targets().await.unwrap(),
                        &TargetSelector::Current,
                        AdminId::new("lane-second-restart").unwrap(),
                        false,
                    )
                    .unwrap();
                    admin
                        .send(request_restart(
                            binding,
                            confirm(false, true, false).unwrap(),
                        ))
                        .await
                        .map(|_| cli.server_hello().instance_epoch)
                });
                let old_epoch = admitted.unwrap_or_else(|e| {
                    panic!(
                        "public restart accepts the restored lane graph: {e:?}\n{}",
                        super::public_clean_stop::core_log(&env, first_successor)
                    )
                });
                let ready = product.wait_ready_event().unwrap_or_else(|e| {
                    panic!(
                        "second successor Ready: {e:?}\n{}",
                        product.process.stderr()
                    )
                });
                assert_eq!(product.pid(), first_successor);
                rt.block_on(async {
                    let epoch = connect(&ready.socket, "lane-second-epoch", LocalSurface::Cli)
                        .await
                        .server_hello()
                        .instance_epoch;
                    assert!(epoch > old_epoch);
                });
                (product, ready.socket)
            };
            assert_restart_captured(&db_path, &known, &[&root, &lane_run, &child], || {
                super::public_clean_stop::core_log(&env, first_successor)
            });
            rt.block_on(async {
                let desktop =
                    connect(&socket, "lane-second-successor", LocalSurface::Desktop).await;
                let mut events = subscribe(&desktop).await;
                let diagnose = || second.process.stderr();
                phases_failing(
                    &desktop,
                    &mut events,
                    BTreeMap::from([
                        (root.to_string(), RunPhase::WaitingForUser),
                        (lane_run.to_string(), RunPhase::WaitingForUser),
                        (child.to_string(), RunPhase::Done),
                    ]),
                    true,
                    diagnose,
                    &failed,
                )
                .await;
            });
            product = second;
        }
        let worker_requests = worker.chat_requests();
        let (cancelled_requests, survivors): (Vec<_>, Vec<_>) = worker_requests
            .iter()
            .partition(|request| request.body.to_string().contains(CANCELLED_PROMPT));
        assert_eq!(
            cancelled_requests.len(),
            1,
            "the cancelled child was never asked again"
        );
        assert_eq!(survivors.len(), 2, "no replay of the captured child turn");
        for requests in [lead.chat_requests(), lane.chat_requests()] {
            for pair in requests.windows(2) {
                assert_append_only(CacheProtocol::OpenAi, &pair[0].body, &pair[1].body).unwrap();
            }
        }
        for pair in survivors.windows(2) {
            assert_append_only(CacheProtocol::OpenAi, &pair[0].body, &pair[1].body).unwrap();
        }
        let (report, footprint) = product.stop();
        assert!(report.success(), "{:?} {}", report.status, report.stderr);
        assert!(report.orphans.is_empty());
        drop(env);
        assert!(footprint.remains().is_empty());
        return;
    }
    for (provider, minimum) in [
        (&lead, if with_shell { 3 } else { 4 }),
        (&lane, if with_shell { 3 } else { 4 }),
        (&worker, if with_shell { 3 } else { 2 }),
    ] {
        let requests = provider.chat_requests();
        assert!(requests.len() >= minimum, "{:?}", requests.len());
        for pair in requests.windows(2) {
            assert_append_only(CacheProtocol::OpenAi, &pair[0].body, &pair[1].body).unwrap();
        }
    }
    assert_eq!(
        worker.chat_requests().len(),
        if with_shell { 3 } else { 2 },
        "no replay of the captured child turn"
    );
    let config = core_instance::ConfigIdentity::new(&env.config_dir()).unwrap();
    assert!(
        !core_instance::LaunchGuard::acquire(&config)
            .unwrap()
            .lifetime_available()
            .unwrap()
    );
    assert!(!observe::descendants(pid).iter().any(|p| {
        p.exe
            .as_deref()
            .is_some_and(|exe| observe::same_file(exe, &artifact.path))
    }));
    let (report, footprint) = product.stop();
    assert!(report.success(), "{:?} {}", report.status, report.stderr);
    assert!(report.orphans.is_empty());
    if with_shell {
        shell::assert_delivery(
            &env,
            old_epoch.get(),
            [&lead, &lane, &worker],
            [
                root.as_str(),
                lane_record.root_run.as_ref().unwrap().as_str(),
                child.as_str(),
            ],
        );
    }
    drop(env);
    assert!(footprint.remains().is_empty());
}
