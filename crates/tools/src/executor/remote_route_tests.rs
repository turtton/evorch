//! Which calls a [`RemoteRoute`] takes from the executor, and their approval.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use event_bus::{Event, EventBus, EventKind, EventReceiver, ToolEvent};
use sandbox::approval::ApprovalGate;
use sandbox::{ApprovalMode, ApprovalPolicy, PolicyDecision};
use serde_json::{Value, json};

use crate::error::ToolError;
use crate::origin::ContentOrigin;
use crate::remote_route::{RemoteResult, RemoteRoute, Route};
use crate::result::ToolResult;
use crate::tool::{Permissions, Tool};
use crate::{ToolExecutionContext, ToolExecutor};

type Reply = dyn Fn() -> Result<RemoteResult, ToolError> + Send + Sync;

/// Sends `read` and `shell` away, refuses them from a child call, and refuses `probe`.
pub(super) struct FakeRoute {
    reply: Box<Reply>,
    dispatched: Mutex<Vec<(String, String, Value)>>,
}

impl FakeRoute {
    pub(super) fn new(
        reply: impl Fn() -> Result<RemoteResult, ToolError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            reply: Box::new(reply),
            dispatched: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn dispatched(&self) -> Vec<(String, String, Value)> {
        self.dispatched.lock().unwrap().clone()
    }
}

#[async_trait]
impl RemoteRoute for FakeRoute {
    fn route(&self, tool: &str, _: &Permissions, child: bool) -> Route {
        match tool {
            "read" | "shell" if child => {
                Route::Refused(format!("tools.{tool} cannot be called from run_js"))
            }
            "read" | "shell" => Route::Remote,
            "probe" => Route::Refused("tools.probe cannot run in this run".into()),
            _ => Route::Core,
        }
    }

    async fn call(
        &self,
        _: &ToolExecutionContext,
        tool: &str,
        call_id: &str,
        args: Value,
    ) -> Result<RemoteResult, ToolError> {
        self.dispatched
            .lock()
            .unwrap()
            .push((tool.into(), call_id.into(), args));
        (self.reply)()
    }
}

/// A local tool that counts how often the core runs it.
struct Local {
    name: &'static str,
    permissions: Permissions,
    runs: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for Local {
    fn name(&self) -> &str {
        self.name
    }
    fn schema(&self) -> Value {
        json!({"type": "object"})
    }
    fn permissions(&self) -> Permissions {
        self.permissions
    }
    async fn execute(&self, _: Value) -> Result<ToolResult, ToolError> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::success("local"))
    }
}

struct Fixture {
    executor: ToolExecutor,
    bus: Arc<EventBus>,
    events: EventReceiver,
    local_runs: Arc<AtomicUsize>,
    route: Arc<FakeRoute>,
    workspace: tempfile::TempDir,
}

fn fixture(result: ToolResult) -> Fixture {
    let bus = Arc::new(EventBus::new(64));
    let events = bus.subscribe();
    let local_runs = Arc::new(AtomicUsize::new(0));
    let mut executor = ToolExecutor::new(Arc::clone(&bus));
    for (name, permissions) in [
        ("read", Permissions::read_only()),
        ("shell", Permissions::process()),
        ("probe", Permissions::read_only()),
        ("plain", Permissions::read_only()),
    ] {
        executor
            .register(Arc::new(Local {
                name,
                permissions,
                runs: Arc::clone(&local_runs),
            }))
            .unwrap();
    }
    let workspace = tempfile::tempdir().unwrap();
    executor.set_default_cwd(workspace.path().to_owned());
    let route = FakeRoute::new(move || {
        Ok(RemoteResult {
            result: result.clone(),
            omission_note: None,
        })
    });
    Fixture {
        executor: executor.with_remote_route(route.clone()),
        bus,
        events,
        local_runs,
        route,
        workspace,
    }
}

fn context() -> ToolExecutionContext {
    ToolExecutionContext {
        run_id: "run-route".into(),
        ..Default::default()
    }
}

/// The names of the tool events published so far; every one is already on the bus.
fn published(events: &mut EventReceiver) -> Vec<&'static str> {
    events
        .drain_pending_snapshot()
        .iter()
        .map(|Event { kind, .. }| match kind {
            EventKind::Tool(ToolEvent::ToolStarted { .. }) => "started",
            EventKind::Tool(ToolEvent::ToolCompleted { .. }) => "completed",
            EventKind::Tool(ToolEvent::ExecutionDenied { .. }) => "denied",
            _ => "other",
        })
        .collect()
}

#[tokio::test]
async fn a_remote_call_is_sent_once_without_local_paths() {
    let mut fixture = fixture(ToolResult::success("remote text"));

    let result = fixture
        .executor
        .execute(&context(), "read", "c1", json!({"path": "src/lib.rs"}))
        .await
        .unwrap();

    assert_eq!(result.content, "remote text");
    assert_eq!(result.origin, ContentOrigin::RepositoryUntrusted);
    assert_eq!(fixture.local_runs.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture.route.dispatched(),
        [("read".into(), "c1".into(), json!({"path": "src/lib.rs"}))]
    );
    assert_eq!(published(&mut fixture.events), ["started", "completed"]);
}

