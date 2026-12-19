//! Tracking the pull requests of threads (ADR 0043 Phase 1, PR3).
//!
//! [`PullRequestService`] is what the hosts call (the GUI through host commands, the review
//! through the accessors) and what keeps the stored facts current:
//!
//! - **Explicit decisions** — [`link`](PullRequestService::link),
//!   [`unlink`](PullRequestService::unlink), [`refresh`](PullRequestService::refresh), and the
//!   candidate decisions. The core is the only process acting for a thread; the host decides
//!   who may ask, and storage refuses what the thread's stored state does not allow.
//! - **Tracking** — a scheduler task polls the pull requests of every thread with an active
//!   link: quickly while checks run, slowly once they settled, with backoff on failure, and not at
//!   all once the pull request is merged or closed (until a refresh finds it open again). It
//!   also wakes for the end of a `git push` or `gh pr …` command.
//! - **Candidates** — an observer reads command output for pull request URLs and offers them
//!   to the thread. It changes no tool result and no history, and fetches and links nothing.
//! - **Inheritance** — a derived thread (an escalation, later a fork or rewind) takes its
//!   parent's link only while the pull request is confirmed open.
//!
//! Phase 2 prepares bounded notices in the common durable outbox; it never edits history.
//! Tracking changes leave as
//! [`PullRequestEvent`]s on the bus, once per change and after the change is stored; a reader
//! opens the database again instead of trusting the event.
//!
//! Every fetch is single-flight per pull request inside a process, holds no lock while `gh`
//! runs, and is never cancelled by an Unlink: it ends in the snapshot for whoever else tracks
//! the pull request. A result is delivered to a thread only if the thread still has the link
//! the fetch was started for.

mod auto_link;
mod coordinator;
pub use coordinator::HeadAttribution;
mod flight;
pub(crate) mod observer;
mod policy;
mod scheduler;
mod tasks;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use config::PullRequestsConfig;
use event_bus::{Event, EventBus, PullRequestEvent, PullRequestRef};
use storage::pull_requests::{
    CandidateState, InheritanceRecord, InheritanceResolution, LinkPullRequest, LinkReceipt,
    PullRequestCandidate, PullRequestKey, PullRequestRejection, UnlinkReceipt,
};
use storage::{StorageError, StorageHandle};
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use super::environment::ThreadEnvironment;
use super::locator::{LocatorError, parse_locator};
use super::review::{
    Freshness, ReviewLookup, ReviewPullRequest, ReviewRefresh, ReviewSupply, StaleReason,
};
use super::{FetchError, PullRequestSource};

pub(crate) use flight::{Flight, FlightOutcome, Interest, Target};

/// Time, as the database records it.
pub trait WallClock: Send + Sync {
    /// Nanoseconds since the Unix epoch.
    fn now_ns(&self) -> i64;
}

/// The system clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemWallClock;

impl WallClock for SystemWallClock {
    fn now_ns(&self) -> i64 {
        crate::run_store::review_time_ns()
    }
}

/// Why a service call failed.
#[derive(Debug, thiserror::Error)]
pub enum PullRequestError {
    /// The automatic producer supervisor has stopped.
    #[error("pull request producers stopped")]
    ProducerStopped,
    /// `[pull_requests] enabled` is false.
    #[error("pull request tracking is disabled")]
    Disabled,
    /// The head changed or the checks are not eligible.
    #[error("the pull request head or checks are not eligible")]
    Ineligible,
    /// The reference is not a github.com pull request.
    #[error("{0}")]
    Locator(#[from] LocatorError),
    /// The thread changed since the caller read it (a later link or unlink won).
    #[error("the thread's pull request changed since it was read")]
    StaleRevision,
    /// The thread has no active link.
    #[error("the thread has no active pull request link")]
    NotLinked,
    /// The candidate does not exist or was already decided.
    #[error("pull request candidate not found")]
    CandidateNotFound,
    /// The thread was deleted.
    #[error("the thread was deleted")]
    Deleted,
    /// Storage refused the call.
    #[error("{0}")]
    Rejected(PullRequestRejection),
    /// Storage failed.
    #[error("storage: {0}")]
    Storage(StorageError),
    /// The fetch failed.
    #[error("fetch: {0}")]
    Fetch(FetchError),
}

impl From<StorageError> for PullRequestError {
    fn from(error: StorageError) -> Self {
        match error {
            StorageError::StaleRevision { .. } => Self::StaleRevision,
            StorageError::Tombstoned { .. } => Self::Deleted,
            StorageError::PullRequest(PullRequestRejection::NotLinked) => Self::NotLinked,
            StorageError::PullRequest(PullRequestRejection::CandidateNotFound) => {
                Self::CandidateNotFound
            }
            StorageError::PullRequest(rejection) => Self::Rejected(rejection),
            other => Self::Storage(other),
        }
    }
}

/// How a thread was derived from another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DerivedThreadKind {
    /// An escalation to a new orchestrator.
    Escalation,
    /// A fork of a conversation.
    Fork,
    /// A rewind of a conversation.
    Rewind,
    /// A lane: it never inherits.
    Lane,
}

/// What scheduling an inheritance did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InheritanceScheduling {
    /// Pull request tracking is off.
    Disabled,
    /// The parent has no active link, so there is nothing to inherit.
    NoParentLink,
    /// A lane thread never inherits.
    Lane,
    /// The inheritance is stored (or already was) and will be resolved in the background.
    Scheduled(Box<InheritanceRecord>),
}

