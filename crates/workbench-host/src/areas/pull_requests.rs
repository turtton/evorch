//! Host service of the `pull_requests` area (PR 15): the pull request a thread
//! tracks, as every client sees it, and the operations that change it.
//!
//! The pull request service of the runtime stays the only writer. This area
//! never runs `gh`, never opens the database for writing and never decides
//! whether an automatic notice may be sent: it translates the protocol into the
//! service's calls, keeps the table of operations (so a repeated request is
//! answered from it instead of running twice, and a client that lost the answer
//! reads the outcome later) and turns what the service published on the bus
//! into events of the namespace.
//!
//! Handlers never wait. A command becomes an operation that runs as a counted
//! area task and keeps the restart permit it was accepted with until its outcome
//! is settled. The link, the unlink and every policy change quote revisions
//! that the service compares inside its writer, so two clients that read the
//! same revision end as one success and one `stale_revision`.
//!
//! A failure after the effect may have been written (storage) settles as
//! `outcome_unknown`; an operation whose task was cut off (a panic, the stop of
//! the host) settles the same way and is never reported as a success.
//!
//! The one notification of an automatic fix stop at its limit is claimed here,
//! through the storage writer's compare-and-set, before the event is published:
//! several clients, and several cores on one database, tell the person once.
//!
//! Takes from the handles: `runtime` and its pull request service (looked up
//! when used, since the service starts after the areas), `storage` for the
//! claim, `bus`, `tasks` and the `pull_requests` event source.
use super::settings::operations::{Lookup, Operations, Tracked, digest_of};
use super::{AreaHandles, ProjectionSource};
use crate::bootstrap::BootstrapError;
use crate::bootstrap::restart::HostCommandPermit;
use event_bus::{EventKind, PullRequestChangedField, PullRequestEvent, RecvError};
use runtime::AgentRuntime;
use runtime::pull_requests::{PullRequestError, PullRequestService};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use storage::pull_request_auto_fix::{PR_AUTO_FIX_LIMIT, PrAutoFixRejection};
use storage::pull_requests as stored;
use workbench_protocol::{
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    events::UiEvent,
    ids::{OperationId, RunId, ThreadId},
    namespaces::pull_requests::{
        AUTO_FIX_LIMIT, AutoFixView, CandidateState, CandidateView, CheckView, ChecksVerdict,
        DiffTotalsView, FactsView, FetchFailureView, HeadAttribution, LinkDetail, LinkOrigin,
        LinkSource, LinkSummary, LinkView, MAX_LINKS, MAX_MESSAGE_BYTES, MAX_OPERATIONS,
        NoticeMode, NoticePhase, NoticeView, PullRequestChange, PullRequestOperationView,
        PullRequestRef, PullRequestState, PullRequestsCommand, PullRequestsEvent, ReviewDecision,
        SnapshotView, ThreadPullRequest,
    },
    operation::{OperationState, OperationView},
    wire::{Revision, Sequence, UnixMillis},
};

impl Tracked for PullRequestOperationView {
    fn operation(&self) -> &OperationView {
        &self.operation
    }

    fn operation_mut(&mut self) -> &mut OperationView {
        &mut self.operation
    }
}

/// The `pull_requests` service, reached from `ingress/namespaces/pull_requests.rs`
/// as `self.areas.pull_requests`. Without handles (the unwired form) every
/// operation is refused.
#[derive(Default, Clone)]
pub struct PullRequestsArea {
    inner: Option<Arc<Inner>>,
}

struct Inner {
    runtime: AgentRuntime,
    tasks: super::AreaTasks,
    source: ProjectionSource,
    operations: Mutex<Operations<PullRequestOperationView>>,
    /// Taken after `operations` when both are held.
    seen: Mutex<Seen>,
}

/// How many accepted requests the area remembers for the life of the core.
const MAX_SEEN: usize = 8192;

/// The id and request digest of every accepted command, kept for as long as the
/// core runs and never evicted: a request sent again after its operation left
/// the table is answered as an unknown outcome and never runs a second time, and
/// the same id with another request is still a conflict. When the memory is full
/// a new id is refused before it is accepted (`LimitExceeded`), while an id that
/// is already known is still answered.
#[derive(Default)]
struct Seen {
    digests: HashMap<OperationId, [u8; 32]>,
}

impl Seen {
    fn lookup(&self, id: &OperationId, digest: &[u8; 32]) -> Lookup<()> {
        match self.digests.get(id) {
            None => Lookup::New,
            Some(known) if known == digest => Lookup::Same(()),
            Some(_) => Lookup::Conflict,
        }
    }

    fn is_full(&self) -> bool {
        self.digests.len() >= MAX_SEEN
    }

    fn remember(&mut self, id: &OperationId, digest: [u8; 32]) {
        self.digests.insert(id.clone(), digest);
    }

    fn forget(&mut self, id: &OperationId) {
        self.digests.remove(id);
    }
}

/// How an accepted command stands.
pub struct Submitted {
    pub view: PullRequestOperationView,
    /// The same operation id and request were accepted before.
    pub already_applied: bool,
}

/// What a finished operation leaves for the client to quote next.
#[derive(Default)]
struct Done {
    lifecycle_revision: Option<u64>,
    policy_revision: Option<u64>,
    notice_id: Option<String>,
}

struct Failure {
    code: ErrorCode,
    message: String,
    /// The effect may have been written.
    unknown: bool,
}

