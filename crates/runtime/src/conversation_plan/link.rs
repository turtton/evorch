//! Keeps the plan leaf of a delegated run in step with the run.
//!
//! The leaf follows what the parent can observe of the child (`run_output`'s phase and
//! status), never what the child reports. The chain is one-way and carries only the state:
//! nothing of the plan, the leaf's ID or the link reaches the child, its prompt, its config
//! or its result, and nothing the child writes picks a leaf or a state.
//!
//! Every update re-reads the child's current state under the owner thread's authority gate
//! and then asks storage to set it, so notices that overtake one another, arrive twice or
//! arrive late cannot leave an older state behind. Locks: the gate is taken first, the
//! runs and admissions registries only for a short read, and no registry lock is held
//! across a storage call.

use super::*;
use event_bus::PlanTaskStatus;
use storage::conversation_plan::{
    PLAN_TITLE_MAX_BYTES, PlanLinkBind, PlanLinkKind, PlanLinkOutcome, PlanLinkProjection,
    PlanLinkSource, PlanLinkTarget, ProjectionGuard,
};

/// Where the children the runtime keeps a leaf for are, in memory. Storage owns the truth:
/// this only says which runs to look at when a phase changes.
#[derive(Default)]
pub(crate) struct PlanLinks {
    tracked: Mutex<Tracked>,
    projector_started: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(super) before_project: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[derive(Default)]
struct Tracked {
    loaded: bool,
    children: HashMap<RunId, TrackedChild>,
    lanes_loaded: bool,
    /// Lane link source ID -> the thread whose plan owns the leaf.
    lanes: HashMap<String, String>,
}

struct TrackedChild {
    thread: String,
    /// The state storage last accepted for this child; a notice for the same state is not
    /// sent again.
    sent: Option<PlanTaskStatus>,
}

impl PlanLinks {
    fn tracked(&self) -> std::sync::MutexGuard<'_, Tracked> {
        self.tracked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn track(&self, child: RunId, thread: &str) {
        self.tracked()
            .children
            .entry(child)
            .or_insert_with(|| TrackedChild {
                thread: thread.to_owned(),
                sent: None,
            });
    }

    fn untrack(&self, child: RunId) {
        self.tracked().children.remove(&child);
    }

    fn owner(&self, child: RunId) -> Option<String> {
        self.tracked()
            .children
            .get(&child)
            .map(|tracked| tracked.thread.clone())
    }

    fn children(&self) -> Vec<RunId> {
        self.tracked().children.keys().copied().collect()
    }

    pub(super) fn track_lane(&self, source_id: &str, thread: &str) {
        self.tracked()
            .lanes
            .entry(source_id.to_owned())
            .or_insert_with(|| thread.to_owned());
    }

    pub(super) fn untrack_lane(&self, source_id: &str) {
        self.tracked().lanes.remove(source_id);
    }

    /// The links of `lane_id` that are followed, as `(source ID, owner thread)`.
    pub(super) fn lane_links_of(&self, lane_id: &str) -> Vec<(String, String)> {
        self.tracked()
            .lanes
            .iter()
            .filter(|(source, _)| {
                storage::conversation_plan::lane_of_link_source(source) == Some(lane_id)
            })
            .map(|(source, thread)| (source.clone(), thread.clone()))
            .collect()
    }

    pub(super) fn lane_links(&self) -> Vec<(String, String)> {
        self.tracked()
            .lanes
            .iter()
            .map(|(source, thread)| (source.clone(), thread.clone()))
            .collect()
    }

    pub(super) fn lanes_loaded(&self) -> bool {
        self.tracked().lanes_loaded
    }

    pub(super) fn mark_lanes_loaded(&self, links: Vec<(String, String)>) {
        let mut tracked = self.tracked();
        for (source, thread) in links {
            tracked.lanes.entry(source).or_insert(thread);
        }
        tracked.lanes_loaded = true;
    }

    fn already_sent(&self, child: RunId, status: PlanTaskStatus) -> bool {
        self.tracked()
            .children
            .get(&child)
            .is_some_and(|tracked| tracked.sent == Some(status))
    }

    fn mark_sent(&self, child: RunId, status: PlanTaskStatus) {
        if let Some(tracked) = self.tracked().children.get_mut(&child) {
            tracked.sent = Some(status);
        }
    }
}

/// What the delegating call asked for.
pub(crate) struct DelegatePlanRequest {
    /// The top-level `plan_task_id` of the call, when it named a leaf.
    pub(crate) task_id: Option<String>,
    /// The `name` the parent gave the child, the source of the new leaf's title.
    pub(crate) name: Option<String>,
    pub(crate) role: crate::Role,
}

/// A usable title: the parent's own words, cut to the title limit, never a prompt or output.
pub(super) fn leaf_title(request: &DelegatePlanRequest, child: RunId) -> String {
    let name = request
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty() && !name.chars().any(char::is_control));
    match name {
        Some(name) => {
            let mut end = name.len().min(PLAN_TITLE_MAX_BYTES);
            while !name.is_char_boundary(end) {
                end -= 1;
            }
            name[..end].to_owned()
        }
        None => fallback_title(request.role, child),
    }
}

