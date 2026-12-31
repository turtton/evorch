//! Doubles for the cloud route: a resolver that answers from a value, and a dispatch that
//! keeps the order of the pool (journal, then send) without an environment.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use cloud::EnvironmentId;
use remote_exec::protocol::WireResult;
use remote_exec::session::recovery::{InterruptionId, ThreadEnvironment};
use remote_exec::session::{
    CallLease, CloudTarget, DispatchEntry, DispatchJournal, EnvironmentHandle, Incarnation,
    LeaseError, LeaseErrorKind, NotSent, RemoteCall, RemoteExecutionResolver, RemoteOutcome,
    Resolution, ResolveError, ResolveRequest, SessionKey,
};
use tokio::sync::Notify;

use super::route::Dispatch;
use super::{CloudExecution, RecoveryEnvironmentSource};
use crate::AgentRuntime;

/// The environment id of every journal row a [`ScriptedDispatch`] writes.
pub const ENVIRONMENT: &str = "env-scripted";

/// Where runs execute, as the test says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixedResolver {
    Cloud,
    Local,
    Fails,
}

/// Never used: the scripted dispatch takes no lease.
struct Unleased;

#[async_trait]
impl EnvironmentHandle for Unleased {
    async fn lease(&self) -> Result<Box<dyn CallLease>, LeaseError> {
        Err(LeaseError {
            kind: LeaseErrorKind::NotReady,
            detail: "the scripted environment has no lease".into(),
        })
    }
}

#[async_trait]
impl RemoteExecutionResolver for FixedResolver {
    async fn resolve(&self, _: &ResolveRequest) -> Result<Resolution, ResolveError> {
        match self {
            Self::Cloud => Ok(Resolution::Cloud(CloudTarget(Arc::new(Unleased)))),
            Self::Local => Ok(Resolution::Local),
            Self::Fails => Err(ResolveError {
                detail: "the binding is unreadable".into(),
            }),
        }
    }
}

/// Where a call stops for good, as a core that dies there would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    BeforeJournal,
    AfterCommit,
    AfterSend,
}

/// One call given to the dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub call_id: String,
    pub tool: String,
    pub interruption: String,
}

type Reply = dyn Fn(&RemoteCall) -> RemoteOutcome + Send + Sync;

pub struct ScriptedDispatch {
    reply: Box<Reply>,
    stop: Mutex<Option<(String, Stop)>>,
    stopped: Notify,
    attempts: Mutex<Vec<Attempt>>,
    sent: Mutex<Vec<Attempt>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ScriptedDispatch {
    pub fn new(reply: impl Fn(&RemoteCall) -> RemoteOutcome + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            reply: Box::new(reply),
            stop: Mutex::new(None),
            stopped: Notify::new(),
            attempts: Mutex::new(Vec::new()),
            sent: Mutex::new(Vec::new()),
        })
    }

    /// A settled result of a tool that succeeded.
    #[must_use]
    pub fn completed(content: impl Into<String>) -> RemoteOutcome {
        RemoteOutcome::Completed {
            result: WireResult {
                content: content.into(),
                is_error: false,
                images: Vec::new(),
                detail: None,
                whole_text: None,
            },
            settled: true,
            recovered: false,
        }
    }

    /// The call with this id never gets past `stop`.
    pub fn stop_at(&self, call_id: &str, stop: Stop) {
        *lock(&self.stop) = Some((call_id.to_owned(), stop));
    }

    /// Resolves once a call has reached its stop.
    pub async fn stopped(&self) {
        self.stopped.notified().await;
    }

    /// Every call that reached the dispatch, sent or not.
    #[must_use]
    pub fn attempts(&self) -> Vec<Attempt> {
        lock(&self.attempts).clone()
    }

    /// The calls the journal allowed to be written.
    #[must_use]
    pub fn sent(&self) -> Vec<Attempt> {
        lock(&self.sent).clone()
    }

    async fn reach(&self, call_id: &str, stop: Stop) {
        let here = lock(&self.stop)
            .as_ref()
            .is_some_and(|(id, at)| id == call_id && *at == stop);
        if here {
            self.stopped.notify_one();
            std::future::pending::<()>().await;
        }
    }
}

#[async_trait]
impl Dispatch for Arc<ScriptedDispatch> {
    async fn dispatch(
        &self,
        _: &CloudTarget,
        call: RemoteCall,
        interruption: &InterruptionId,
        journal: Arc<dyn DispatchJournal>,
    ) -> RemoteOutcome {
        let attempt = Attempt {
            call_id: call.call_id.clone(),
            tool: call.tool.clone(),
            interruption: interruption.as_str().to_owned(),
        };
        lock(&self.attempts).push(attempt.clone());
        self.reach(&call.call_id, Stop::BeforeJournal).await;
        let entry = DispatchEntry {
            record_id: uuid::Uuid::new_v4().to_string(),
            key: SessionKey {
                env: EnvironmentId::new(ENVIRONMENT),
                incarnation: Incarnation(1),
            },
            run_id: call.run_id.clone(),
            call_id: call.call_id.clone(),
            parent_call_id: call.parent_call_id.clone(),
            tool: call.tool.clone(),
        };
        if let Err(error) = journal.record(&entry).await {
            return RemoteOutcome::NotSent(NotSent::Journal(error));
        }
        self.reach(&call.call_id, Stop::AfterCommit).await;
        lock(&self.sent).push(attempt);
        self.reach(&call.call_id, Stop::AfterSend).await;
        (self.reply)(&call)
    }
}

/// Install a scripted cloud environment on `runtime`. `false` if one is installed.
pub fn install(
    runtime: &AgentRuntime,
    resolver: FixedResolver,
    dispatch: Arc<ScriptedDispatch>,
) -> bool {
    runtime.install_cloud_execution(CloudExecution::with_dispatch(
        Arc::new(resolver),
        Arc::new(dispatch),
    ))
}

/// The environments every thread has, as the test says; `None` for unknown.
pub struct FixedEnvironments(Mutex<Option<Vec<ThreadEnvironment>>>);

impl FixedEnvironments {
    #[must_use]
    pub fn new(environments: Option<Vec<ThreadEnvironment>>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(environments)))
    }
}

impl RecoveryEnvironmentSource for FixedEnvironments {
    fn environments(&self, _: &str, _: &str) -> Option<Vec<ThreadEnvironment>> {
        lock(&self.0).clone()
    }
}

/// [`install`], with the environments a restore is told of.
pub fn install_with_environments(
    runtime: &AgentRuntime,
    resolver: FixedResolver,
    dispatch: Arc<ScriptedDispatch>,
    environments: Arc<FixedEnvironments>,
) -> bool {
    runtime.install_cloud_execution(
        CloudExecution::with_dispatch(Arc::new(resolver), Arc::new(dispatch))
            .with_recovery_environments(environments),
    )
}