fn error(code: ErrorCode, message: &str, retry: RetryAdvice) -> WorkbenchError {
    WorkbenchError::new(code, message, retry)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A bounded sentence without anything that looks like a credential.
fn sanitize(text: &str) -> String {
    let redacted = secret_guard::SecretRedactor::from_env().redact(text).text;
    let mut end = redacted.len().min(MAX_MESSAGE_BYTES);
    while !redacted.is_char_boundary(end) {
        end -= 1;
    }
    redacted[..end].replace(char::is_control, " ")
}

fn failure(code: ErrorCode, message: &str) -> Failure {
    Failure {
        code,
        message: message.to_owned(),
        unknown: false,
    }
}

impl From<PullRequestError> for Failure {
    fn from(error: PullRequestError) -> Self {
        use PullRequestError as E;
        match error {
            E::ProducerStopped => failure(ErrorCode::Draining, "the core is stopping"),
            E::Disabled => failure(
                ErrorCode::UnsupportedCapability,
                "pull request tracking is disabled",
            ),
            E::Ineligible => failure(
                ErrorCode::Conflict,
                "the pull request head or checks are not eligible",
            ),
            E::Locator(error) => Self {
                code: ErrorCode::InvalidRequest,
                message: sanitize(&error.to_string()),
                unknown: false,
            },
            E::StaleRevision => failure(
                ErrorCode::StaleRevision,
                "the thread's pull request changed since it was read; read it again",
            ),
            E::NotLinked => failure(ErrorCode::NotFound, "the thread has no pull request link"),
            E::CandidateNotFound => failure(ErrorCode::NotFound, "unknown pull request candidate"),
            E::Deleted => failure(ErrorCode::NotFound, "the thread was deleted"),
            E::Rejected(rejection) => Self {
                code: ErrorCode::Conflict,
                message: sanitize(&rejection.to_string()),
                unknown: false,
            },
            E::Storage(storage::StorageError::PrAutoFix(rejection)) => match rejection {
                PrAutoFixRejection::StaleLink | PrAutoFixRejection::StaleBudget => failure(
                    ErrorCode::StaleRevision,
                    "the automatic fix policy changed since it was read; read it again",
                ),
                PrAutoFixRejection::NotLinked => {
                    failure(ErrorCode::NotFound, "the thread has no pull request link")
                }
                other => Self {
                    code: ErrorCode::Conflict,
                    message: sanitize(&other.to_string()),
                    unknown: false,
                },
            },
            E::Storage(_) => Self {
                code: ErrorCode::StorageUnavailable,
                message: "the pull request state could not be stored; read it again".into(),
                unknown: true,
            },
            E::Fetch(_) => failure(ErrorCode::Internal, "the pull request could not be fetched"),
        }
    }
}

impl PullRequestsArea {
    pub(super) fn new(handles: &AreaHandles) -> Result<Self, BootstrapError> {
        let source = handles.source("pull_requests")?;
        let inner = Arc::new(Inner {
            runtime: handles.runtime.clone(),
            tasks: handles.tasks.clone(),
            source,
            operations: Mutex::new(Operations::new(MAX_OPERATIONS)),
            seen: Mutex::default(),
        });
        // Subscribed before the task starts, so a change during startup is announced.
        let mut events = handles.bus.subscribe();
        let watcher = inner.clone();
        handles
            .tasks
            .spawn("pull-requests-events", move |mut stop| async move {
                loop {
                    let event = tokio::select! {
                        () = stop.stopped() => break,
                        event = events.recv() => event,
                    };
                    match event {
                        Ok(event) => {
                            if let EventKind::PullRequest(event) = &event.kind {
                                watcher.announce(event).await;
                            }
                        }
                        Err(RecvError::Lagged(_)) => {}
                        Err(RecvError::Closed) => break,
                    }
                }
                Ok(())
            })
            .map_err(|error| BootstrapError::from(error.to_string()))?;
        Ok(Self { inner: Some(inner) })
    }

    fn inner(&self) -> Result<&Arc<Inner>, WorkbenchError> {
        self.inner.as_ref().ok_or_else(|| {
            error(
                ErrorCode::UnsupportedCapability,
                "pull requests are not available in this host",
                RetryAdvice::Never,
            )
        })
    }

    /// Accept a command: start its operation, or answer from the table.
    /// Whether the thread exists and may be changed is decided by the pull
    /// request service when the operation runs, and reaches the client as the
    /// operation's failure (`NotFound`, `PermissionDenied`, `Conflict`, ...).
    ///
    /// # Errors
    /// `Conflict` for an id used by a different request, `LimitExceeded` when the
    /// memory of accepted ids is full or
    /// every retained operation is still running, and `Draining` once the host is
    /// stopping.
    pub(crate) fn submit(
        &self,
        command: PullRequestsCommand,
        accepted: Option<HostCommandPermit>,
    ) -> Result<Submitted, WorkbenchError> {
        let inner = self.inner()?;
        let id = command.operation_id().clone();
        let digest = digest_of(&[serde_json::to_vec(&command).unwrap_or_default().as_slice()]);
        if let Some(known) = inner.known(&command, &id, &digest)? {
            return Ok(known);
        }
        let view = {
            let mut operations = lock(&inner.operations);
            if let Some(known) = inner.answer(&mut operations, &command, &id, &digest)? {
                return Ok(known);
            }
            if lock(&inner.seen).is_full() {
                return Err(error(
                    ErrorCode::LimitExceeded,
                    "this core remembers no more new commands until it restarts",
                    RetryAdvice::Never,
                ));
            }
            let revision = operations.next_revision();
            let view = PullRequestOperationView {
                operation: OperationView {
                    operation_id: id.clone(),
                    state: OperationState::Pending,
                    revision,
                    result: None,
                },
                kind: command.kind(),
                thread: command.thread().clone(),
                lifecycle_revision: None,
                policy_revision: None,
                notice_id: None,
                message: None,
                outcome_unknown: false,
            };
            operations.insert(view.clone(), digest)?;
            lock(&inner.seen).remember(&id, digest);
            view
        };
        let task = inner.clone();
        let task_id = id.clone();
        let spawned =
            inner
                .tasks
                .spawn_counted_tracked("pull-request-operation", accepted, move |_stop| {
                    task.run(task_id, command)
                });
        if let Err(refused) = spawned {
            lock(&inner.operations).forget(&id);
            lock(&inner.seen).forget(&id);
            return Err(error(
                ErrorCode::Draining,
                &refused.to_string(),
                RetryAdvice::AfterReconnect,
            ));
        }
        Ok(Submitted {
            view,
            already_applied: false,
        })
    }

    /// What a client shows of `thread`, read from the database the service
    /// writes.
    ///
    /// # Errors
    /// `StorageUnavailable` when the database cannot be read.
    pub fn thread(
        &self,
        thread: &ThreadId,
        focus: Option<Revision>,
    ) -> Result<ThreadPullRequest, WorkbenchError> {
        let inner = self.inner()?;
        let service = inner.runtime.pull_requests();
        let settings = service.as_ref().map(PullRequestService::settings);
        let read = inner
            .runtime
            .with_storage_reader(|db| read_thread(db, thread.as_str(), focus.map(Revision::get)))
            .map_err(storage_error)?
            .ok_or_else(|| {
                error(
                    ErrorCode::StorageUnavailable,
                    "the event store is not open",
                    RetryAdvice::AfterReconnect,
                )
            })?;
        // Attribution is asked about the head and the fetch of the facts this reply shows, never
        // about a newer snapshot read afterwards.
        let attribution = match (&service, read.focus_head()) {
            (Some(service), Some((link_revision, success_seq, head_sha))) => match service
                .head_attribution_at(thread.as_str(), link_revision, success_seq, &head_sha)
            {
                runtime::pull_requests::HeadAttribution::Agent => HeadAttribution::Agent,
                runtime::pull_requests::HeadAttribution::Unknown => HeadAttribution::Unknown,
            },
            _ => HeadAttribution::Unknown,
        };
        let globally = settings.as_ref().is_some_and(|s| s.auto_fix_enabled);
        Ok(read.into_view(
            thread.clone(),
            settings.as_ref().is_some_and(|s| s.enabled),
            globally,
            attribution,
        ))
    }

    /// One fix notice.
    ///
    /// # Errors
    /// `NotFound` for an id the core does not hold.
    pub fn notice(&self, notice_id: &str) -> Result<NoticeView, WorkbenchError> {
        let inner = self.inner()?;
        let notice = inner
            .runtime
            .with_storage_reader(|db| db.pr_notice(notice_id))
            .map_err(storage_error)?
            .flatten()
            .ok_or_else(|| error(ErrorCode::NotFound, "unknown notice", RetryAdvice::Never))?;
        notice_view(&notice)
            .ok_or_else(|| error(ErrorCode::Internal, "invalid notice", RetryAdvice::Never))
    }

    /// One operation, running or finished.
    ///
    /// # Errors
    /// `NotFound` for an id the core does not hold.
    pub fn operation(&self, id: &OperationId) -> Result<PullRequestOperationView, WorkbenchError> {
        lock(&self.inner()?.operations)
            .get(id)
            .cloned()
            .ok_or_else(|| error(ErrorCode::NotFound, "unknown operation", RetryAdvice::Never))
    }

    /// Wait until `id` is settled and return it.
    ///
    /// # Errors
    /// `NotFound` for an id the core does not hold.
    pub async fn wait_operation(
        &self,
        id: &OperationId,
    ) -> Result<PullRequestOperationView, WorkbenchError> {
        let mut changes = lock(&self.inner()?.operations).subscribe();
        loop {
            let view = self.operation(id)?;
            if view.operation.state.is_final() {
                return Ok(view);
            }
            if changes.changed().await.is_err() {
                return Ok(view);
            }
        }
    }

    /// The retained operations, newest first.
    ///
    /// # Errors
    /// Only the unwired form refuses.
    pub fn operations(&self) -> Result<Vec<PullRequestOperationView>, WorkbenchError> {
        Ok(lock(&self.inner()?.operations).list())
    }
}

fn conflict() -> WorkbenchError {
    error(
        ErrorCode::Conflict,
        "this operation id was used for a different request",
        RetryAdvice::Never,
    )
}

fn storage_error(_: storage::StorageError) -> WorkbenchError {
    error(
        ErrorCode::StorageUnavailable,
        "the pull request state could not be read",
        RetryAdvice::AfterReconnect,
    )
}

impl Inner {
    fn known(
        &self,
        command: &PullRequestsCommand,
        id: &OperationId,
        digest: &[u8; 32],
    ) -> Result<Option<Submitted>, WorkbenchError> {
        let mut operations = lock(&self.operations);
        self.answer(&mut operations, command, id, digest)
    }

    /// What the area already says of a request: the retained operation, the
    /// unknown outcome of one that was evicted, a conflict, or nothing.
    fn answer(
        &self,
        operations: &mut Operations<PullRequestOperationView>,
        command: &PullRequestsCommand,
        id: &OperationId,
        digest: &[u8; 32],
    ) -> Result<Option<Submitted>, WorkbenchError> {
        match operations.lookup(id, digest) {
            Lookup::Same(view) => {
                return Ok(Some(Submitted {
                    view,
                    already_applied: true,
                }));
            }
            Lookup::Conflict => return Err(conflict()),
            Lookup::New => {}
        }
        match lock(&self.seen).lookup(id, digest) {
            Lookup::New => Ok(None),
            Lookup::Conflict => Err(conflict()),
            Lookup::Same(()) => {
                // Accepted before and its record is gone: whether it took
                // effect is unknown, and it must not run again.
                let revision = operations.next_revision();
                Ok(Some(Submitted {
                    view: PullRequestOperationView {
                        operation: OperationView {
                            operation_id: id.clone(),
                            state: OperationState::Failed {
                                code: ErrorCode::Internal,
                            },
                            revision,
                            result: None,
                        },
                        kind: command.kind(),
                        thread: command.thread().clone(),
                        lifecycle_revision: None,
                        policy_revision: None,
                        notice_id: None,
                        message: Some(
                            "this request was accepted earlier and its outcome is no longer kept; read the thread's pull request again"
                                .into(),
                        ),
                        outcome_unknown: true,
                    },
                    already_applied: true,
                }))
            }
        }
    }

    fn publish(&self, event: PullRequestsEvent) {
        if let Err(error) = self.source.publish(UiEvent::PullRequests(event)) {
            tracing::warn!(code = ?error.code, "pull request event could not be published");
        }
    }

    async fn run(
        self: Arc<Self>,
        id: OperationId,
        command: PullRequestsCommand,
    ) -> Result<(), BootstrapError> {
        // Settles the operation as unknown when this future is dropped or
        // panics before it finished: a cut-off operation is never a success.
        let mut guard = Settle {
            inner: self.clone(),
            id: id.clone(),
            settled: false,
        };
        let outcome = self.execute(command).await;
        guard.settled = true;
        self.finish(&id, outcome);
        Ok(())
    }

    async fn execute(&self, command: PullRequestsCommand) -> Result<Done, Failure> {
        let service = self.runtime.pull_requests().ok_or_else(|| {
            failure(
                ErrorCode::UnsupportedCapability,
                "pull request tracking is not running",
            )
        })?;
        let done = match command {
            PullRequestsCommand::LinkPullRequest(c) => {
                let receipt = service
                    .link(c.thread.as_str(), &c.locator, c.expected_revision.get())
                    .await?;
                lifecycle(receipt.lifecycle_revision)
            }
            PullRequestsCommand::UnlinkPullRequest(c) => {
                let receipt = service
                    .unlink(
                        c.thread.as_str(),
                        c.expected_revision.get(),
                        c.link_revision.map(Revision::get),
                    )
                    .await?;
                lifecycle(receipt.lifecycle_revision)
            }
            PullRequestsCommand::RefreshPullRequest(c) => {
                service
                    .refresh(c.thread.as_str(), c.link_revision.map(Revision::get))
                    .await?;
                Done::default()
            }
            PullRequestsCommand::ConfirmPullRequestCandidate(c) => {
                let receipt = service
                    .confirm_candidate(c.thread.as_str(), c.candidate_id, c.expected_revision.get())
                    .await?;
                lifecycle(receipt.lifecycle_revision)
            }
            PullRequestsCommand::DismissPullRequestCandidate(c) => {
                service
                    .dismiss_candidate(c.thread.as_str(), c.candidate_id)
                    .await?;
                Done::default()
            }
            PullRequestsCommand::SetAutoFix(c) => {
                let state = service
                    .set_auto_fix(
                        c.thread.as_str(),
                        c.link_revision.get(),
                        c.policy_revision.get(),
                        c.enabled,
                    )
                    .await?;
                policy(state.policy_revision)
            }
            PullRequestsCommand::ResetAutoFixBudget(c) => {
                let state = service
                    .reset_auto_fix_budget(
                        c.thread.as_str(),
                        c.link_revision.get(),
                        c.policy_revision.get(),
                        c.confirmed_previous.map(String::from),
                    )
                    .await?;
                policy(state.policy_revision)
            }
            PullRequestsCommand::ChangeAutoFixDestination(c) => {
                let state = service
                    .change_auto_fix_destination(
                        c.thread.as_str(),
                        c.link_revision.get(),
                        c.policy_revision.get(),
                        c.confirmed_previous.map(String::from),
                    )
                    .await?;
                policy(state.policy_revision)
            }
            PullRequestsCommand::RequestManualNotice(c) => {
                let notice = service
                    .request_manual_notice(
                        c.thread.as_str(),
                        c.link_revision.get(),
                        &c.expected_head,
                    )
                    .await?;
                Done {
                    notice_id: Some(notice.notice_id),
                    ..Done::default()
                }
            }
        };
        Ok(done)
    }

    fn finish(&self, id: &OperationId, outcome: Result<Done, Failure>) {
        let view = lock(&self.operations).update(id, |view| match outcome {
            Ok(done) => {
                view.operation.state = OperationState::Ready;
                view.lifecycle_revision = done.lifecycle_revision.map(Revision);
                view.policy_revision = done.policy_revision.map(Revision);
                view.notice_id = done.notice_id;
            }
            Err(failure) => {
                view.operation.state = OperationState::Failed { code: failure.code };
                view.message = Some(failure.message);
                view.outcome_unknown = failure.unknown;
            }
        });
        if let Some(view) = view {
            self.publish(PullRequestsEvent::PullRequestOperationCompleted { operation: view });
        }
    }

    /// Translate what the service published, and take the one notification of
    /// a limit stop when the change may have reached it.
    async fn announce(self: &Arc<Self>, event: &PullRequestEvent) {
        let Some(change) = translate(event) else {
            return;
        };
        let thread = change_thread(event).to_owned();
        self.publish(change);
        if matches!(event, PullRequestEvent::AutoFixChanged { .. }) {
            let inner = self.clone();
            // One closure for the claim and the event: when the watcher is
            // stopped meanwhile the claim is not left without its event.
            let _ = tokio::task::spawn_blocking(move || inner.announce_limit(&thread)).await;
        }
    }

    /// Announce the stop of `thread`'s pull request at the limit when the
    /// service hands this caller its one notification.
    fn announce_limit(&self, thread: &str) {
        let Some(service) = self.runtime.pull_requests() else {
            return;
        };
        match service.take_limit_notifications(thread) {
            Ok((notices, skipped)) => {
                let Ok(thread_id) = ThreadId::new(thread) else {
                    return;
                };
                for notice in notices {
                    self.publish(PullRequestsEvent::AutoFixLimitReached {
                        thread: thread_id.clone(),
                        pull_request: reference(&notice.key),
                        link_revision: Revision(notice.link_revision),
                        budget_epoch: notice.budget_epoch,
                        limit: AUTO_FIX_LIMIT,
                    });
                }
                if skipped > 0 {
                    self.runtime.announce_pr_guard_skips(None, thread, skipped);
                }
            }
            Err(error) => {
                tracing::warn!(%error, "the limit notification could not be claimed");
            }
        }
    }
}

/// Settles an operation as unknown unless [`Settle::settled`] was set.
struct Settle {
    inner: Arc<Inner>,
    id: OperationId,
    settled: bool,
}

impl Drop for Settle {
    fn drop(&mut self) {
        if !self.settled {
            self.inner.finish(
                &self.id,
                Err(Failure {
                    code: ErrorCode::Internal,
                    message: "the operation was cut off; read the thread's pull request again"
                        .into(),
                    unknown: true,
                }),
            );
        }
    }
}

fn lifecycle(revision: u64) -> Done {
    Done {
        lifecycle_revision: Some(revision),
        ..Done::default()
    }
}

fn policy(revision: u64) -> Done {
    Done {
        policy_revision: Some(revision),
        ..Done::default()
    }
}

fn change_thread(event: &PullRequestEvent) -> &str {
    match event {
        PullRequestEvent::Linked { thread_id, .. }
        | PullRequestEvent::Unlinked { thread_id, .. }
        | PullRequestEvent::CandidateChanged { thread_id, .. }
        | PullRequestEvent::Changed { thread_id, .. }
        | PullRequestEvent::FetchStatusChanged { thread_id, .. }
        | PullRequestEvent::AutoFixChanged { thread_id, .. } => thread_id,
    }
}

/// The event of the namespace for a bus event; `None` for a thread id the
/// protocol cannot name.
fn translate(event: &PullRequestEvent) -> Option<PullRequestsEvent> {
    let (change, link_revision, transition_seq, pull_request, notifications) = match event {
        PullRequestEvent::Linked {
            link_revision,
            transition_seq,
            pull_request,
            ..
        } => (
            PullRequestChange::Linked,
            *link_revision,
            *transition_seq,
            pull_request,
            Vec::new(),
        ),
        PullRequestEvent::Unlinked {
            link_revision,
            transition_seq,
            pull_request,
            ..
        } => (
            PullRequestChange::Unlinked,
            *link_revision,
            *transition_seq,
            pull_request,
            Vec::new(),
        ),
        PullRequestEvent::CandidateChanged {
            link_revision,
            transition_seq,
            pull_request,
            ..
        } => (
            PullRequestChange::CandidateChanged,
            *link_revision,
            *transition_seq,
            pull_request,
            Vec::new(),
        ),
        PullRequestEvent::Changed {
            link_revision,
            transition_seq,
            pull_request,
            notifications,
            fields,
            ..
        } => {
            // A change of the checkout head alone is not a change of the facts.
            let _ = fields
                .iter()
                .all(|f| *f == PullRequestChangedField::LocalHead);
            (
                PullRequestChange::FactsChanged,
                *link_revision,
                *transition_seq,
                pull_request,
                notifications.clone(),
            )
        }
        PullRequestEvent::FetchStatusChanged {
            link_revision,
            transition_seq,
            pull_request,
            ..
        } => (
            PullRequestChange::FetchStatusChanged,
            *link_revision,
            *transition_seq,
            pull_request,
            Vec::new(),
        ),
        PullRequestEvent::AutoFixChanged {
            link_revision,
            transition_seq,
            pull_request,
            ..
        } => (
            PullRequestChange::AutoFixChanged,
            *link_revision,
            *transition_seq,
            pull_request,
            Vec::new(),
        ),
    };
    Some(PullRequestsEvent::PullRequestChanged {
        thread: ThreadId::new(change_thread(event)).ok()?,
        pull_request: PullRequestRef {
            provider: pull_request.provider.clone(),
            host: pull_request.host.clone(),
            repository: pull_request.repository.clone(),
            number: pull_request.number,
        },
        change,
        link_revision: Revision(link_revision),
        transition_seq: Sequence(transition_seq),
        notifications,
    })
}

pub(crate) fn reference(key: &stored::PullRequestKey) -> PullRequestRef {
    PullRequestRef {
        provider: key.provider.as_str().to_owned(),
        host: key.host.clone(),
        repository: key.repository.clone(),
        number: key.number,
    }
}

fn millis(ns: i64) -> UnixMillis {
    UnixMillis(u64::try_from(ns / 1_000_000).unwrap_or(0))
}

/// What one read of the database found for a thread.
struct ThreadRead {
    view: stored::ThreadLinksView,
    candidates: Vec<stored::PullRequestCandidate>,
}

fn read_thread(
    db: &storage::Database,
    thread: &str,
    focus: Option<u64>,
) -> Result<ThreadRead, storage::StorageError> {
    let view = db.pull_request_links_view(
        thread,
        focus,
        MAX_LINKS,
        workbench_protocol::namespaces::pull_requests::MAX_SUMMARY_TITLE_BYTES,
    )?;
    let candidates = db.pull_request_candidates(thread, None)?;
    Ok(ThreadRead { view, candidates })
}

/// The wire view of a link and whether its source had to be left out. The store already reads
/// only a well formed source, and this looks once more at what goes on the wire: a source the
/// protocol would refuse is dropped, never sent.
fn link_view(link: &stored::PullRequestLink) -> (LinkView, bool) {
    let source = link.source.as_ref().and_then(|source| {
        let source = LinkSource {
            run_id: workbench_protocol::ids::RunId::new(source.run_id.clone()).ok()?,
            call_id: source.call_id.clone(),
        };
        source.validate().ok()?;
        Some(source)
    });
    let dropped = link.source.is_some() && source.is_none();
    let view = LinkView {
        pull_request: reference(&link.key),
        link_revision: Revision(link.link_revision),
        origin: match link.origin {
            stored::LinkOrigin::Explicit => LinkOrigin::Explicit,
            stored::LinkOrigin::Inherited => LinkOrigin::Inherited,
            stored::LinkOrigin::Automatic => LinkOrigin::Automatic,
        },
        linked_at: millis(link.created_at_ns),
        source,
    };
    (view, dropped)
}

pub(crate) fn state_view(state: stored::PullRequestState) -> PullRequestState {
    match state {
        stored::PullRequestState::Open => PullRequestState::Open,
        stored::PullRequestState::Closed => PullRequestState::Closed,
        stored::PullRequestState::Merged => PullRequestState::Merged,
    }
}

pub(crate) fn review_view(decision: stored::ReviewDecision) -> ReviewDecision {
    match decision {
        stored::ReviewDecision::Approved => ReviewDecision::Approved,
        stored::ReviewDecision::ChangesRequested => ReviewDecision::ChangesRequested,
        stored::ReviewDecision::ReviewRequired => ReviewDecision::ReviewRequired,
        stored::ReviewDecision::None => ReviewDecision::None,
    }
}

pub(crate) fn verdict_view(checks: &[stored::PullRequestCheck], complete: bool) -> ChecksVerdict {
    use runtime::pull_requests::diff::{ChecksVerdict as Verdict, checks_verdict_of};
    match checks_verdict_of(checks, complete) {
        Verdict::Unknown => ChecksVerdict::Unknown,
        Verdict::Pending => ChecksVerdict::Pending,
        Verdict::Failing => ChecksVerdict::Failing,
        Verdict::Passing => ChecksVerdict::Passing,
        Verdict::Unsettled => ChecksVerdict::Unsettled,
    }
}

fn auto_fix_view(
    state: &storage::pull_request_auto_fix::PrAutoFixState,
    globally_enabled: bool,
) -> AutoFixView {
    AutoFixView {
        enabled: state.enabled,
        globally_enabled,
        destination: state
            .destination_thread_id
            .as_deref()
            .and_then(|thread| ThreadId::new(thread).ok()),
        link_revision: state.link_revision.map(Revision),
        policy_revision: Revision(state.policy_revision),
        used: state.used,
        reserved: state.reserved,
        limit: PR_AUTO_FIX_LIMIT,
        cooldown_until: state.cooldown_until_ns.map(millis),
        stop_reason: state.stop_reason.clone(),
        limit_reached: state.stop_reason.as_deref() == Some("limit_reached")
            && state.limit_reached_epoch == Some(state.budget_epoch),
    }
}

impl ThreadRead {
    /// The head the focused link's checks ran for and the fetch that found it: what
    /// attribution is asked about, taken from the same read as the facts shown.
    fn focus_head(&self) -> Option<(u64, u64, String)> {
        let focus = self.view.focus.as_ref()?;
        let snapshot = focus.snapshot.as_ref()?;
        let facts = snapshot.facts.as_ref()?;
        Some((
            focus.link_revision,
            snapshot.success_seq,
            facts.head_sha.clone(),
        ))
    }

    fn into_view(
        self,
        thread: ThreadId,
        tracking_enabled: bool,
        globally_enabled: bool,
        head_attribution: HeadAttribution,
    ) -> ThreadPullRequest {
        let omitted = self.view.total.saturating_sub(self.view.links.len() as u64);
        ThreadPullRequest {
            thread,
            tracking_enabled,
            lifecycle_revision: Revision(self.view.lifecycle_revision),
            transition_seq: Sequence(self.view.transition_seq),
            links: self
                .view
                .links
                .iter()
                .map(|row| {
                    let (link, source_dropped) = link_view(&row.link);
                    LinkSummary {
                        link,
                        title: row.title.clone(),
                        state: row.state.map(state_view),
                        fetch_failed: row.fetch_failed,
                        checks: row
                            .checks
                            .as_ref()
                            .map(|(checks, complete)| verdict_view(checks, *complete)),
                        unreadable: row.unreadable || source_dropped,
                    }
                })
                .collect(),
            omitted_links: u32::try_from(omitted).unwrap_or(u32::MAX),
            focus: self.view.focus.as_ref().map(|focus| LinkDetail {
                link_revision: Revision(focus.link_revision),
                local_head: focus.local_head.as_ref().map(|head| head.head_sha.clone()),
                snapshot: focus.snapshot.as_ref().map(snapshot_view),
                auto_fix: focus
                    .auto_fix
                    .as_ref()
                    .map(|state| auto_fix_view(state, globally_enabled)),
                head_attribution,
            }),
            candidates: self
                .candidates
                .iter()
                .filter_map(|candidate| {
                    // A view the protocol would refuse must not take the rest of the snapshot down.
                    (candidate.source_call_id.len() <= workbench_protocol::limits::MAX_NAME_BYTES)
                        .then_some(())?;
                    Some(CandidateView {
                        candidate_id: candidate.candidate_id,
                        pull_request: reference(&candidate.key),
                        source_run_id: RunId::new(candidate.source_run_id.clone()).ok()?,
                        source_call_id: candidate.source_call_id.clone(),
                        state: match candidate.state {
                            stored::CandidateState::Presented => CandidateState::Presented,
                            stored::CandidateState::Dismissed => CandidateState::Dismissed,
                            stored::CandidateState::Confirmed => CandidateState::Confirmed,
                        },
                    })
                })
                .collect(),
        }
    }
}

/// Stored diff totals on the wire.
pub(crate) fn diff_totals_view(totals: &stored::DiffTotals) -> DiffTotalsView {
    match *totals {
        stored::DiffTotals::Counts {
            changed_files,
            additions,
            deletions,
        } => DiffTotalsView::Counts {
            changed_files,
            additions,
            deletions,
        },
        stored::DiffTotals::Unreadable => DiffTotalsView::Unreadable {},
    }
}

fn snapshot_view(snapshot: &stored::PullRequestSnapshot) -> SnapshotView {
    SnapshotView {
        facts: snapshot.facts.as_ref().map(|facts| FactsView {
            state: match facts.state {
                stored::PullRequestState::Open => PullRequestState::Open,
                stored::PullRequestState::Closed => PullRequestState::Closed,
                stored::PullRequestState::Merged => PullRequestState::Merged,
            },
            base_branch: facts.base_branch.clone(),
            head_repository: facts.head_repository.clone(),
            head_branch: facts.head_branch.clone(),
            head_sha: facts.head_sha.clone(),
            checks: facts
                .checks
                .iter()
                .map(|check| CheckView {
                    name: check.name.clone(),
                    kind: check.kind.as_str().to_owned(),
                    status: check.status.as_str().to_owned(),
                    conclusion: check.conclusion.map(|c| c.as_str().to_owned()),
                })
                .collect(),
            checks_complete: facts.checks_complete,
            review_decision: review_view(facts.review_decision),
        }),
        title: snapshot
            .display
            .title
            .as_ref()
            .map(|title| title.as_str().to_owned()),
        body: snapshot
            .display
            .body
            .as_ref()
            .map(|body| body.as_str().to_owned()),
        diff_totals: snapshot.display.diff_totals.as_ref().map(diff_totals_view),
        fetched_at: snapshot.fetched_at_ns.map(millis),
        last_failure: snapshot
            .last_attempt
            .as_ref()
            .and_then(|attempt| attempt.failure.as_ref())
            .map(|failure| FetchFailureView {
                kind: failure.kind.as_str().to_owned(),
                message: sanitize(&failure.message),
            }),
        consecutive_failures: u32::try_from(snapshot.consecutive_failures).unwrap_or(u32::MAX),
    }
}

fn notice_view(notice: &storage::pull_request_auto_fix::PrNotice) -> Option<NoticeView> {
    use storage::pull_request_auto_fix::{PrNoticeMode, PrNoticePhase};
    Some(NoticeView {
        notice_id: notice.notice_id.clone(),
        pull_request: reference(&notice.key),
        head_sha: notice.head_sha.clone(),
        mode: match notice.mode {
            PrNoticeMode::Manual => NoticeMode::Manual,
            PrNoticeMode::Auto => NoticeMode::Auto,
        },
        destination: notice
            .destination_thread_id
            .as_deref()
            .and_then(|thread| ThreadId::new(thread).ok()),
        link_revision: Revision(notice.link_revision),
        policy_revision: Revision(notice.policy_revision),
        phase: match notice.phase {
            PrNoticePhase::Reserved => NoticePhase::Reserved,
            PrNoticePhase::Ready => NoticePhase::Ready,
            PrNoticePhase::Adopted => NoticePhase::Adopted,
            PrNoticePhase::Cancelled => NoticePhase::Cancelled,
        },
        payload: notice.payload.clone(),
    })
}

#[cfg(test)]
mod origin_tests {
    use super::*;

    // Given: two candidates of one pull request source, from different runs with one call id
    // Then: each view names its own run and call, so a client never joins the wrong card
    #[test]
    fn candidate_view_preserves_run_and_call_origin() {
        let candidate = |id, run: &str| stored::PullRequestCandidate {
            candidate_id: id,
            thread_id: "thread-1".into(),
            key: stored::PullRequestKey::github("o/r", id).unwrap(),
            source_run_id: run.into(),
            source_call_id: "call-1".into(),
            state: stored::CandidateState::Presented,
            created_at_ns: 0,
            updated_at_ns: 0,
        };
        let read = ThreadRead {
            view: stored::ThreadLinksView {
                lifecycle_revision: 0,
                transition_seq: 0,
                total: 0,
                links: Vec::new(),
                focus: None,
            },
            candidates: vec![
                candidate(1, "run-a"),
                candidate(2, "run-b"),
                stored::PullRequestCandidate {
                    source_call_id: "x".repeat(300),
                    ..candidate(3, "run-c")
                },
            ],
        };
        let view = read.into_view(
            ThreadId::new("thread-1").unwrap(),
            true,
            true,
            HeadAttribution::Unknown,
        );
        let origins: Vec<_> = view
            .candidates
            .iter()
            .map(|c| {
                (
                    c.candidate_id,
                    c.source_run_id.as_str(),
                    c.source_call_id.as_str(),
                )
            })
            .collect();
        assert_eq!(origins, [(1, "run-a", "call-1"), (2, "run-b", "call-1")]);
        view.validate().unwrap();
    }
}

#[cfg(test)]
mod body_tests {
    use super::*;
    use workbench_protocol::namespaces::pull_requests::MAX_BODY_BYTES;

    fn facts() -> stored::PullRequestFacts {
        stored::PullRequestFacts {
            state: stored::PullRequestState::Open,
            base_branch: "main".into(),
            head_repository: None,
            head_branch: "feat".into(),
            head_sha: "a".repeat(40),
            checks: Vec::new(),
            checks_complete: true,
            review_decision: stored::ReviewDecision::None,
        }
    }

    /// Stores `raw` as the description of a linked pull request through the single writer and
    /// reads the thread back the way a client's query does.
    fn thread_view_of(raw: &str) -> ThreadPullRequest {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pull-requests.db");
        let storage = storage::Storage::open(storage::StorageConfig {
            db_path: path.clone(),
            ..storage::StorageConfig::default()
        })
        .unwrap();
        let handle = storage.handle();
        let key = stored::PullRequestKey::github("o/r", 7).unwrap();
        handle
            .link_pull_request(stored::LinkPullRequest {
                thread_id: "thread-1".into(),
                key: key.clone(),
                expected_revision: 0,
                at_ns: 1,
            })
            .unwrap();
        let seq = handle.begin_pull_request_fetch(&key).unwrap();
        handle
            .commit_pull_request_fetch_with_display(
                &key,
                seq,
                facts(),
                stored::PullRequestDisplay {
                    title: None,
                    body: stored::DisplayBody::from_untrusted(raw),
                    diff_totals: None,
                },
                2,
            )
            .unwrap();
        let reader = storage::Database::open_read_only(&path).unwrap();
        read_thread(&reader, "thread-1", None).unwrap().into_view(
            ThreadId::new("thread-1").unwrap(),
            true,
            true,
            HeadAttribution::Unknown,
        )
    }

    // Given: descriptions with every kind of character the storage cleans (C0, C1, DEL, invisible
    // format, CRLF) and one that overflows the limit / When: stored, read back and put on the wire
    // / Then: the reply validates, the Markdown lines survive and the sizes agree
    #[test]
    fn a_stored_body_always_passes_the_wire_rules_and_keeps_its_paragraphs() {
        assert_eq!(MAX_BODY_BYTES, stored::PULL_REQUEST_BODY_MAX_BYTES);
        let token = format!("ghp_{}", "A1b2C3d4E5".repeat(4));
        let hostile = "# Title\r\n\r\nnul\u{0} bel\u{7} del\u{7f} c1\u{85} esc\u{1b} bidi\u{202e} zw\u{200b}\r\n\r\n\
             - a\r\n\t- b\r\n";
        let windows_secret = format!("key {token}\r\n\r\nafter");
        for raw in [
            hostile,
            windows_secret.as_str(),
            "plain\r\n\r\ntext\r\n",
            &"長".repeat(10_000),
            &format!("{} {token}", "n".repeat(MAX_BODY_BYTES - 8)),
        ] {
            let view = thread_view_of(raw);
            let body = view
                .focus
                .as_ref()
                .and_then(|focus| focus.snapshot.as_ref())
                .and_then(|snapshot| snapshot.body.as_deref());
            assert!(body.is_some_and(|body| !body.is_empty()), "{raw:?}");
            view.validate().unwrap();
            let body = body.unwrap();
            assert!(body.len() <= MAX_BODY_BYTES);
            assert!(!body.contains('\r') && !body.contains("A1b2C3d4E5"));
        }

        let windows = thread_view_of("plain\r\n\r\ntext\r\n");
        assert_eq!(
            windows.focus.unwrap().snapshot.unwrap().body.as_deref(),
            Some("plain\n\ntext")
        );
    }

    // Given: a reply whose description breaks the wire rules / When: validated / Then: refused
    #[test]
    fn the_wire_refuses_a_body_over_the_limit_or_with_controls() {
        let view = thread_view_of("text");
        for bad in [
            "x".repeat(MAX_BODY_BYTES + 1),
            "a\u{1b}[31m".to_owned(),
            "a\u{85}b".to_owned(),
            String::new(),
        ] {
            let mut view = view.clone();
            view.focus.as_mut().unwrap().snapshot.as_mut().unwrap().body = Some(bad.clone());
            assert!(view.validate().is_err(), "{bad:?}");
        }
        for good in ["x".repeat(MAX_BODY_BYTES), "a\r\n\tb\nc".to_owned()] {
            let mut view = view.clone();
            view.focus.as_mut().unwrap().snapshot.as_mut().unwrap().body = Some(good);
            view.validate().unwrap();
        }
    }
}

#[cfg(test)]
mod links_tests {
    use super::*;

    // Given: a thread linked to two pull requests, the older one fetched as open and the newer one
    // not fetched / When: read without a focus and with each link as the focus / Then: the newest
    // link is listed first, the default focus is the confirmed open one, a named focus wins, and
    // the reply is valid
    #[test]
    fn a_thread_lists_its_links_newest_first_and_focuses_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pull-requests.db");
        let storage = storage::Storage::open(storage::StorageConfig {
            db_path: path.clone(),
            ..storage::StorageConfig::default()
        })
        .unwrap();
        let handle = storage.handle();
        let link = |number: u64, expected: u64| {
            let key = stored::PullRequestKey::github("o/r", number).unwrap();
            let receipt = handle
                .link_pull_request(stored::LinkPullRequest {
                    thread_id: "thread-1".into(),
                    key: key.clone(),
                    expected_revision: expected,
                    at_ns: 1,
                })
                .unwrap();
            (key, receipt)
        };
        let (first_key, first) = link(1, 0);
        let (_, second) = link(2, first.lifecycle_revision);
        let seq = handle.begin_pull_request_fetch(&first_key).unwrap();
        handle
            .commit_pull_request_fetch_with_display(
                &first_key,
                seq,
                stored::PullRequestFacts {
                    state: stored::PullRequestState::Open,
                    base_branch: "main".into(),
                    head_repository: None,
                    head_branch: "feat".into(),
                    head_sha: "a".repeat(40),
                    checks: Vec::new(),
                    checks_complete: true,
                    review_decision: stored::ReviewDecision::None,
                },
                stored::PullRequestDisplay {
                    title: None,
                    body: None,
                    diff_totals: None,
                },
                2,
            )
            .unwrap();
        let reader = storage::Database::open_read_only(&path).unwrap();
        let view_of = |focus: Option<u64>| {
            read_thread(&reader, "thread-1", focus).unwrap().into_view(
                ThreadId::new("thread-1").unwrap(),
                true,
                true,
                HeadAttribution::Unknown,
            )
        };

        let default = view_of(None);
        default.validate().unwrap();
        let revisions: Vec<_> = default
            .links
            .iter()
            .map(|summary| summary.link.link_revision.get())
            .collect();
        assert_eq!(
            revisions,
            [second.link.link_revision, first.link.link_revision]
        );
        assert_eq!(default.omitted_links, 0);
        assert_eq!(default.links[0].state, None);
        assert_eq!(default.links[1].state, Some(PullRequestState::Open));
        assert_eq!(default.links[1].checks, Some(ChecksVerdict::Unknown));
        assert_eq!(
            default.focus.as_ref().unwrap().link_revision.get(),
            first.link.link_revision
        );

        let named = view_of(Some(second.link.link_revision));
        named.validate().unwrap();
        assert_eq!(
            named.focus.unwrap().link_revision.get(),
            second.link.link_revision
        );
    }
}