/// Shared-outbox integration. These callbacks are hints, never authority or another queue.
pub trait PrNoticeDelivery: Send + Sync {
    /// Kick delivery for a destination after its ready/outbox transaction commits.
    fn schedule(&self, thread: &str);
    /// Coalesced hints after durable explicit Resume and guard reset.
    /// The default has no producer; standalone services still perform their startup scan.
    fn subscribe_resumes(&self) -> watch::Receiver<u64> {
        watch::channel(0).1
    }
}
struct NoNoticeDelivery;
impl PrNoticeDelivery for NoNoticeDelivery {
    fn schedule(&self, _: &str) {}
}

/// Everything the service is built from.
pub struct ServiceParts {
    /// Where the rows live.
    pub storage: StorageHandle,
    /// How facts are fetched.
    pub source: Arc<dyn PullRequestSource>,
    /// Facts about threads.
    pub environment: Arc<dyn ThreadEnvironment>,
    /// Where events are published and tool output is observed.
    pub bus: Arc<EventBus>,
    /// The settings at start; see [`PullRequestService::update_settings`].
    pub settings: PullRequestsConfig,
    /// Time.
    pub clock: Arc<dyn WallClock>,
}

/// Per-key polling state kept in this process.
#[derive(Debug)]
pub(crate) struct KeyState {
    /// When the tracking threads fetch it next; `None` while it is parked.
    pub(crate) next_due: Option<Instant>,
    /// The newest stored facts say merged or closed: the tracking threads leave it alone. This is
    /// kept apart from `next_due` so that a failed fetch (an explicit refresh that did not get
    /// through) cannot start the polling again. Only facts that show it open end it.
    pub(crate) terminal: bool,
    /// Failed fetches since the last success.
    pub(crate) failures: u32,
    /// Until when a failed fetch is not tried again by whoever waits for the pull request (a
    /// pending inheritance, the tracking threads). Independent of `terminal`.
    pub(crate) backoff_until: Option<Instant>,
    /// The `success_seq` of the newest facts this entry has adopted (0: none yet). Whether the
    /// stored facts are merged or open is taken from them only when they are newer than this, so
    /// neither the order a plan and a finished fetch happen to run in nor a fetch that storage
    /// refused as older can turn the entry back to an older view.
    pub(crate) adopted_seq: u64,
}

impl KeyState {
    pub(crate) fn new(now: Instant, terminal: bool, adopted_seq: u64) -> Self {
        Self {
            next_due: if terminal { None } else { Some(now) },
            terminal,
            failures: 0,
            backoff_until: None,
            adopted_seq,
        }
    }
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) keys: HashMap<PullRequestKey, KeyState>,
    pub(crate) flights: HashMap<PullRequestKey, Arc<Flight>>,
    /// Threads a finished command asked to fetch for now. A hint for one round, not a promise.
    pub(crate) forced: HashSet<String>,
    /// Fetches that a link or a refresh asked for, by the exact link they were made for. A
    /// request stays until a flight is started or joined that serves it, and is dropped only
    /// there (or when its link ends), never by a round that merely planned it.
    ///
    /// Each request keeps the epoch it was registered at (see [`State::tick`]), so a round that
    /// planned from the database before the request existed does not drop it.
    pub(crate) requests: HashMap<(Target, RequestReason), u64>,
    /// The links that were seen to end, with the epoch at which that was seen. A request that
    /// arrives late for such a link (its command resumed after the unlink) is refused instead of
    /// reviving it. The thread's other links are not affected. A round drops the entries made
    /// before it read the database: the plan it read no longer holds those links.
    ended: HashMap<u64, u64>,
    /// Counts what changes `requests` and `ended`, under this lock.
    epoch: u64,
    /// Head attribution is intentionally process-local (restart means unknown).
    attribution: policy::Attribution,
    /// In-flight log preparation; never a second delivery queue.
    pub(crate) preparing: HashSet<String>,
    /// Attempts are scoped to the notice, policy and reservation generations.
    pub(crate) attempted: HashSet<(String, u64, u64)>,
    /// Children whose inheritance is being resolved.
    pub(crate) resolving: HashSet<String>,
    /// When a pending inheritance is tried again.
    pub(crate) inheritance_due: HashMap<String, Instant>,
    /// The automatic links being checked, by thread and pull request.
    pub(crate) auto_linking: auto_link::AutoLinking,
}

/// Why a fetch was requested for a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RequestReason {
    /// A new link (or revision) has not been fetched yet: it waits until a flight delivers to it.
    InitialLink,
    /// A person asked for an update while no fetch was running: any fetch of the pull request
    /// that starts afterwards serves it, whoever it is for.
    ExplicitRefresh,
}

impl State {
    /// A flight of `key` was started or joined: drops the requests it serves. A refresh is
    /// served by any flight, since none can have started before it (it is registered only
    /// while no flight exists, under this lock). An initial link is served only by a flight that
    /// delivers to that very link.
    pub(crate) fn settle_requests(&mut self, key: &PullRequestKey, flight: &Flight) {
        self.requests.retain(|(target, reason), _| {
            target.key != *key
                || match reason {
                    RequestReason::ExplicitRefresh => false,
                    RequestReason::InitialLink => !flight.covers(target.clone()),
                }
        });
    }

