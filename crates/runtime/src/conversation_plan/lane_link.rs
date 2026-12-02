//! Keeps the plan leaf of a lane in step with the lane its lead manages.
//!
//! The leaf follows what the lead can see of the lane in the ledger: whether the root started,
//! the current report (the brief and management revision it was made for are the lane's own),
//! and the close that stands. The chain is one-way and carries only a state: nothing of the
//! plan, the leaf's ID or the link reaches the lane (its brief, prompt, config or result), no
//! report or error text is copied to the leaf, and nothing the lane writes picks a leaf or a
//! state.
//!
//! The state is never passed in. Every update asks storage to read the lane and write its leaf
//! in one transaction (`sync_lane_plan_link`), so a notice that arrives late, twice or out of
//! order, a retry, an older incarnation of the lane's root, an older report or another lead
//! cannot leave an older state behind. The lane opens its link at creation, from the
//! lane's own durable intent, so a crash before the root started loses nothing: the link and the
//! intent are recovered together.
//!
//! Locks: the owner thread's authority gate is taken first and held across the storage call; no
//! runs or mailbox lock is held across storage.

use super::link::{PLAN_LINK_REFUSAL, refusal};
use super::*;
use crate::lanes::LaneError;
use event_bus::PlanTaskStatus;
use storage::conversation_plan::{
    LANE_OPENING_RELATION, PLAN_TITLE_MAX_BYTES, PlanLinkBind, PlanLinkKind, PlanLinkOutcome,
    PlanLinkSource, PlanLinkTarget, lane_link_source_id,
};
use storage::lanes::{LaneCreation, LaneRecord, NewLane};

/// The `code` of the `LaneError` that refuses a `plan_task_id`. Its message is the refusal text
/// every plan-derived refusal shares (`PLAN_LINK_REFUSAL`), which the history tools hide.
pub(crate) const PLAN_LINK_REFUSED: &str = "plan_link_refused";

/// What `lane_open` asked of the plan.
pub(crate) struct LanePlanRequest<'a> {
    /// The top-level `plan_task_id` of the call, when it named a leaf.
    pub(crate) task_id: Option<String>,
    /// The mailbox of the calling run, which the authority gate checks against the live root.
    pub(crate) mailbox: &'a Arc<crate::mailbox::RunMailbox>,
}

struct Done {
    creation: LaneCreation,
    bound: Option<Result<PlanApplied, StorageError>>,
}

enum Created {
    Done(Box<Done>),
    Refused(String),
    Failed(LaneError),
}

/// A usable single-line title from the objective the lead wrote, cut to the title limit.
fn lane_leaf_title(objective: &str) -> Option<String> {
    let line = objective
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>();
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut end = line.len().min(PLAN_TITLE_MAX_BYTES);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    let title = line[..end].trim_end();
    (!title.is_empty()).then(|| title.to_owned())
}

fn fallback_title(lane_id: &str) -> String {
    let mut title = format!("lane {lane_id}");
    title.truncate(PLAN_TITLE_MAX_BYTES);
    title
}

impl AgentRuntime {
    /// Creates the lane's durable intent and, for a lane its lead manages, the leaf that
    /// follows it: the named open leaf, or a new top-level one when the call named none. A
    /// refused `plan_task_id` creates nothing: no lane, no root, no plan change. A call that
    /// names no leaf never fails for the plan's sake: a plan that is full or cannot be
    /// reached leaves the lane untracked, with a diagnostic. A detached lane has no lead to
    /// follow it: it gets no leaf and no link, and a named leaf is refused.
    ///
    /// A retry of the same creation key finds the same lane and the same leaf: the link is
    /// found (or, if the first attempt stopped between the two writes, made now), never made
    /// twice, and one that ended stays ended.
    pub(crate) fn create_lane_planned(
        &self,
        caller: RunId,
        new: NewLane,
        plan: Option<&LanePlanRequest<'_>>,
    ) -> Result<LaneCreation, LaneError> {
        let store = self.plan_store()?;
        let Some(plan) = plan else {
            return Ok(store.create_lane(new)?);
        };
        let explicit = plan.task_id.is_some();
        let lane_id = new.lane_id.clone();
        let mut pending = Some(new);
        let outcome = self.with_plan_authority(
            &Caller {
                run: caller,
                mailbox: plan.mailbox,
            },
            |store, thread| {
                let new = pending.take().expect("the closure runs once");
                Ok(self.create_and_bind_lane(store, thread, new, plan.task_id.as_deref(), caller))
            },
        );
        match outcome {
            Ok(Created::Done(done)) => {
                let Done { creation, bound } = *done;
                let thread = creation.lane.origin_thread_id.clone();
                match bound {
                    Some(Ok(applied)) => {
                        self.notify_plan(&applied);
                        if matches!(
                            applied.link,
                            Some(
                                PlanLinkOutcome::Bound { .. }
                                    | PlanLinkOutcome::AlreadyBound { .. }
                            )
                        ) {
                            self.shared.plan_links.track_lane(
                                &lane_link_source_id(&creation.lane.lane_id, LANE_OPENING_RELATION),
                                &thread,
                            );
                            self.start_plan_projector();
                        }
                    }
                    Some(Err(error)) => self.emit_lane_link_diagnostic(
                        Some(thread),
                        format!(
                            "the lane {} is not tracked in the plan: {}",
                            creation.lane.lane_id,
                            storage_error(error)
                        ),
                    ),
                    None => {}
                }
                Ok(creation)
            }
            Ok(Created::Refused(reason)) => Err(LaneError::new(PLAN_LINK_REFUSED, reason)),
            Ok(Created::Failed(error)) => Err(error),
            Err(reason) => {
                if explicit {
                    return Err(LaneError::new(
                        PLAN_LINK_REFUSED,
                        format!(
                            "{PLAN_LINK_REFUSAL} names a task of the conversation's own plan; \
                             only the conversation's root has one; nothing was started"
                        ),
                    ));
                }
                let new = pending.take().expect("the closure did not run");
                let creation = store.create_lane(new)?;
                self.emit_lane_link_diagnostic(
                    Some(creation.lane.origin_thread_id.clone()),
                    format!("the lane {lane_id} is not tracked in the plan: {reason}"),
                );
                Ok(creation)
            }
        }
    }