#[cfg(test)]
mod source_tests {
    use super::*;

    // Given: stored diff totals that were fetched, that cannot be read, or that were never
    //        fetched
    // When: the snapshot is put on the wire
    // Then: the counts, the unreadable state and nothing at all are sent
    #[test]
    fn stored_diff_totals_are_projected_onto_the_snapshot_view() {
        let sent = |diff_totals| {
            let view = snapshot_view(&stored::PullRequestSnapshot {
                key: stored::PullRequestKey::github("o/r", 1).unwrap(),
                facts: None,
                display: stored::PullRequestDisplay {
                    title: None,
                    body: None,
                    diff_totals,
                },
                fetched_at_ns: None,
                success_seq: 0,
                fetch_seq: 0,
                last_attempt: None,
                consecutive_failures: 0,
            });
            serde_json::to_value(view)
                .unwrap()
                .get("diff_totals")
                .cloned()
        };

        assert_eq!(
            sent(Some(stored::DiffTotals::Counts {
                changed_files: 12,
                additions: 340,
                deletions: 56,
            })),
            Some(serde_json::json!({
                "state": "counts", "changed_files": 12, "additions": 340, "deletions": 56
            }))
        );
        assert_eq!(
            sent(Some(stored::DiffTotals::Unreadable)),
            Some(serde_json::json!({"state": "unreadable"}))
        );
        assert_eq!(sent(None), None);
    }

