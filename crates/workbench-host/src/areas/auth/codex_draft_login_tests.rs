//! The service side of a Codex draft login: its cancel, and what it keeps of its guard. The flow
//! is a stand-in that honours the guard; the real one is `commands_suite/codex_draft_sign_in.rs`.
use super::*;
use crate::projection::Projection;
use event_bus::EventBus;
use providers::{ChatResponse, Message, ToolSpec};
use runtime::{AgentInvocationContext, AgentModel, AgentRuntime, Role, RuntimeError};
use std::sync::{Condvar, atomic::AtomicBool, atomic::Ordering};
use tokio::sync::{Notify, mpsc};
use workbench_protocol::events::{Subscribe, SubscriptionScope};
use workbench_protocol::namespaces::{
    auth::{CancelLogin, LoginInputRejection, StartLogin},
    settings::ProviderInput,
};

struct NoModel;

#[async_trait::async_trait]
impl AgentModel for NoModel {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        unreachable!("a login does not call a model")
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "unused".into()
    }
}

type Hook = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Probe {
    fail_begin: AtomicBool,
    begin_held: Mutex<bool>,
    begin_released: Condvar,
    begin_entered: Notify,
    /// Run by the loopback wait, which then answers with a callback.
    on_loopback: Mutex<Option<Hook>>,
}

struct Flow {
    probe: Arc<Probe>,
    guard: Arc<DraftLoginGuard>,
}

impl LoginFlow for Flow {
    fn authorize_url(&self) -> String {
        "https://login.example.invalid/authorize".into()
    }

    fn accepts_input(&self) -> bool {
        false
    }

    fn check_input(&self, _: &str) -> Result<Callback, LoginInputRejection> {
        Err(LoginInputRejection::Malformed)
    }

    fn wait_loopback(&self, _: Arc<AtomicBool>) -> BoxFuture<'_, Result<Callback, LoginFailure>> {
        let hook = self.probe.on_loopback.lock().unwrap().take();
        Box::pin(async move {
            match hook {
                Some(hook) => {
                    hook();
                    Ok(Callback::new("code"))
                }
                None => std::future::pending().await,
            }
        })
    }

    fn complete(&self, _: Callback) -> BoxFuture<'_, Result<Option<u64>, LoginFailure>> {
        Box::pin(async { Err(LoginFailure::Unavailable) })
    }

    fn cancel_requested(&self) -> bool {
        self.guard.is_cancelled()
    }
}

struct Starter(Arc<Probe>);

impl LoginStarter for Starter {
    fn begin(&self, _: LoginMethod, _: &str) -> Result<Arc<dyn LoginFlow>, LoginFailure> {
        Err(LoginFailure::Unavailable)
    }

    fn begin_codex_draft(
        &self,
        _: OperationId,
        target: CodexDraftTarget,
    ) -> Result<Arc<dyn LoginFlow>, LoginFailure> {
        self.0.begin_entered.notify_one();
        let mut held = self.0.begin_held.lock().unwrap();
        while *held {
            held = self.0.begin_released.wait(held).unwrap();
        }
        if self.0.fail_begin.load(Ordering::SeqCst) {
            return Err(LoginFailure::PortBusy);
        }
        Ok(Arc::new(Flow {
            probe: self.0.clone(),
            guard: target.guard,
        }))
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    _projection: Arc<Projection>,
    auth: AuthArea,
    probe: Arc<Probe>,
    tasks: AreaTasks,
    events: mpsc::UnboundedReceiver<AuthEvent>,
}

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bus = Arc::new(EventBus::new(64));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            Arc::new(NoModel),
        );
        let handle = tokio::runtime::Handle::current();
        let projection = Projection::new(runtime, &handle, Default::default());
        let mut subscription = projection
            .subscribe_with_snapshot(&Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .unwrap();
        let (sender, events) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(envelope) = subscription.recv().await {
                if let UiEvent::Auth(event) = envelope.event {
                    let _ = sender.send(event);
                }
            }
        });
        let tasks = AreaTasks::new(handle);
        let probe = Arc::new(Probe::default());
        let auth = AuthArea::with_parts(AuthParts {
            config_dir: dir.path().to_path_buf(),
            startup: Arc::new(config::Config::default()),
            credentials: Arc::new(sandbox::FileCredentialStore::open(dir.path()).unwrap()),
            tasks: tasks.clone(),
            source: projection.source("auth").unwrap(),
            starter: Arc::new(Starter(probe.clone())),
            login_timeout: LOGIN_TIMEOUT,
            claude_sdk: ClaudeSdk::product(dir.path().to_path_buf(), sandbox::SpawnLedger::new()),
        });
        auth.bind_sign_in(
            Arc::default(),
            DraftSignIns::new(tasks.clone(), DRAFT_LIFETIME),
        );
        Self {
            _dir: dir,
            _projection: projection,
            auth,
            probe,
            tasks,
            events,
        }
    }

    fn inner(&self) -> &Inner {
        self.auth.inner.as_ref().unwrap()
    }

    fn submit(&self, command: AuthCommand) -> Result<Submitted, WorkbenchError> {
        self.auth.submit(command, None, HostRestartGate::default())
    }

    /// A Codex draft login of the provider named after `id`.
    fn start(&self, id: &str) -> Result<Submitted, WorkbenchError> {
        let name = format!("codex-{id}");
        self.submit(AuthCommand::StartLogin(StartLogin {
            operation_id: op(id),
            profile: name.clone(),
            draft: Some(Box::new(ProviderInput::Codex {
                name,
                account: "account".into(),
                base_url: String::new(),
                models: vec![],
                default_model: String::new(),
                show_quota: None,
                max_concurrent_requests: None,
                stop_at_quota_used_percent: None,
                stop_below_balance_usd: None,
            })),
        }))
    }

    fn cancel(&self, id: &str) -> Result<Submitted, WorkbenchError> {
        self.submit(AuthCommand::CancelLogin(CancelLogin { login_id: op(id) }))
    }

    async fn settled(&self, id: &str) -> OperationState {
        self.auth
            .wait_operation(&op(id))
            .await
            .unwrap()
            .operation
            .state
    }

    fn guards(&self) -> (usize, usize) {
        let state = lock(&self.inner().state);
        (state.codex_guards.len(), state.starting.len())
    }
}