fn fallback_title(role: crate::Role, child: RunId) -> String {
    format!("{} {child}", format!("{role:?}").to_lowercase())
}

/// Every refusal of an explicit `plan_task_id` starts with this, so the history tools can hide
/// a refused call's result as they hide the plan's own tools: what it was refused for is a
/// fact of the plan.
pub(crate) const PLAN_LINK_REFUSAL: &str = "invalid_request: plan_task_id";

/// Why an explicit `plan_task_id` was refused. One answer for every plan-derived reason: an
/// unknown ID, another plan's ID, a parent, a completed leaf and a taken leaf are not told
/// apart, so the refusal carries nothing of the plan.
pub(super) fn refusal(error: &StorageError) -> String {
    match error {
        StorageError::ConversationPlan(
            PlanRejection::UnknownTask(_)
            | PlanRejection::ForeignTask(_)
            | PlanRejection::LinkTargetNotLeaf(_)
            | PlanRejection::LinkTargetCompleted(_)
            | PlanRejection::LinkTargetTaken(_),
        ) => format!(
            "{PLAN_LINK_REFUSAL} cannot be used: it must name an open leaf of this \
             conversation's plan that no run follows (see plan_read); nothing was started"
        ),
        StorageError::Tombstoned { .. } => "thread_deleted: this conversation was deleted".into(),
        _ => "storage_unavailable: the plan could not be checked; nothing was started".into(),
    }
}

impl AgentRuntime {
    /// Links the child about to start to a leaf of the delegating root's plan: the named leaf,
    /// or a new top-level one when the call named none. Called after every other check and
    /// before the child is started, so a refusal here starts nothing.
    ///
    /// A call that names no leaf never fails for the plan's sake: a plan that is full or
    /// cannot be reached leaves the child untracked and says so in a diagnostic. A caller
    /// that is not a conversation's root has no plan to follow: a named leaf is refused for
    /// it and nothing is linked otherwise.
    pub(crate) fn bind_delegate_plan(
        &self,
        state: &crate::agent_loop::LoopState,
        child: RunId,
        request: &DelegatePlanRequest,
    ) -> Result<(), String> {
        let explicit = request.task_id.is_some();
        let eligible = conversation_root(state)
            && self.has_run_store()
            && self.goal_thread(state.caller_run_id()).is_some();
        if !eligible {
            return if explicit {
                Err(
                    "invalid_request: plan_task_id names a task of the conversation's own plan; \
                     only the conversation's root has one; nothing was started"
                        .into(),
                )
            } else {
                Ok(())
            };
        }
        let caller = Caller {
            run: state.caller_run_id(),
            mailbox: &state.task.mailbox,
        };
        let parent_run = Some(caller.run.to_string());
        let bind_with = |store: &StorageHandle, thread: &str, title: String| {
            store.bind_conversation_plan_link(PlanLinkBind {
                thread_id: thread.to_owned(),
                source: PlanLinkSource {
                    kind: PlanLinkKind::Delegate,
                    source_id: child.to_string(),
                    parent_run_id: parent_run.clone(),
                    generation: 0,
                },
                target: match &request.task_id {
                    Some(task_id) => PlanLinkTarget::Existing {
                        task_id: task_id.clone(),
                    },
                    None => PlanLinkTarget::Create { title },
                },
                initial_status: PlanTaskStatus::Pending,
                stamp: 0,
            })
        };
        let outcome = self.with_plan_authority(&caller, |store, thread| {
            let mut result = bind_with(store, thread, leaf_title(request, child));
            if matches!(result, Err(StorageError::SecretDetected { .. })) && !explicit {
                result = bind_with(store, thread, fallback_title(request.role, child));
            }
            result
                .map(|applied| {
                    self.notify_plan(&applied);
                    thread.to_owned()
                })
                .map_err(|error| {
                    if explicit {
                        refusal(&error)
                    } else {
                        format!("plan_rejected: {}", storage_error(error))
                    }
                })
        });
        match outcome {
            Ok(thread) => {
                self.shared.plan_links.track(child, &thread);
                Ok(())
            }
            Err(reason) if explicit => Err(reason),
            Err(reason) => {
                self.emit_link_diagnostic(
                    caller.run,
                    format!("the delegated run {child} is not tracked in the plan: {reason}"),
                );
                Ok(())
            }
        }
    }

