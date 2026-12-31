//! Learning at the boundaries of a conversation that does not end: a lane close and a
//! long idle.
//!
//! A request is evaluated on its own task, never on the run's wait loop and never under
//! a lock: the cheap checks that need no message come first (settings, an unfinished job
//! of the same source, the shared daily quota), and a message body is read only for what
//! progress shows to be new. What a pass takes is recorded as seen in the transaction
//! that admits its job, so the next pass offers only what happened since.
//!
//! The lessons that come out follow the same path as every other learning job: a
//! separate Reviewer must approve before a lesson is promoted, and nothing here prepares,
//! authenticates or sends an issue.
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use event_bus::event::diagnostic_codes;
use tokio::sync::{Notify, broadcast, watch};

use crate::learning::SourceSnapshot;
use crate::learning_jobs::{AdmitRequest, LearningAdmission};
use crate::runtime::lock_runs;
use crate::{AgentRunPhase, AgentRuntime, RunConfig, RunId, WaitingObservation};

/// How long a conversation root must stay idle, with nothing running below it, before
/// its history is learned from. Long enough that a short exchange costs nothing, and
/// unrelated to any cache lifetime, learning deadline or success criterion.
pub const IDLE_DEBOUNCE: Duration = Duration::from_secs(10 * 60);

const MAX_ATTEMPTS: usize = 3;