    /// A flight of `key` that is under way takes `interests` and, with them, what it serves.
    pub(crate) fn join_flight(
        &mut self,
        key: &PullRequestKey,
        flight: &Flight,
        interests: Vec<Interest>,
    ) {
        flight.join(interests);
        self.settle_requests(key, flight);
    }

    /// Advances the epoch and returns it.
    pub(crate) fn tick(&mut self) -> u64 {
        self.epoch += 1;
        self.epoch
    }

    /// Registers a request unless its link is already over.
    pub(crate) fn register(&mut self, target: Target, reason: RequestReason) {
        if self.ended.contains_key(&target.link_id) {
            return;
        }
        let epoch = self.tick();
        self.requests.insert((target, reason), epoch);
    }

    /// Asks for the first fetch of a link, unless a flight that is under way already serves it.
    pub(crate) fn request_initial_link(&mut self, target: Target) {
        let covered = self
            .flights
            .get(&target.key)
            .is_some_and(|flight| flight.covers(target.clone()));
        if !covered {
            self.register(target, RequestReason::InitialLink);
        }
    }

    /// Whether any request was made for one of `targets`.
    fn requested(&self, targets: &[Target]) -> bool {
        self.requests
            .keys()
            .any(|(target, _)| targets.contains(target))
    }

    /// A link ended (its unlink is committed): its requests go and a late one is refused.
    fn forget_requests_of(&mut self, link: &storage::pull_requests::PullRequestLink) {
        let ended = Target::of(link);
        self.requests.retain(|(target, _), _| *target != ended);
        let epoch = self.tick();
        self.ended.insert(ended.link_id, epoch);
    }

    /// Applies a plan read from the database after epoch `boundary` was taken: what ended before
    /// the boundary is not in it, and a request made before it is kept only for a link the plan
    /// holds. What was registered since the boundary may belong to a link the plan predates, so
    /// it stays.
    pub(crate) fn settle_plan(&mut self, boundary: u64, live: &HashSet<Target>) {
        self.ended.retain(|_, epoch| *epoch >= boundary);
        self.requests
            .retain(|(target, _), epoch| live.contains(target) || *epoch >= boundary);
    }
}

/// Lifecycle boundaries where tests simulate concurrent changes or await completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Stage {
    /// Numbering a fetch, right before `gh` is started.
    BeginFetch,
    /// The look for a checkout, right before `git` is started.
    Checkout,
    /// The look for the checkout an automatic link's call ran in, right before `git` is started.
    AutoLinkCheckout,
    /// The writer thread has begun an automatic link's transaction and has not yet asked whether
    /// tracking is still on.
    #[cfg(test)]
    AutoLinkApply,
    /// An automatic link has been decided, whatever the outcome, and still holds its place among
    /// the ones in progress.
    #[cfg(test)]
    AutoLinkHeld,
    /// The scheduler has read its plan and has not yet applied it.
    Planned,
    /// A write for a thread is about to run in storage.
    Write,
    /// A flight has sealed its delivery targets, but has not applied its result.
    #[cfg(test)]
    InterestsSealed,
    /// An asynchronous PR preparation has released its single-flight slot.
    #[cfg(test)]
    PrPreparationFinished,
    /// A link is stored and its command has not yet asked for its first fetch.
    #[cfg(test)]
    LinkStored,
    /// A link's first fetch was asked for.
    #[cfg(test)]
    LinkRegistered,
    /// The scheduler found what to start and has not yet registered the flights.
    #[cfg(test)]
    StartPlanned,
    /// The scheduler has decided when to plan next and is about to wait for it.
    #[cfg(test)]
    RoundDecided,
}

#[cfg(test)]
struct StageGate {
    arrived: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

pub(crate) struct Inner {
    pub(crate) producers: crate::producer::ProducerGate,
    pub(crate) storage: StorageHandle,
    pub(crate) source: Arc<dyn PullRequestSource>,
    pub(crate) logs: Arc<dyn super::PullRequestLogSource>,
    delivery: Arc<dyn PrNoticeDelivery>,
    pub(crate) env: Arc<dyn ThreadEnvironment>,
    pub(crate) bus: Arc<EventBus>,
    pub(crate) clock: Arc<dyn WallClock>,
    pub(crate) settings: watch::Sender<PullRequestsConfig>,
    pub(crate) wake: Notify,
    /// How many times the global auto fix switch changed. The scheduler announces a change it
    /// has not announced yet, so one that happens before its first round, or that is undone
    /// while it works, is not lost.
    pub(crate) auto_fix_switch_changes: AtomicU64,
    pub(crate) state: Mutex<State>,
    pub(crate) shutdown: watch::Sender<bool>,
    tasks: tasks::ServiceTasks,
    #[cfg(test)]
    pub(crate) stage_hooks: Mutex<HashMap<Stage, Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    stage_gates: Mutex<HashMap<Stage, StageGate>>,
    /// How many automatic link tasks were started and how many have ended (their place released).
    #[cfg(test)]
    pub(crate) auto_link_tasks: watch::Sender<(u64, u64)>,
}

impl Inner {
    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Runs blocking work (storage and registry calls, git) off the async threads. Tests run it
    /// inline: a paused clock must not advance while such work is outstanding.
    pub(crate) async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, PullRequestError> {
        #[cfg(test)]
        {
            Ok(work())
        }
        #[cfg(not(test))]
        {
            tokio::task::spawn_blocking(work)
                .await
                .map_err(|error| PullRequestError::Storage(StorageError::Io(error.to_string())))
        }
    }