const CANCELLED: OperationState = OperationState::Cancelled {
    reason: CancelReason::Requested,
};

// Given: a login whose loopback callback arrives just after a cancel settled it / When: the wait
// reads that callback / Then: the cancel is still written, once
#[tokio::test]
async fn a_cancel_that_wins_over_the_loopback_is_recorded_once() {
    let mut f = Fixture::new();
    let auth = f.auth.clone();
    *f.probe.on_loopback.lock().unwrap() = Some(Box::new(move || {
        auth.submit(
            AuthCommand::CancelLogin(CancelLogin {
                login_id: op("login-1"),
            }),
            None,
            HostRestartGate::default(),
        )
        .unwrap();
    }));
    f.start("login-1").unwrap();

    assert_eq!(f.settled("login-1").await, CANCELLED);

    // A second login runs to its session after: every event of the first is in by then.
    f.start("login-2").unwrap();
    let mut completed = 0;
    loop {
        match f.events.recv().await.unwrap() {
            AuthEvent::AuthOperationCompleted { operation }
                if operation.operation.operation_id == op("login-1") =>
            {
                completed += 1;
            }
            AuthEvent::LoginChanged { login_id } if login_id == op("login-2") => break,
            _ => {}
        }
    }
    assert_eq!(completed, 1);
}

// Given: a cancel accepted while the login is being prepared / When: the preparation fails, or
// succeeds / Then: the login ends cancelled either way
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_during_the_preparation_ends_the_login_as_cancelled() {
    for fail_begin in [true, false] {
        let f = Fixture::new();
        f.probe.fail_begin.store(fail_begin, Ordering::SeqCst);
        *f.probe.begin_held.lock().unwrap() = true;
        f.start("login-1").unwrap();
        f.probe.begin_entered.notified().await;

        f.cancel("login-1").unwrap();
        *f.probe.begin_held.lock().unwrap() = false;
        f.probe.begin_released.notify_all();

        assert_eq!(f.settled("login-1").await, CANCELLED, "{fail_begin}");
    }
}

// Given: a login between `starting` and its registration / When: another login registers / Then:
// the guard of the first is kept, and a cancel of it goes through that guard
#[tokio::test]
async fn the_guard_of_a_login_being_registered_is_not_pruned() {
    let f = Fixture::new();
    let guard = Arc::new(DraftLoginGuard::default());
    {
        let mut state = lock(&f.inner().state);
        state.codex_guards.insert(op("early"), guard.clone());
        state.starting.insert(
            op("early"),
            Start {
                profile: "codex-early".into(),
                cancelled: false,
            },
        );
    }

    f.start("later").unwrap();
    assert!(
        lock(&f.inner().state)
            .codex_guards
            .contains_key(&op("early"))
    );

    // The operation is not registered yet, so there is no view to answer with.
    assert!(f.cancel("early").is_err());
    assert!(guard.is_cancelled());
    assert!(lock(&f.inner().state).starting[&op("early")].cancelled);
}

// Given: preparations that keep failing / When: there were more than the table retains / Then:
// the guards stay within what is being started and what is retained
#[tokio::test]
async fn failed_preparations_do_not_pile_up_guards() {
    let f = Fixture::new();
    f.probe.fail_begin.store(true, Ordering::SeqCst);
    for n in 0..MAX_OPERATIONS + 5 {
        let id = format!("login-{n}");
        f.start(&id).unwrap();
        assert!(matches!(
            f.settled(&id).await,
            OperationState::Failed { .. }
        ));
    }
    let (guards, starting) = f.guards();
    assert!(guards <= starting + MAX_OPERATIONS, "{guards} {starting}");
}

// Given: a login that cannot be registered, or whose task cannot start / Then: nothing of it stays
#[tokio::test]
async fn a_login_that_does_not_start_leaves_no_guard() {
    let full = Fixture::new();
    {
        let mut state = lock(&full.inner().state);
        for n in 0..MAX_OPERATIONS {
            let revision = state.operations.next_revision();
            let view = AuthOperationView {
                operation: OperationView {
                    operation_id: op(&format!("running-{n}")),
                    state: OperationState::Pending,
                    revision,
                    result: None,
                },
                kind: AuthOperationKind::Login,
                profile: None,
                message: None,
            };
            state.operations.insert(view, [0; 32]).unwrap();
        }
    }
    assert_eq!(
        full.start("login-1").err().unwrap().code,
        ErrorCode::LimitExceeded
    );
    assert_eq!(full.guards(), (0, 0));

    let stopping = Fixture::new();
    stopping.tasks.request_stop();
    assert_eq!(
        stopping.start("login-1").err().unwrap().code,
        ErrorCode::Draining
    );
    assert_eq!(stopping.guards(), (0, 0));
}