const BOUNDARY_PROMPT: &str = "Learning pass over a conversation that is still open. The \
source snapshot holds only the messages added or changed since the previous pass; \
earlier context is intentionally absent, so propose a lesson only when this evidence \
supports it. Completion of the work is not established.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundaryTrigger {
    /// The root stayed idle for [`IDLE_DEBOUNCE`].
    Idle,
    /// A lane was closed; the identity of that close.
    Close { close_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundarySkip {
    /// Self improvement, lesson collection or the boundary option is off.
    Disabled,
    /// No learning route is configured.
    NoRoute,
    NotEligible,
    /// The project the conversation belongs to could not be established, so no lesson
    /// can be filed under the right one.
    NoProject,
    /// The shared daily admission quota is spent.
    Quota,
    /// Nothing was added or changed since the last pass.
    NoChange,
    /// The selected evidence, or a request for this root, was already handled.
    Duplicate,
    /// The root continues earlier history that could not be matched. It was recorded
    /// as seen, and learning resumes from what is added later.
    Baseline,
    /// The new messages hold nothing a lesson can cite.
    NoEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundaryCancel {
    NewInput,
    Superseded,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundaryOutcome {
    /// Waiting: for a debounce, for the root's descendants or for an earlier job.
    Pending,
    Admitted {
        task_id: String,
    },
    Skipped(BoundarySkip),
    Cancelled(BoundaryCancel),
    Failed(&'static str),
}

impl BoundaryOutcome {
    pub(crate) fn is_final(&self) -> bool {
        !matches!(self, Self::Pending)
    }
}

#[derive(Debug, Clone)]
pub struct BoundaryRequest {
    pub root: RunId,
    pub thread_id: String,
    pub trigger: BoundaryTrigger,
}

#[derive(Debug, Clone)]
pub struct BoundaryResult {
    pub request_id: String,
    pub root: RunId,
    pub trigger: BoundaryTrigger,
    pub outcome: BoundaryOutcome,
}

/// Cancels a request that has not been admitted yet.
#[derive(Default)]
pub struct BoundaryCancelToken {
    fence: Arc<storage::learning_jobs::AdmissionFence>,
    notify: Notify,
}

impl BoundaryCancelToken {
    pub fn cancel(&self) {
        self.fence.cancel();
        self.notify.notify_waiters();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.fence.is_cancelled()
    }

    /// What the storage writer holds across an admission's commit, so that this token's cancel
    /// and that commit are ordered: see `storage::learning_jobs::AdmissionFence`.
    pub(crate) fn fence(&self) -> Arc<storage::learning_jobs::AdmissionFence> {
        Arc::clone(&self.fence)
    }
}

pub struct BoundaryHandle {
    pub request_id: String,
    pub cancel: Arc<BoundaryCancelToken>,
    pub outcome: watch::Receiver<BoundaryOutcome>,
}

struct Active {
    close: bool,
    cancel: Arc<BoundaryCancelToken>,
}

pub(crate) struct BoundaryState {
    results: broadcast::Sender<BoundaryResult>,
    active: Mutex<HashMap<RunId, Active>>,
    /// Message-reading plans made, so a test can see that a skip read nothing.
    plans: AtomicUsize,
    /// Holds the next request before it touches storage: (arrived, release).
    #[cfg(test)]
    pub(crate) hold: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    /// Told each time a request finds a job of its source still open and waits for it.
    #[cfg(test)]
    pub(crate) busy: Notify,
    /// Holds the next Done pass just before it freezes its evidence: (arrived, release).
    #[cfg(test)]
    pub(crate) done_hold: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    /// Holds the next pass between its last cancel check and its admission: both sides wait
    /// twice, once to meet and once to part.
    #[cfg(test)]
    pub(crate) admit_hold: Mutex<Option<Arc<std::sync::Barrier>>>,
    /// Holds the next admission inside the storage writer, after its last write and before
    /// the commit: both sides wait twice, once to meet and once to part.
    #[cfg(test)]
    pub(crate) commit_hold: Mutex<Option<Arc<std::sync::Barrier>>>,
}

impl Default for BoundaryState {
    fn default() -> Self {
        Self {
            results: broadcast::channel(64).0,
            active: Mutex::default(),
            plans: AtomicUsize::new(0),
            #[cfg(test)]
            hold: Mutex::default(),
            #[cfg(test)]
            busy: Notify::new(),
            #[cfg(test)]
            done_hold: Mutex::default(),
            #[cfg(test)]
            admit_hold: Mutex::default(),
            #[cfg(test)]
            commit_hold: Mutex::default(),
        }
    }
}

/// What a root's descendants are doing, for deciding whether it is idle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DescendantState {
    /// Something below the root is working or waiting for something other than its next input.
    pub(crate) busy: bool,
    /// Changes whenever a live descendant starts, stops, changes state or adds messages.
    pub(crate) fingerprint: Vec<(RunId, AgentRunPhase, Option<WaitingObservation>, usize)>,
}

enum Step {
    Busy,
    Retry,
    Done(BoundaryOutcome),
    Admitted(Box<Admitted>),
}

struct Admitted {
    task_id: String,
    project: String,
    snapshot: Arc<SourceSnapshot>,
}

impl AgentRuntime {
    /// Every final outcome of a boundary request, in the order they happen.
    pub fn subscribe_boundary_results(&self) -> broadcast::Receiver<BoundaryResult> {
        self.shared.boundary.results.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn boundary_plans_for_test(&self) -> usize {
        self.shared.boundary.plans.load(Ordering::SeqCst)
    }

    /// Whether a root may be learned from at a boundary: a live root must be a parentless,
    /// non-internal conversation. A root that is no longer live (a closed lane) is judged
    /// by its saved state when the request runs.
    pub(crate) fn boundary_root_eligible(&self, root: RunId) -> bool {
        // An intake conversation holds outside text under its own rules and is never
        // learned from, live or saved.
        let live = lock_runs(&self.shared.runs).get(&root).map(|entry| {
            entry.parent.is_none()
                && !entry.config.learning_internal
                && !entry.config.purpose.is_intake()
        });
        // The run table is released before the saved state is read.
        match live {
            Some(eligible) => eligible,
            None => self.saved_intake_marker_kind(root) == Ok(None),
        }
    }

    /// Whether a root has descendants that are not simply waiting for their next input.
    /// A descendant that finished its turn and waits is not busy.
    pub(crate) fn boundary_descendants(&self, root: RunId) -> DescendantState {
        let live = self.live_descendants(root);
        let runs = lock_runs(&self.shared.runs);
        let mut busy = false;
        let mut fingerprint = Vec::with_capacity(live.len());
        for id in live {
            match runs.get(&id) {
                Some(entry) => {
                    let phase = *entry.phase_rx.borrow();
                    let waiting = (phase == AgentRunPhase::Waiting)
                        .then_some(entry.waiting)
                        .flatten();
                    busy |= !(phase == AgentRunPhase::Waiting
                        && waiting == Some(WaitingObservation::TurnCompleted));
                    fingerprint.push((id, phase, waiting, *entry.message_count_rx.borrow()));
                }
                None => {
                    busy = true;
                    fingerprint.push((id, AgentRunPhase::Pending, None, 0));
                }
            }
        }
        DescendantState { busy, fingerprint }
    }

    /// Start learning from a conversation boundary. Returns at once; the request runs on
    /// its own task and reports through the returned handle and
    /// [`Self::subscribe_boundary_results`]. `None` when nothing could be started.
    pub fn request_boundary_learning(&self, request: BoundaryRequest) -> Option<BoundaryHandle> {
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let close = matches!(request.trigger, BoundaryTrigger::Close { .. });
        let cancel = Arc::new(BoundaryCancelToken::default());
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce).ok()?;
        let request_id = format!("boundary-request-{:016x}", u64::from_le_bytes(nonce));
        {
            let mut active = self
                .shared
                .boundary
                .active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = active.get(&request.root) {
                if existing.close || !close {
                    // One request per root at a time; the one waiting will look again.
                    return None;
                }
                // A close does not wait for the idle period and stands in for it.
                existing.cancel.cancel();
            }
            active.insert(
                request.root,
                Active {
                    close,
                    cancel: Arc::clone(&cancel),
                },
            );
        }
        let (outcome, receiver) = watch::channel(BoundaryOutcome::Pending);
        let weak = Arc::downgrade(&self.shared);
        let task = (request_id.clone(), cancel.clone());
        handle.spawn(async move {
            let (request_id, cancel) = task;
            let result = evaluate(&weak, &request, &cancel).await;
            let Some(runtime) = AgentRuntime::from_weak(&weak) else {
                let _ = outcome.send(result);
                return;
            };
            runtime.finish_boundary(&request_id, &request, &cancel, result, &outcome);
        });
        Some(BoundaryHandle {
            request_id,
            cancel,
            outcome: receiver,
        })
    }

    fn finish_boundary(
        &self,
        request_id: &str,
        request: &BoundaryRequest,
        cancel: &Arc<BoundaryCancelToken>,
        outcome: BoundaryOutcome,
        sink: &watch::Sender<BoundaryOutcome>,
    ) {
        debug_assert!(outcome.is_final());
        {
            let mut active = self
                .shared
                .boundary
                .active
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if active
                .get(&request.root)
                .is_some_and(|current| Arc::ptr_eq(&current.cancel, cancel))
            {
                active.remove(&request.root);
            }
        }
        if let BoundaryOutcome::Failed(stage) = &outcome {
            self.shared
                .bus
                .emit(event_bus::Event::new(event_bus::DiagnosticEvent {
                    source: "learning".into(),
                    severity: event_bus::DiagnosticSeverity::Warning,
                    code: diagnostic_codes::LEARNING_PIPELINE_FAILED.into(),
                    detail: format!(
                        "Learning from a conversation boundary could not start; the conversation is unaffected.\nstage: {stage}"
                    ),
                    run_id: Some(request.root.to_string()),
                    thread_id: Some(request.thread_id.clone()),
                    call_id: None,
                }));
        }
        let _ = sink.send(outcome.clone());
        let _ = self.shared.boundary.results.send(BoundaryResult {
            request_id: request_id.into(),
            root: request.root,
            trigger: request.trigger.clone(),
            outcome,
        });
    }
}

/// The live configuration of a run, when it is still registered.
fn live_config(runtime: &AgentRuntime, root: RunId) -> Option<RunConfig> {
    lock_runs(&runtime.shared.runs)
        .get(&root)
        .map(|entry| entry.config.clone())
}

async fn evaluate(
    weak: &std::sync::Weak<crate::runtime::Shared>,
    request: &BoundaryRequest,
    cancel: &Arc<BoundaryCancelToken>,
) -> BoundaryOutcome {
    let mut attempts = 0;
    loop {
        if cancel.is_cancelled() {
            return BoundaryOutcome::Cancelled(cancel_reason(request));
        }
        let Some(runtime) = AgentRuntime::from_weak(weak) else {
            return BoundaryOutcome::Cancelled(BoundaryCancel::Shutdown);
        };
        // Subscribe before looking, so an end that lands in between is not missed.
        let mut jobs = runtime.shared.learning_jobs_changed.subscribe();
        let notified = cancel.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if cancel.is_cancelled() {
            return BoundaryOutcome::Cancelled(cancel_reason(request));
        }
        if !runtime.producer_gate().is_open() || runtime.learning_gate().is_closed() {
            return BoundaryOutcome::Cancelled(BoundaryCancel::Shutdown);
        }
        let Some(settings) = runtime.shared.self_improvement.get() else {
            return BoundaryOutcome::Skipped(BoundarySkip::Disabled);
        };
        let policy = settings.policy.clone();
        if !policy.collect_lessons || !policy.auto_on_boundaries {
            return BoundaryOutcome::Skipped(BoundarySkip::Disabled);
        }
        let Some(mut learning) = runtime.shared.learning.get().cloned() else {
            return BoundaryOutcome::Skipped(BoundarySkip::NoRoute);
        };
        if !runtime.boundary_root_eligible(request.root) {
            return BoundaryOutcome::Skipped(BoundarySkip::NotEligible);
        }
        let live_root = live_config(&runtime, request.root).and_then(|config| config.project_root);
        let startup_project = learning.project.clone();
        #[cfg(test)]
        {
            let hold = runtime.shared.boundary.hold.lock().unwrap().take();
            if let Some((arrived, release)) = hold {
                arrived.notify_one();
                release.notified().await;
            }
        }
        if cancel.is_cancelled() {
            return BoundaryOutcome::Cancelled(cancel_reason(request));
        }
        let blocking = runtime.clone();
        let (root, daily_limit, token) = (request.root, policy.daily_limit, Arc::clone(cancel));
        let thread_id = request.thread_id.clone();
        let step = tokio::task::spawn_blocking(move || {
            let whose = ProjectSource {
                thread_id: &thread_id,
                live_root,
                startup: startup_project,
            };
            boundary_step(&blocking, root, whose, daily_limit, &token)
        })
        .await;
        let step = match step {
            Ok(Ok(step)) => step,
            Ok(Err(_)) | Err(_) => return BoundaryOutcome::Failed("storage"),
        };
        match step {
            Step::Done(outcome) => return outcome,
            Step::Retry => {
                attempts += 1;
                if attempts >= MAX_ATTEMPTS {
                    return BoundaryOutcome::Failed("progress_conflict");
                }
            }
            Step::Busy => {
                // One unfinished job of this source is enough to wait for; nothing piles up.
                #[cfg(test)]
                runtime.shared.boundary.busy.notify_one();
                drop(runtime);
                tokio::select! {
                    changed = jobs.changed() => {
                        if changed.is_err() {
                            return BoundaryOutcome::Cancelled(BoundaryCancel::Shutdown);
                        }
                    }
                    () = &mut notified => {}
                }
            }
            Step::Admitted(admitted) => {
                learning.project = admitted.project.clone();
                runtime
                    .shared
                    .learning_jobs_changed
                    .send_modify(|n| *n = n.wrapping_add(1));
                let task_id = admitted.task_id.clone();
                runtime.start_boundary_job(
                    learning,
                    BOUNDARY_PROMPT.to_owned(),
                    admitted.task_id,
                    admitted.snapshot,
                    request.root,
                );
                return BoundaryOutcome::Admitted { task_id };
            }
        }
    }
}

fn cancel_reason(request: &BoundaryRequest) -> BoundaryCancel {
    match request.trigger {
        BoundaryTrigger::Idle => BoundaryCancel::NewInput,
        BoundaryTrigger::Close { .. } => BoundaryCancel::Shutdown,
    }
}

/// What names the project a boundary's lessons belong to.
struct ProjectSource<'a> {
    thread_id: &'a str,
    /// The project root of the root run while it is still registered.
    live_root: Option<std::path::PathBuf>,
    /// The core's startup project: the partition only when the host names no projects.
    startup: String,
}

/// The project partition of the conversation itself: its live run's project, else the
/// project stored on its own thread. The core's startup project is never a substitute
/// once the host names projects: a lane of another project, closed after a restart, would
/// otherwise have its lessons filed under this core's.
fn boundary_project(
    runtime: &AgentRuntime,
    root: RunId,
    whose: &ProjectSource<'_>,
) -> Result<Option<(String, Option<std::path::PathBuf>)>, String> {
    if runtime.shared.project_slugs.get().is_none() {
        let root = whose
            .live_root
            .clone()
            .or_else(|| runtime.shared.active_project_root());
        return Ok(Some((whose.startup.clone(), root)));
    }
    let project_root = match &whose.live_root {
        Some(root) => Some(root.clone()),
        None => {
            let source = root.to_string();
            runtime
                .with_storage_reader(|db| {
                    let run = db.thread_of_run(&source)?;
                    let thread = db.thread(whose.thread_id)?;
                    Ok(match (run, thread) {
                        (Some(run), Some(thread)) if run.thread_id == whose.thread_id => {
                            thread.project_root
                        }
                        _ => None,
                    })
                })
                .map_err(|error| error.to_string())?
                .flatten()
                .map(std::path::PathBuf::from)
        }
    };
    Ok(project_root.and_then(|root| {
        runtime
            .shared
            .project_slug(&root)
            .map(|slug| (slug, Some(root)))
    }))
}

/// The checks and storage work of one attempt, in the order that keeps message reads last.
fn boundary_step(
    runtime: &AgentRuntime,
    root: RunId,
    whose: ProjectSource<'_>,
    daily_limit: u32,
    cancel: &BoundaryCancelToken,
) -> Result<Step, String> {
    let queue = runtime
        .learning_job_queue()
        .ok_or("learning is not configured")?;
    let source = root.to_string();
    if queue
        .source_has_open_job(&source)
        .map_err(|error| error.to_string())?
    {
        return Ok(Step::Busy);
    }
    // A conversation a Done pass already took is finished; nothing of it is offered again.
    if queue
        .root_done_claimed(&source)
        .map_err(|error| error.to_string())?
    {
        return Ok(Step::Done(BoundaryOutcome::Skipped(
            BoundarySkip::Duplicate,
        )));
    }
    if queue
        .quota_exhausted(daily_limit)
        .map_err(|error| error.to_string())?
    {
        return Ok(Step::Done(BoundaryOutcome::Skipped(BoundarySkip::Quota)));
    }
    // Whose lessons these are is settled before any message is read.
    let Some((project, project_root)) = boundary_project(runtime, root, &whose)? else {
        return Ok(Step::Done(BoundaryOutcome::Skipped(
            BoundarySkip::NoProject,
        )));
    };
    let plan = runtime.plan_boundary(root)?;
    let diff = match plan {
        storage::learning_progress::BoundaryPlan::Unchanged => {
            return Ok(Step::Done(BoundaryOutcome::Skipped(BoundarySkip::NoChange)));
        }
        storage::learning_progress::BoundaryPlan::Baseline(write) => {
            if cancel.is_cancelled() {
                return Ok(Step::Done(BoundaryOutcome::Cancelled(
                    BoundaryCancel::NewInput,
                )));
            }
            let applied = queue
                .record_baseline(vec![write])
                .map_err(|error| error.to_string())?;
            return Ok(if applied {
                Step::Done(BoundaryOutcome::Skipped(BoundarySkip::Baseline))
            } else {
                Step::Retry
            });
        }
        storage::learning_progress::BoundaryPlan::Diff(diff) => diff,
    };
    let digest = diff.digest.clone();
    let mut snapshot = SourceSnapshot::from_window(diff.window)?;
    if !snapshot.has_evidence() {
        return Ok(Step::Done(BoundaryOutcome::Skipped(
            BoundarySkip::NoEvidence,
        )));
    }
    // Only a boundary pass may change the lessons in use; it reads them frozen with its evidence.
    snapshot.subtraction = runtime.capture_subtraction_scope(&project, false);
    // Its own project's instruction files too, read from the canonical root, never from a
    // run's sandbox or worktree copy.
    snapshot.files = project_root.and_then(|root| {
        runtime.capture_file_scope(
            &root,
            &project,
            &crate::learning::FileSelection::automatic(),
            false,
        )
    });
    let snapshot = Arc::new(snapshot);
    // The last look before the job exists: input that arrived meanwhile withdraws an idle pass.
    if cancel.is_cancelled() {
        return Ok(Step::Done(BoundaryOutcome::Cancelled(
            BoundaryCancel::NewInput,
        )));
    }
    let task_id = format!("boundary-learning:{source}:{digest}");
    #[cfg(test)]
    if let Some(barrier) = runtime.shared.boundary.admit_hold.lock().unwrap().take() {
        // Arrive, then wait for the test to cancel: the cancel lands after the check above.
        barrier.wait();
        barrier.wait();
    }
    #[cfg(test)]
    if let Some(barrier) = runtime.shared.boundary.commit_hold.lock().unwrap().take() {
        cancel.fence().hold_before_commit(barrier);
    }
    let admission = queue
        .admit_fenced(
            AdmitRequest {
                task_id: task_id.clone(),
                roots: vec![source.clone()],
                goal: false,
                boundary: true,
                daily_limit,
                project: project.clone(),
                source_run_id: source,
                prompt: BOUNDARY_PROMPT.to_owned(),
                evidence_json: snapshot.to_json()?,
                progress: vec![diff.progress],
            },
            Some(cancel.fence()),
        )
        .map_err(|error| error.to_string())?;
    Ok(match admission {
        LearningAdmission::Admitted => Step::Admitted(Box::new(Admitted {
            task_id,
            project,
            snapshot,
        })),
        LearningAdmission::Duplicate => {
            Step::Done(BoundaryOutcome::Skipped(BoundarySkip::Duplicate))
        }
        LearningAdmission::QuotaExhausted => {
            Step::Done(BoundaryOutcome::Skipped(BoundarySkip::Quota))
        }
        LearningAdmission::ProgressConflict => Step::Retry,
        // Cancelled inside the writer's transaction: nothing was stored or spent.
        LearningAdmission::Cancelled => {
            Step::Done(BoundaryOutcome::Cancelled(BoundaryCancel::NewInput))
        }
    })
}

impl AgentRuntime {
    fn plan_boundary(
        &self,
        root: RunId,
    ) -> Result<storage::learning_progress::BoundaryPlan, String> {
        self.shared.boundary.plans.fetch_add(1, Ordering::SeqCst);
        let store = self
            .shared
            .run_store
            .get()
            .ok_or("persisted run context is required for learning")?;
        store
            .boundary_plan(&root.to_string(), true)
            .map_err(|error| error.to_string())
    }
}