    /// [`Self::blocking`] that a test can interrupt at `stage` before the work runs.
    #[cfg(test)]
    pub(crate) async fn blocking_at<T: Send + 'static>(
        &self,
        stage: Stage,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, PullRequestError> {
        self.run_stage_hook(stage);
        self.blocking(work).await
    }

    /// Runs the hook a test registered for `stage`, once.
    #[cfg(test)]
    pub(crate) fn run_stage_hook(&self, stage: Stage) {
        let hook = self.stage_hooks.lock().unwrap().remove(&stage);
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(test)]
    async fn wait_at_stage(&self, stage: Stage) {
        let gate = self.stage_gates.lock().unwrap().remove(&stage);
        if let Some(gate) = gate {
            let _ = gate.arrived.send(());
            let _ = gate.release.await;
        }
    }

    #[cfg(not(test))]
    pub(crate) fn run_stage_hook(&self, _stage: Stage) {}

    #[cfg(not(test))]
    pub(crate) async fn blocking_at<T: Send + 'static>(
        &self,
        _stage: Stage,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, PullRequestError> {
        self.blocking(work).await
    }

    pub(crate) fn config(&self) -> PullRequestsConfig {
        *self.settings.borrow()
    }

    /// The last look before `gh` is started: tracking is on *now* and the service is not
    /// shutting down. It is synchronous, so nothing can happen between it and the start of the
    /// process; callers must not await between this and the launch.
    pub(crate) fn may_launch(&self) -> bool {
        self.config().enabled && !*self.shutdown.borrow()
    }

    pub(crate) fn enabled(&self) -> Result<PullRequestsConfig, PullRequestError> {
        let config = self.config();
        if config.enabled && !*self.shutdown.borrow() {
            Ok(config)
        } else {
            Err(PullRequestError::Disabled)
        }
    }

    pub(crate) fn emit(&self, event: PullRequestEvent) {
        self.bus.emit(Event::new(event));
    }

    pub(crate) fn force(&self, thread_id: &str) {
        self.lock().forced.insert(thread_id.to_owned());
        self.wake.notify_one();
    }

    /// Pins the parent's active link for `child_thread_id`. Blocks on the database.
    pub(crate) fn pin_inheritance(
        &self,
        parent_thread_id: &str,
        child_thread_id: &str,
        kind: DerivedThreadKind,
    ) -> Result<InheritanceScheduling, PullRequestError> {
        if self.enabled().is_err() {
            return Ok(InheritanceScheduling::Disabled);
        }
        if kind == DerivedThreadKind::Lane {
            return Ok(InheritanceScheduling::Lane);
        }
        // One transaction reads the parent's link and stores the row, so a parent that relinks at
        // this moment is pinned to its old link or its new one, never to neither.
        let pinned = self.storage.pin_pull_request_inheritance(
            child_thread_id,
            parent_thread_id,
            self.clock.now_ns(),
        );
        let record = match pinned {
            Ok(Some(record)) => record,
            Ok(None) => return Ok(InheritanceScheduling::NoParentLink),
            Err(StorageError::PullRequest(PullRequestRejection::LaneThread)) => {
                return Ok(InheritanceScheduling::Lane);
            }
            Err(error) => return Err(error.into()),
        };
        self.wake.notify_one();
        Ok(InheritanceScheduling::Scheduled(Box::new(record)))
    }

    pub(crate) fn reference(key: &PullRequestKey) -> PullRequestRef {
        PullRequestRef {
            provider: key.provider.as_str().to_owned(),
            host: key.host.clone(),
            repository: key.repository.clone(),
            number: key.number,
        }
    }

    /// Runs a short write (storage, plus the event that announces it) off the async threads.
    /// The event follows the write in the same closure, so a reader that sees the event finds
    /// the change stored. Never hold it across a wait for `gh` or `git`.
    pub(crate) async fn write<T: Send + 'static>(
        &self,
        write: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, PullRequestError> {
        self.blocking_at(Stage::Write, write).await
    }

    pub(crate) async fn link_key(
        &self,
        thread_id: &str,
        key: PullRequestKey,
        expected_revision: u64,
        confirmed: Option<PullRequestCandidate>,
    ) -> Result<LinkReceipt, PullRequestError> {
        self.enabled()?;
        let (storage, bus, thread) = (
            self.storage.clone(),
            Arc::clone(&self.bus),
            thread_id.to_owned(),
        );
        let request = LinkPullRequest {
            thread_id: thread_id.to_owned(),
            key,
            expected_revision,
            at_ns: self.clock.now_ns(),
        };
        let receipt = self
            .write(move || -> Result<LinkReceipt, StorageError> {
                let receipt = storage.link_pull_request(request)?;
                if receipt.changed {
                    let seq = storage
                        .next_pull_request_transition(&thread, receipt.link.link_revision)?;
                    if let Some(old) = &receipt.superseded {
                        bus.emit(Event::new(PullRequestEvent::Unlinked {
                            thread_id: thread.clone(),
                            link_revision: old.link_revision,
                            transition_seq: seq,
                            pull_request: Self::reference(&old.key),
                            reason: event_bus::PullRequestLinkEnd::Relinked,
                        }));
                    }
                    bus.emit(Event::new(PullRequestEvent::Linked {
                        thread_id: thread,
                        link_revision: receipt.link.link_revision,
                        transition_seq: seq,
                        pull_request: Self::reference(&receipt.link.key),
                        origin: event_bus::PullRequestLinkOrigin::Explicit,
                    }));
                }
                // Announced inside the same write, after it is stored.
                if let Some(candidate) = &confirmed {
                    Self::announce_candidate(
                        &storage,
                        &bus,
                        &receipt.link.thread_id,
                        candidate,
                        event_bus::PullRequestCandidateState::Confirmed,
                    )?;
                }
                Ok(receipt)
            })
            .await??;
        #[cfg(test)]
        self.wait_at_stage(Stage::LinkStored).await;
        {
            let mut state = self.lock();
            let link = &receipt.link;
            if let Some(old) = &receipt.superseded {
                state.forget_requests_of(old);
                state.attribution.forget(thread_id, old.link_revision);
            }
            if receipt.changed {
                state.attribution.linked(thread_id, link.link_revision);
            }
            // A round can see the stored link before this command resumes. If its flight
            // already serves this link, don't queue another fetch that could outlive it.
            state.request_initial_link(Target::of(link));
        }
        self.wake.notify_one();
        #[cfg(test)]
        self.wait_at_stage(Stage::LinkRegistered).await;
        Ok(receipt)
    }