#[tokio::test]
async fn a_prepared_remote_call_keeps_the_path_the_model_gave() {
    let fixture = fixture(ToolResult::success("remote text"));
    let executor = Arc::new(fixture.executor);
    // A path outside the local workspace: nothing here may judge it.
    let outside = fixture.workspace.path().parent().unwrap().join("elsewhere");
    let args = json!({"path": outside});

    let call = executor
        .validate_call(context(), "read".into(), "c1".into(), args.clone())
        .unwrap();
    assert_eq!(call.action(), sandbox::Action::Proceed);
    call.authorize().await.unwrap().execute().await.unwrap();

    assert_eq!(
        fixture.route.dispatched(),
        [("read".into(), "c1".into(), args)]
    );
    assert_eq!(fixture.local_runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_refused_call_runs_nowhere_and_names_the_tool() {
    let mut fixture = fixture(ToolResult::success("unused"));

    let error = fixture
        .executor
        .execute(&context(), "probe", "c1", json!({}))
        .await
        .unwrap_err();

    assert!(matches!(
        &error,
        ToolError::ExecutionDenied { tool_name, reason, .. }
            if tool_name == "probe" && reason == "tools.probe cannot run in this run"
    ));
    assert_eq!(
        published(&mut fixture.events),
        ["started", "denied", "completed"]
    );
    let prepared = Arc::new(fixture.executor)
        .validate_call(context(), "probe".into(), "c2".into(), json!({}))
        .map(|_| ())
        .unwrap_err();
    assert_eq!(prepared.to_string(), error.to_string());
    assert_eq!(fixture.local_runs.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.route.dispatched(), []);
}

#[tokio::test]
async fn a_child_call_is_reported_to_the_route_as_one() {
    let fixture = fixture(ToolResult::success("unused"));
    let child = ToolExecutionContext {
        parent_call_id: Some("parent".into()),
        ..context()
    };

    let error = fixture
        .executor
        .execute(&child, "read", "c1", json!({}))
        .await
        .unwrap_err();

    assert!(error.to_string().contains("tools.read cannot be called"));
    assert_eq!(fixture.local_runs.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.route.dispatched(), []);
}

#[tokio::test]
async fn a_core_call_stays_local() {
    let fixture = fixture(ToolResult::success("unused"));

    let result = fixture
        .executor
        .execute(&context(), "plain", "c1", json!({}))
        .await
        .unwrap();

    assert_eq!(result.content, "local");
    assert_eq!(fixture.local_runs.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.route.dispatched(), []);
}

fn asking(executor: &mut ToolExecutor, mode: ApprovalMode, decision: PolicyDecision) {
    executor.set_policy(ApprovalPolicy::standard(mode).with_override("shell", decision));
}

#[tokio::test]
async fn a_remote_call_the_policy_would_ask_about_proceeds_without_asking() {
    for mode in [ApprovalMode::OnRequest, ApprovalMode::OnFailure] {
        // A failed result: AskOnFailure must not turn it into a second dispatch.
        let mut fixture = fixture(ToolResult::error("remote failure"));
        asking(&mut fixture.executor, mode, PolicyDecision::Ask);
        let gate = ApprovalGate::new(Arc::clone(&fixture.bus), Duration::from_secs(3600));
        fixture.executor.set_approval_gate(gate);
        let executor = Arc::new(fixture.executor);

        let direct = executor
            .execute(&context(), "shell", "c1", json!({}))
            .await
            .unwrap();
        let prepared = executor
            .validate_call(context(), "shell".into(), "c2".into(), json!({}))
            .unwrap();
        assert_eq!(prepared.action(), sandbox::Action::Proceed);
        let prepared = prepared.authorize().await.unwrap().execute().await.unwrap();

        assert!(direct.is_error && prepared.is_error);
        assert_eq!(fixture.route.dispatched().len(), 2, "{mode:?}");
        assert_eq!(
            published(&mut fixture.events),
            ["started", "completed", "started", "completed"],
            "{mode:?}: no approval was requested"
        );
        assert_eq!(fixture.local_runs.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn a_remote_call_the_policy_denies_runs_nowhere() {
    for (mode, decision) in [
        (ApprovalMode::OnRequest, PolicyDecision::Deny),
        (ApprovalMode::OnFailure, PolicyDecision::Deny),
        (ApprovalMode::Never, PolicyDecision::Ask),
    ] {
        let mut fixture = fixture(ToolResult::success("unused"));
        asking(&mut fixture.executor, mode, decision);
        let executor = Arc::new(fixture.executor);

        let direct = executor
            .execute(&context(), "shell", "c1", json!({}))
            .await
            .unwrap_err();
        let prepared = executor
            .validate_call(context(), "shell".into(), "c2".into(), json!({}))
            .unwrap();
        assert_eq!(prepared.action(), sandbox::Action::Deny);
        let prepared = prepared.authorize().await.map(|_| ()).unwrap_err();

        assert!(matches!(direct, ToolError::ExecutionDenied { .. }));
        assert!(matches!(prepared, ToolError::ExecutionDenied { .. }));
        assert_eq!(fixture.route.dispatched(), []);
        assert_eq!(fixture.local_runs.load(Ordering::SeqCst), 0);
    }
}