    fn link(origin: stored::LinkOrigin, source: Option<(&str, &str)>) -> stored::PullRequestLink {
        stored::PullRequestLink {
            link_id: 1,
            thread_id: "t".into(),
            key: stored::PullRequestKey::github("o/r", 1).unwrap(),
            origin,
            parent_link_id: None,
            source: source.map(|(run_id, call_id)| stored::LinkSource {
                run_id: run_id.into(),
                call_id: call_id.into(),
            }),
            source_unreadable: false,
            created_at_ns: 0,
            link_revision: 1,
            end: None,
        }
    }

    // Given: an automatic link whose source has the shape the protocol sends, and ones that do not
    // When: they are turned into wire views
    // Then: the good source is sent; a source the protocol would refuse is left out and reported,
    //       so the thread's reply stays valid and says it could not read all of it
    #[test]
    fn a_source_the_protocol_would_refuse_is_dropped_and_reported() {
        let (view, dropped) = link_view(&link(
            stored::LinkOrigin::Automatic,
            Some(("run-1", "call-1")),
        ));
        assert!(!dropped);
        assert_eq!(view.origin, LinkOrigin::Automatic);
        assert_eq!(view.source.as_ref().unwrap().call_id, "call-1");
        view.source.unwrap().validate().unwrap();

        for (run, call) in [("run-1", "a\"b"), ("run-1", ""), ("run 1", "call-1")] {
            let (view, dropped) =
                link_view(&link(stored::LinkOrigin::Automatic, Some((run, call))));
            assert!(dropped, "{run:?} {call:?}");
            assert!(view.source.is_none());
        }
        let (view, dropped) = link_view(&link(stored::LinkOrigin::Explicit, None));
        assert!(!dropped && view.source.is_none());
    }
}