    pub(crate) async fn thread_state(
        &self,
        thread_id: &str,
    ) -> Result<storage::pull_requests::ThreadPullRequestState, PullRequestError> {
        let (storage, thread) = (self.storage.clone(), thread_id.to_owned());
        Ok(self
            .blocking(move || storage.pull_request_thread_state(&thread))
            .await??)
    }

    async fn candidates(
        &self,
        thread_id: &str,
    ) -> Result<Vec<PullRequestCandidate>, PullRequestError> {
        let (storage, thread) = (self.storage.clone(), thread_id.to_owned());
        Ok(self
            .blocking(move || storage.pull_request_candidates(&thread, None))
            .await??)
    }

    /// Publishes a candidate decision with the thread's current revision and sequence. Called
    /// inside a write, after the decision is stored.
    fn announce_candidate(
        storage: &StorageHandle,
        bus: &EventBus,
        thread_id: &str,
        candidate: &PullRequestCandidate,
        state: event_bus::PullRequestCandidateState,
    ) -> Result<(), StorageError> {
        let current = storage.pull_request_thread_state(thread_id)?;
        bus.emit(Event::new(PullRequestEvent::CandidateChanged {
            thread_id: thread_id.to_owned(),
            link_revision: current.lifecycle_revision,
            transition_seq: current.transition_seq,
            pull_request: Self::reference(&candidate.key),
            candidate_id: candidate.candidate_id,
            state,
        }));
        Ok(())
    }

    /// The review's view of a thread, from the database only.
    async fn review_of_thread(
        &self,
        thread_id: &str,
        config: PullRequestsConfig,
    ) -> Result<ReviewLookup, PullRequestError> {
        let state = self.thread_state(thread_id).await?;
        let Some(link) = state.primary().cloned() else {
            return Ok(ReviewLookup::NotLinked);
        };
        let (storage, key) = (self.storage.clone(), link.key.clone());
        let (head_storage, head_thread) = (self.storage.clone(), thread_id.to_owned());
        let head_revision = link.link_revision;
        let local_head = self
            .blocking(move || head_storage.pull_request_local_head(&head_thread, head_revision))
            .await??;
        let snapshot = self
            .blocking(move || storage.pull_request_snapshot(&key))
            .await??;
        let now_ns = self.clock.now_ns();
        let (facts, fetched_at_ns, last_failure) = match snapshot {
            Some(snapshot) => (
                snapshot.facts,
                snapshot.fetched_at_ns,
                snapshot.last_attempt.and_then(|attempt| attempt.failure),
            ),
            None => (None, None, None),
        };
        let age = fetched_at_ns
            .map(|at| Duration::from_nanos(u64::try_from(now_ns.saturating_sub(at)).unwrap_or(0)));
        let max_age = Duration::from_secs(config.review_max_age_seconds);
        let freshness = if facts.is_none() {
            Freshness::Stale(StaleReason::NoFacts)
        } else if last_failure.is_some() {
            Freshness::Stale(StaleReason::LastFetchFailed)
        } else if config.review_max_age_seconds == 0 || age.is_none_or(|age| age > max_age) {
            Freshness::Stale(StaleReason::TooOld)
        } else {
            Freshness::Fresh
        };
        Ok(ReviewLookup::Linked(Box::new(ReviewPullRequest {
            thread_id: thread_id.to_owned(),
            link,
            facts,
            fetched_at_ns,
            age,
            freshness,
            last_failure,
            local_head,
        })))
    }
}

struct TaskGuard(Arc<Inner>);

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.0.shutdown.send_replace(true);
    }
}

/// Tracks the pull requests of threads. Cheap to clone; the background tasks stop when the
/// last clone is dropped.
#[derive(Clone)]
pub struct PullRequestService {
    inner: Arc<Inner>,
    _guard: Arc<TaskGuard>,
}

impl PullRequestService {
    /// Builds the service and starts its tasks (the scheduler and the output observer).
    /// Must be called inside a Tokio runtime. While `settings.enabled` is false the tasks
    /// idle: nothing is fetched, no `gh` or `git` runs, and nothing is observed.
    ///
    /// # Errors
    /// The settings are outside their documented ranges.
    pub fn start(parts: ServiceParts) -> Result<Self, config::ConfigError> {
        Self::start_with_log_source(parts, Arc::new(super::GhLogSource::new()))
    }