    /// Runs under the owner thread's authority gate, which the model's own plan edits take
    /// too, so the leaf checked here is the leaf bound below.
    fn create_and_bind_lane(
        &self,
        store: &StorageHandle,
        thread: &str,
        new: NewLane,
        task_id: Option<&str>,
        caller: RunId,
    ) -> Created {
        let existing = match store.lane_by_creation_key(thread, &new.creation_key) {
            Ok(existing) => existing,
            Err(error) => return Created::Failed(error.into()),
        };
        if existing.is_none()
            && let Some(task_id) = task_id
        {
            if !new.brief.report_policy.is_managed() {
                return Created::Refused(format!(
                    "{PLAN_LINK_REFUSAL} cannot be used with a detached lane: no lead \
                     follows it; nothing was started"
                ));
            }
            if let Err(error) = store.check_conversation_plan_link_target(thread, task_id) {
                return Created::Refused(refusal(&error));
            }
        }
        let objective = new.brief.objective.clone();
        let creation = match store.create_lane(new) {
            Ok(creation) => creation,
            Err(error) => return Created::Failed(error.into()),
        };
        let lane = &creation.lane;
        let bound = (lane.policy.is_managed() && lane.lead_thread_id.as_deref() == Some(thread))
            .then(|| self.bind_lane_leaf(store, thread, lane, &objective, task_id, Some(caller)));
        Created::Done(Box::new(Done { creation, bound }))
    }

    fn bind_lane_leaf(
        &self,
        store: &StorageHandle,
        thread: &str,
        lane: &LaneRecord,
        objective: &str,
        task_id: Option<&str>,
        caller: Option<RunId>,
    ) -> Result<PlanApplied, StorageError> {
        let bind_with = |target: PlanLinkTarget| {
            store.bind_conversation_plan_link(PlanLinkBind {
                thread_id: thread.to_owned(),
                source: PlanLinkSource {
                    kind: PlanLinkKind::Lane,
                    source_id: lane_link_source_id(&lane.lane_id, LANE_OPENING_RELATION),
                    parent_run_id: caller.map(|run| run.to_string()),
                    generation: LANE_OPENING_RELATION,
                },
                target,
                initial_status: PlanTaskStatus::Pending,
                stamp: 0,
            })
        };
        if let Some(task_id) = task_id {
            return bind_with(PlanLinkTarget::Existing {
                task_id: task_id.to_owned(),
            });
        }
        let title = lane_leaf_title(objective).unwrap_or_else(|| fallback_title(&lane.lane_id));
        match bind_with(PlanLinkTarget::Create { title }) {
            Err(StorageError::SecretDetected { .. }) => bind_with(PlanLinkTarget::Create {
                title: fallback_title(&lane.lane_id),
            }),
            result => result,
        }
    }