    pub(super) fn emit_lane_link_diagnostic(&self, thread: Option<String>, detail: String) {
        self.shared
            .bus
            .emit(event_bus::Event::new(event_bus::DiagnosticEvent {
                source: "conversation_plan".into(),
                severity: event_bus::DiagnosticSeverity::Warning,
                code: event_bus::event::diagnostic_codes::CONVERSATION_PLAN_LINK_FAILED.into(),
                detail,
                run_id: None,
                thread_id: thread,
                call_id: None,
            }));
    }

    fn emit_link_diagnostic(&self, run: RunId, detail: String) {
        self.shared
            .bus
            .emit(event_bus::Event::new(event_bus::DiagnosticEvent {
                source: "conversation_plan".into(),
                severity: event_bus::DiagnosticSeverity::Warning,
                code: event_bus::event::diagnostic_codes::CONVERSATION_PLAN_LINK_FAILED.into(),
                detail,
                run_id: Some(run.to_string()),
                thread_id: None,
                call_id: None,
            }));
    }

    /// What the parent can observe of `child` now, or `None` when there is nothing to see:
    /// no run and no admission, or an admission that succeeded but whose run is gone.
    pub(crate) fn observe_delegate(&self, child: RunId) -> Option<PlanTaskStatus> {
        // The admissions registry is never taken while the runs registry is held.
        let admission = self.admission_snapshot(child);
        // Read as the parent's wait reads `needs_user_input`: a pending blocking question.
        // Taken before the runs registry; nothing of the question is read.
        let needs_user_input = self
            .wait_questions(child)
            .iter()
            .any(|question| question.blocking && question.is_pending());
        let runs = crate::runtime::lock_runs(&self.shared.runs);
        if let Some(entry) = runs.get(&child) {
            return Some(crate::runtime::plan_status(entry, needs_user_input));
        }
        drop(runs);
        match admission?.result {
            None => Some(PlanTaskStatus::Pending),
            Some(Err(crate::RuntimeError::RunTerminated { .. })) => {
                Some(PlanTaskStatus::Interrupted)
            }
            Some(Err(_)) => Some(PlanTaskStatus::Blocked),
            Some(Ok(())) => None,
        }
    }

    /// Whether the parent can confirm that `child` ended without finishing: the states
    /// [`Self::observe_delegate`] shows as `interrupted`, and a failure or an admission the
    /// provider refused, which it shows as `blocked`. A child that cannot be observed, or that
    /// is only waiting for an answer or for its parent, is not confirmed as ended.
    pub(crate) fn delegate_ended(&self, child: RunId) -> bool {
        let admission = self.admission_snapshot(child);
        let runs = crate::runtime::lock_runs(&self.shared.runs);
        if let Some(entry) = runs.get(&child) {
            return crate::runtime::plan_ended(entry);
        }
        drop(runs);
        matches!(
            admission.and_then(|admission| admission.result),
            Some(Err(_))
        )
    }

    /// Makes the leaf of `child` hold what the parent observes of it now. Safe to call from
    /// anywhere, any number of times, in any order: the state is read under the gate and a
    /// state storage already holds is not sent again.
    pub(crate) fn project_delegate_link(&self, child: RunId) {
        self.project_delegate_link_or(child, None);
    }

    /// As [`Self::project_delegate_link`], taking `fallback` when nothing can be observed:
    /// a child whose start failed has no run and no admission left to look at.
    fn project_delegate_link_or(&self, child: RunId, fallback: Option<PlanTaskStatus>) {
        self.load_tracked_links();
        let Some(thread) = self.shared.plan_links.owner(child) else {
            return;
        };
        let gate = self.shared.plan_authority.get(&thread);
        let _gate = gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(status) = self.observe_delegate(child).or(fallback) else {
            return;
        };
        if self.shared.plan_links.already_sent(child, status) {
            return;
        }
        let Ok(store) = self.plan_store() else {
            return;
        };
        let notice = PlanLinkProjection {
            kind: PlanLinkKind::Delegate,
            source_id: child.to_string(),
            generation: None,
            stamp: 0,
            status,
            guard: ProjectionGuard::Any,
            source_run_id: Some(child.to_string()),
        };
        match store.project_conversation_plan_link(notice) {
            Ok(applied) => {
                self.notify_plan(&applied);
                match applied.link {
                    Some(PlanLinkOutcome::Projected) => {
                        self.shared.plan_links.mark_sent(child, status);
                    }
                    Some(PlanLinkOutcome::Released | PlanLinkOutcome::NotLinked) => {
                        self.shared.plan_links.untrack(child);
                    }
                    _ => {}
                }
            }
            Err(StorageError::Tombstoned { .. }) => self.shared.plan_links.untrack(child),
            Err(error) => self.emit_link_diagnostic(
                child,
                format!(
                    "the plan leaf of {child} could not follow it: {}",
                    storage_error(error)
                ),
            ),
        }
    }