    /// Starts tracking with an injectable bounded log source.
    ///
    /// # Errors
    /// Invalid settings.
    pub fn start_with_log_source(
        parts: ServiceParts,
        logs: Arc<dyn super::PullRequestLogSource>,
    ) -> Result<Self, config::ConfigError> {
        Self::start_with_notice_delivery(parts, logs, Arc::new(NoNoticeDelivery))
    }

    /// Starts tracking with bounded logs and shared-outbox wake/Resume integration.
    ///
    /// # Errors
    /// Invalid settings.
    pub fn start_with_notice_delivery(
        parts: ServiceParts,
        logs: Arc<dyn super::PullRequestLogSource>,
        delivery: Arc<dyn PrNoticeDelivery>,
    ) -> Result<Self, config::ConfigError> {
        parts.settings.validate()?;
        let (settings, _) = watch::channel(parts.settings);
        let (shutdown, _) = watch::channel(false);
        let inner = Arc::new(Inner {
            producers: Default::default(),
            storage: parts.storage,
            source: parts.source,
            logs,
            delivery,
            env: parts.environment,
            bus: parts.bus,
            clock: parts.clock,
            settings,
            wake: Notify::new(),
            auto_fix_switch_changes: AtomicU64::new(0),
            state: Mutex::new(State::default()),
            shutdown,
            tasks: tasks::ServiceTasks::default(),
            #[cfg(test)]
            stage_hooks: Mutex::default(),
            #[cfg(test)]
            stage_gates: Mutex::default(),
            #[cfg(test)]
            auto_link_tasks: watch::channel((0, 0)).0,
        });
        let receiver = inner.bus.subscribe();
        let resumes = inner.delivery.subscribe_resumes();
        inner
            .tasks
            .spawn(coordinator::observe_resumes(Arc::clone(&inner), resumes));
        inner.tasks.spawn(scheduler::run(Arc::clone(&inner)));
        inner
            .tasks
            .spawn(observer::run(Arc::clone(&inner), receiver));
        Ok(Self {
            _guard: Arc::new(TaskGuard(Arc::clone(&inner))),
            inner,
        })
    }

    /// Replaces the settings. Takes effect at once: the scheduler re-plans, a disabled service
    /// starts no further fetch.
    ///
    /// # Errors
    /// The settings are outside their documented ranges (nothing changes).
    pub fn update_settings(&self, settings: PullRequestsConfig) -> Result<(), config::ConfigError> {
        settings.validate()?;
        let previous = self.inner.config();
        if (!previous.auto_fix_enabled && settings.auto_fix_enabled)
            || (!previous.enabled && settings.enabled)
        {
            self.inner.lock().attempted.clear();
        }
        let mut switch_changed = false;
        self.inner.settings.send_if_modified(|current| {
            switch_changed = current.auto_fix_enabled != settings.auto_fix_enabled;
            *current = settings;
            true
        });
        if switch_changed {
            self.inner
                .auto_fix_switch_changes
                .fetch_add(1, Ordering::SeqCst);
        }
        self.inner.wake.notify_one();
        Ok(())
    }

    /// The settings in force.
    #[must_use]
    pub fn settings(&self) -> PullRequestsConfig {
        self.inner.config()
    }

    /// Tells the scheduler that something it plans from changed: a thread was archived or
    /// restored, or a thread was deleted. Cheap and idempotent.
    pub fn notify_changed(&self) {
        self.inner.wake.notify_one();
    }

    /// Links `thread_id` to the pull request named by `locator` (a github.com URL or
    /// `owner/repo#123`). `expected_revision` is the lifecycle revision the caller read, so
    /// a decision made meanwhile is never overwritten. The pull request is fetched soon after.
    ///
    /// # Errors
    /// [`PullRequestError::Disabled`], [`PullRequestError::Locator`],
    /// [`PullRequestError::StaleRevision`], storage errors.
    pub async fn link(
        &self,
        thread_id: &str,
        locator: &str,
        expected_revision: u64,
    ) -> Result<LinkReceipt, PullRequestError> {
        let key = parse_locator(locator)?;
        self.inner
            .link_key(thread_id, key, expected_revision, None)
            .await
    }

    /// Ends one link of the thread. `link_revision` names it; without it, a thread with several
    /// links is refused. `expected_revision` is the lifecycle revision the caller read; a link
    /// made after that is never erased. The pull request stays tracked for every other
    /// thread that links it, the thread's other links go on, and a fetch under way is not
    /// cancelled.
    ///
    /// # Errors
    /// As [`Self::link`], and [`PullRequestError::NotLinked`].
    pub async fn unlink(
        &self,
        thread_id: &str,
        expected_revision: u64,
        link_revision: Option<u64>,
    ) -> Result<UnlinkReceipt, PullRequestError> {
        let inner = &self.inner;
        inner.enabled()?;
        let (storage, bus, thread, at_ns) = (
            inner.storage.clone(),
            Arc::clone(&inner.bus),
            thread_id.to_owned(),
            inner.clock.now_ns(),
        );
        let receipt = inner
            .write(move || -> Result<UnlinkReceipt, StorageError> {
                let receipt = storage.unlink_pull_request(
                    &thread,
                    expected_revision,
                    link_revision,
                    at_ns,
                )?;
                if let Some(ended) = &receipt.ended {
                    let state = storage.pull_request_thread_state(&thread)?;
                    bus.emit(Event::new(PullRequestEvent::Unlinked {
                        thread_id: thread,
                        link_revision: ended.link_revision,
                        transition_seq: state.transition_seq,
                        pull_request: Inner::reference(&ended.key),
                        reason: event_bus::PullRequestLinkEnd::Unlinked,
                    }));
                }
                Ok(receipt)
            })
            .await??;
        if let Some(ended) = &receipt.ended {
            let mut state = inner.lock();
            state.forget_requests_of(ended);
            state.attribution.forget(thread_id, ended.link_revision);
        }
        inner.wake.notify_one();
        Ok(receipt)
    }