    /// Starts, when a tokio runtime is there, the one task that follows every phase change.
    pub(crate) fn start_plan_projector(&self) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            self.start_delegate_projector(&handle);
        }
    }

    fn load_tracked_lane_links(&self) {
        if self.shared.plan_links.lanes_loaded() {
            return;
        }
        let Ok(store) = self.plan_store() else {
            return;
        };
        let Ok(links) = store.active_conversation_plan_links(PlanLinkKind::Lane) else {
            return;
        };
        self.shared.plan_links.mark_lanes_loaded(
            links
                .into_iter()
                .map(|link| (link.source_id, link.owner_thread_id))
                .collect(),
        );
    }

    /// Makes the leaf that follows `lane_id`, if one does, hold the state the lane has in the
    /// ledger now. Safe to call from anywhere, any number of times, in any order; a lane no
    /// lead follows costs one lookup in memory.
    pub(crate) fn sync_lane_plan(&self, lane_id: &str) {
        self.load_tracked_lane_links();
        for (source, thread) in self.shared.plan_links.lane_links_of(lane_id) {
            let gate = self.shared.plan_authority.get(&thread);
            let _gate = gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Ok(store) = self.plan_store() {
                self.sync_lane_source_locked(store, &source, &thread);
            }
        }
    }

    /// [`Self::sync_lane_plan`] for the lane whose root thread is `thread`, if there is one.
    pub(crate) fn sync_lane_plan_of_thread(&self, thread: &str) {
        let Ok(store) = self.plan_store() else {
            return;
        };
        if let Ok(Some(lane)) = store.lane_by_thread(thread) {
            self.sync_lane_plan(&lane.lane_id);
        }
    }

    /// Follows every tracked lane once.
    pub(super) fn project_tracked_lanes(&self) {
        self.load_tracked_lane_links();
        for (source, thread) in self.shared.plan_links.lane_links() {
            let gate = self.shared.plan_authority.get(&thread);
            let _gate = gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Ok(store) = self.plan_store() {
                self.sync_lane_source_locked(store, &source, &thread);
            }
        }
    }

    /// Follows the lanes of one plan, for the root turn that ends under the thread's gate.
    pub(super) fn sync_lane_plans_of_thread_locked(&self, store: &StorageHandle, thread: &str) {
        self.start_plan_projector();
        self.heal_lane_links_locked(store, thread);
        let Ok(links) = store.conversation_plan_links(thread) else {
            return;
        };
        for link in links
            .into_iter()
            .filter(|link| link.active && link.kind == PlanLinkKind::Lane)
        {
            self.shared
                .plan_links
                .track_lane(&link.source_id, &link.owner_thread_id);
            self.sync_lane_source_locked(store, &link.source_id, thread);
        }
    }

    /// Makes the leaf of every lane this thread opened whose plan intent is stored but whose leaf
    /// never was, which only a crash between the two writes leaves: the lane was recovered and
    /// started from its intent alone. The leaf the call named is taken again if it is still open;
    /// if it is not, the lane stays untracked and a diagnostic says so. The caller holds the
    /// thread's authority gate.
    fn heal_lane_links_locked(&self, store: &StorageHandle, thread: &str) {
        let Ok(lanes) = store.lanes_missing_plan_link(thread, 200) else {
            return;
        };
        for lane in lanes {
            let Ok(seed) = serde_json::from_str::<crate::lanes::StartSeed>(&lane.start_seed) else {
                continue;
            };
            let Some(intent) = seed.plan else {
                continue;
            };
            let source = lane_link_source_id(&lane.lane_id, LANE_OPENING_RELATION);
            match self.bind_lane_leaf(
                store,
                thread,
                &lane,
                &lane.brief.objective,
                intent.task_id.as_deref(),
                None,
            ) {
                Ok(applied) => {
                    self.notify_plan(&applied);
                    self.shared.plan_links.track_lane(&source, thread);
                    self.sync_lane_source_locked(store, &source, thread);
                }
                Err(error) => self.emit_lane_link_diagnostic(
                    Some(thread.to_owned()),
                    format!(
                        "the lane {} is not tracked in the plan: {}",
                        lane.lane_id,
                        storage_error(error)
                    ),
                ),
            }
        }
    }

    /// The caller holds the owner thread's authority gate.
    fn sync_lane_source_locked(&self, store: &StorageHandle, source: &str, thread: &str) {
        match store.sync_lane_plan_link(source) {
            Ok(applied) => {
                self.notify_plan(&applied);
                if matches!(
                    applied.link,
                    Some(PlanLinkOutcome::Released | PlanLinkOutcome::NotLinked)
                ) {
                    self.shared.plan_links.untrack_lane(source);
                }
            }
            Err(StorageError::Tombstoned { .. }) => self.shared.plan_links.untrack_lane(source),
            Err(error) => self.emit_lane_link_diagnostic(
                Some(thread.to_owned()),
                format!(
                    "the plan leaf of the lane {source} could not follow it: {}",
                    storage_error(error)
                ),
            ),
        }
    }
}