    /// The child's start failed after its leaf was made: the leaf shows what the parent can
    /// see of the refusal, and `blocked` where nothing is left to see.
    pub(crate) fn settle_failed_delegate(&self, child: RunId) {
        self.project_delegate_link_or(child, Some(PlanTaskStatus::Blocked));
    }

    fn load_tracked_links(&self) {
        if self.shared.plan_links.tracked().loaded {
            return;
        }
        let Ok(store) = self.plan_store() else {
            return;
        };
        let Ok(links) = store.active_conversation_plan_links(PlanLinkKind::Delegate) else {
            return;
        };
        let mut tracked = self.shared.plan_links.tracked();
        for link in links {
            if let Ok(child) = link.source_id.parse::<RunId>() {
                tracked
                    .children
                    .entry(child)
                    .or_insert_with(|| TrackedChild {
                        thread: link.owner_thread_id.clone(),
                        sent: None,
                    });
            }
        }
        tracked.loaded = true;
    }

    /// Follows every tracked child once.
    fn project_tracked_delegates(&self) {
        #[cfg(test)]
        {
            let hook = self.shared.plan_links.before_project.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
        }
        self.load_tracked_links();
        for child in self.shared.plan_links.children() {
            self.project_delegate_link(child);
        }
        self.project_tracked_lanes();
    }

    /// Starts what keeps the leaves following their children after the spawn: the one task
    /// that follows every phase change of the runtime, and a watch on this child's provider
    /// admission, whose refusal or cancellation changes no phase.
    pub(crate) fn follow_delegate(&self, child: RunId) {
        if self.shared.plan_links.owner(child).is_none() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        self.start_delegate_projector(&handle);
        let weak = self.downgrade();
        handle.spawn(async move {
            let Some(runtime) = weak.upgrade() else {
                return;
            };
            let _ = runtime.wait_admission(child).await;
            let _ = tokio::task::spawn_blocking(move || runtime.project_delegate_link(child)).await;
        });
    }

    /// A saved child came back to run (a message restored it): its leaf, if it has one, follows
    /// it again from its state now. Nothing is read here, since the restore holds the runs
    /// registry; the projector task and the first projection run on their own.
    pub(crate) fn follow_restored_delegate(&self, child: RunId) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        self.start_delegate_projector(&handle);
        let weak = self.downgrade();
        handle.spawn(async move {
            let Some(runtime) = weak.upgrade() else {
                return;
            };
            let _ = tokio::task::spawn_blocking(move || runtime.project_delegate_link(child)).await;
        });
    }

    /// Starts, once per runtime, the task that follows every phase change.
    pub(super) fn start_delegate_projector(&self, handle: &tokio::runtime::Handle) {
        if !self
            .shared
            .plan_links
            .projector_started
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            let weak = self.downgrade();
            let tails = Arc::clone(&self.shared.dispatch_tails);
            let mut turns = self.shared.turn_version.subscribe();
            handle.spawn(async move {
                while turns.changed().await.is_ok() {
                    // Phase changes include terminal publication during shutdown.
                    // Register before enqueueing so sealing cannot overtake the write.
                    let Ok(projection) = tails.register_terminal() else {
                        continue;
                    };
                    let weak = weak.clone();
                    // A blocking task: the gate may be held by a thread that is writing.
                    let _ = tokio::task::spawn_blocking(move || {
                        let _projection = projection;
                        if let Some(runtime) = weak.upgrade() {
                            runtime.project_tracked_delegates();
                        }
                    })
                    .await;
                }
            });
        }
    }

    /// At the end of a root's turn, a tracked leaf whose child cannot be observed any more
    /// (the process restarted and the run is not restored) is interrupted if it was still
    /// pending or running. A state the child already reported stays.
    pub(super) fn settle_unobservable_delegates(
        &self,
        store: &StorageHandle,
        thread: &str,
    ) -> Result<(), String> {
        let links = store
            .conversation_plan_links(thread)
            .map_err(storage_error)?;
        for link in links
            .into_iter()
            .filter(|link| link.active && link.kind == PlanLinkKind::Delegate)
        {
            let Ok(child) = link.source_id.parse::<RunId>() else {
                continue;
            };
            if self.observe_delegate(child).is_some() {
                continue;
            }
            let applied = store
                .project_conversation_plan_link(PlanLinkProjection {
                    kind: PlanLinkKind::Delegate,
                    source_id: link.source_id,
                    generation: None,
                    stamp: 0,
                    status: PlanTaskStatus::Interrupted,
                    guard: ProjectionGuard::OnlyWhileActive,
                    source_run_id: None,
                })
                .map_err(storage_error)?;
            self.notify_plan(&applied);
        }
        Ok(())
    }
}