    /// Asks for a fetch of the thread's pull requests now (the "update" operation): the one
    /// `link_revision` names, or every active link without it. Returns once the request is
    /// registered; the result arrives as stored facts and an event. Requests during an existing
    /// fetch coalesce into one follow-up after it, never into its old result. A pull request
    /// whose polling stopped (merged or closed) is fetched again and resumes polling when it
    /// is found open.
    ///
    /// # Errors
    /// As [`Self::link`], and [`PullRequestError::NotLinked`].
    pub async fn refresh(
        &self,
        thread_id: &str,
        link_revision: Option<u64>,
    ) -> Result<(), PullRequestError> {
        let inner = &self.inner;
        inner.enabled()?;
        let state = inner.thread_state(thread_id).await?;
        let links: Vec<_> = match link_revision {
            Some(revision) => state.link_at(revision).cloned().into_iter().collect(),
            None => state.active_links.clone(),
        };
        if links.is_empty() {
            return Err(PullRequestError::NotLinked);
        }
        {
            let mut state = inner.lock();
            for link in &links {
                if let Some(flight) = state.flights.get(&link.key) {
                    flight.request_refresh(Target::of(link));
                } else {
                    state.register(Target::of(link), RequestReason::ExplicitRefresh);
                }
            }
        }
        inner.wake.notify_one();
        Ok(())
    }

    /// Ignores a candidate chip. A decided candidate is not shown again, not even after an
    /// Unlink. The write and its event are done together.
    ///
    /// # Errors
    /// [`PullRequestError::Disabled`], [`PullRequestError::CandidateNotFound`], storage errors.
    pub async fn dismiss_candidate(
        &self,
        thread_id: &str,
        candidate_id: u64,
    ) -> Result<PullRequestCandidate, PullRequestError> {
        let inner = &self.inner;
        inner.enabled()?;
        let before = inner
            .candidates(thread_id)
            .await?
            .into_iter()
            .find(|candidate| candidate.candidate_id == candidate_id)
            .ok_or(PullRequestError::CandidateNotFound)?;
        let (storage, bus, thread, at_ns) = (
            inner.storage.clone(),
            Arc::clone(&inner.bus),
            thread_id.to_owned(),
            inner.clock.now_ns(),
        );
        let after = inner
            .write(move || -> Result<PullRequestCandidate, StorageError> {
                let after = storage.dismiss_pull_request_candidate(&thread, candidate_id, at_ns)?;
                if before.state == CandidateState::Presented
                    && after.state == CandidateState::Dismissed
                {
                    Inner::announce_candidate(
                        &storage,
                        &bus,
                        &thread,
                        &after,
                        event_bus::PullRequestCandidateState::Dismissed,
                    )?;
                }
                Ok(after)
            })
            .await??;
        Ok(after)
    }

    /// Links the thread to a presented candidate (one click on its chip).
    ///
    /// # Errors
    /// As [`Self::link`], and [`PullRequestError::CandidateNotFound`] for a candidate that is
    /// not presented any more.
    pub async fn confirm_candidate(
        &self,
        thread_id: &str,
        candidate_id: u64,
        expected_revision: u64,
    ) -> Result<LinkReceipt, PullRequestError> {
        let inner = &self.inner;
        inner.enabled()?;
        let candidate = inner
            .candidates(thread_id)
            .await?
            .into_iter()
            .find(|candidate| {
                candidate.candidate_id == candidate_id
                    && candidate.state == CandidateState::Presented
            })
            .ok_or(PullRequestError::CandidateNotFound)?;
        inner
            .link_key(
                thread_id,
                candidate.key.clone(),
                expected_revision,
                Some(candidate),
            )
            .await
    }

    /// Records that `child_thread_id`, derived from `parent_thread_id`, may take the parent's
    /// active link once the pull request is confirmed open. The parent's link is pinned **now**:
    /// whatever the parent does afterwards (unlink, relink) does not change which pull request the
    /// child may take. Idempotent; a lane never inherits. The scheduler resolves it in the
    /// background (see [`Self::resolve_inheritance`]).
    ///
    /// # Errors
    /// Storage errors.
    pub async fn inherit(
        &self,
        parent_thread_id: &str,
        child_thread_id: &str,
        kind: DerivedThreadKind,
    ) -> Result<InheritanceScheduling, PullRequestError> {
        let (inner, parent, child) = (
            Arc::clone(&self.inner),
            parent_thread_id.to_owned(),
            child_thread_id.to_owned(),
        );
        self.inner
            .blocking(move || inner.pin_inheritance(&parent, &child, kind))
            .await?
    }

    /// [`Self::inherit`] for synchronous code that creates the child (an escalation): the link
    /// is pinned before this returns, in the path that makes the child. It blocks briefly on the
    /// database and starts no process; only the confirmation that the pull request is open is
    /// left to the background.
    ///
    /// # Errors
    /// Storage errors.
    pub fn inherit_now(
        &self,
        parent_thread_id: &str,
        child_thread_id: &str,
        kind: DerivedThreadKind,
    ) -> Result<InheritanceScheduling, PullRequestError> {
        self.inner
            .pin_inheritance(parent_thread_id, child_thread_id, kind)
    }

    /// Tries to apply the pending inheritance of `child_thread_id` now: confirms the pull
    /// request is open with a fetch, then lets storage decide (applied, skipped because it is
    /// merged or closed, or still pending). An unconfirmed inheritance stays pending.
    ///
    /// # Errors
    /// [`PullRequestError::Fetch`] when the fetch failed (the attempt is counted, the
    /// inheritance stays pending).
    pub async fn resolve_inheritance(
        &self,
        child_thread_id: &str,
    ) -> Result<InheritanceResolution, PullRequestError> {
        self.inner.enabled()?;
        self.inner.resolve_child(child_thread_id.to_owned()).await
    }

    /// What the review reads about the thread of `run_id`. Reads the database only: it starts
    /// no `gh`, no `git` and no process. Use it when the review must not wait.
    ///
    /// # Errors
    /// Storage errors.
    pub async fn snapshot_for_review(
        &self,
        run_id: &str,
    ) -> Result<ReviewLookup, PullRequestError> {
        let config = self.inner.config();
        if !config.enabled {
            return Ok(ReviewLookup::Disabled);
        }
        if !config.include_in_review {
            return Ok(ReviewLookup::NotIncluded);
        }
        let (env, run) = (Arc::clone(&self.inner.env), run_id.to_owned());
        let Some(thread) = self.inner.blocking(move || env.thread_of_run(&run)).await? else {
            return Ok(ReviewLookup::NotLinked);
        };
        self.inner.review_of_thread(&thread, config).await
    }

    /// The thread's lifecycle revision (it moves on every Link and Unlink, whether or not the
    /// thread has an active link), for the thread of `run_id`. `None` when the review would see
    /// no pull request item at all: tracking or review input is off, or the run is in no thread.
    ///
    /// A review reads this *before* its facts and checks it again after its verdict, so a link
    /// that came and went in between is noticed. Reads the database only.
    ///
    /// # Errors
    /// Storage errors.
    pub async fn review_lifecycle_revision(
        &self,
        run_id: &str,
    ) -> Result<Option<u64>, PullRequestError> {
        let config = self.inner.config();
        if !config.enabled || !config.include_in_review {
            return Ok(None);
        }
        let (env, run) = (Arc::clone(&self.inner.env), run_id.to_owned());
        let Some(thread) = self.inner.blocking(move || env.thread_of_run(&run)).await? else {
            return Ok(None);
        };
        Ok(Some(
            self.inner.thread_state(&thread).await?.lifecycle_revision,
        ))
    }

    /// [`Self::snapshot_for_review`], first fetching when the stored facts are older than
    /// `review_max_age_seconds` (or failed or missing). The
    /// wait is bounded by `review_refresh_timeout_seconds`; a fetch that runs longer goes on
    /// for the tracker, and the review proceeds with what is stored, marked stale.
    ///
    /// # Errors
    /// Storage errors.
    pub async fn refresh_for_review(&self, run_id: &str) -> Result<ReviewSupply, PullRequestError> {
        let inner = &self.inner;
        let config = inner.config();
        let lookup = self.snapshot_for_review(run_id).await?;
        let ReviewLookup::Linked(review) = &lookup else {
            return Ok(ReviewSupply {
                lookup,
                refresh: ReviewRefresh::NotNeeded,
            });
        };
        if review.freshness == Freshness::Fresh {
            return Ok(ReviewSupply {
                lookup,
                refresh: ReviewRefresh::NotNeeded,
            });
        }
        let target = Target {
            thread_id: review.thread_id.clone(),
            key: review.link.key.clone(),
            link_id: review.link.link_id,
            link_revision: review.link.link_revision,
        };
        let flight = inner.start_or_join(review.link.key.clone(), vec![Interest::Thread(target)]);
        let waited = tokio::time::timeout(
            Duration::from_secs(config.review_refresh_timeout_seconds),
            flight.wait(),
        )
        .await;
        let refresh = match waited {
            Err(_) => ReviewRefresh::TimedOut,
            Ok(FlightOutcome::Committed { .. }) => ReviewRefresh::Refreshed,
            Ok(FlightOutcome::Failed { .. } | FlightOutcome::StorageFailed(_)) => {
                ReviewRefresh::FetchFailed
            }
            Ok(FlightOutcome::Discarded) => ReviewRefresh::Unavailable,
        };
        let lookup = self.snapshot_for_review(run_id).await?;
        Ok(ReviewSupply { lookup, refresh })
    }

    /// Stops the background tasks now (they also stop when the last clone is dropped).
    pub fn producer_gate(&self) -> crate::producer::ProducerGate {
        self.inner.producers.clone()
    }

    pub fn shutdown(&self) {
        self.inner.shutdown.send_replace(true);
    }

    /// Stops producers and awaits every scheduler, observer, fetch, inheritance and
    /// notice task, including storage work already in progress. Call before closing storage.
    pub async fn shutdown_and_drain(&self) -> Result<(), tokio::task::JoinError> {
        self.shutdown();
        self.inner.tasks.drain().await
    }

    #[cfg(test)]
    pub(crate) fn inner(&self) -> &Arc<Inner> {
        &self.inner
    }
}

#[cfg(test)]
mod tests;
