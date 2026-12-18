//! A one-sentence reminder, appended to the end of a request the root sends anyway, when the
//! plan it owns is left behind: [`STALLED_PLAN_REMINDER`] after 24 responses in which the plan
//! did not change although an unfinished leaf is the root's own business, and
//! [`EMPTY_PLAN_REMINDER`] when two assignments started while the plan was empty.
//!
//! Nothing here creates, edits or completes a plan, wakes the root or asks for a request of its
//! own. The only effect is one user message at the end of the next request's input, and then
//! only at a point that already adds runtime context. History that was sent is never touched.
//!
//! # What counts
//!
//! - A **response** is a successful main request of this root whose response the runtime
//!   accepted: once per response however many tool calls it holds. Failed or interrupted
//!   requests, retries, compaction requests and children's responses are none.
//! - The plan **changed** when its committed `(plan identity, revision)` differs from the last
//!   one seen at a request boundary: a model edit, an automatic leaf of a lane, a followed
//!   leaf's change of state, an end-of-turn reconcile that changed a leaf. A read, a refused or
//!   no-op update and a link refresh that changes no leaf do not.
//! - A **stalled plan** is one unchanged for [`STALLED_AFTER_RESPONSES`] responses that has a
//!   leaf which is not completed and is the root's own business: kept by hand, or followed by a
//!   delegated run or a lane that has ended without finishing. A leaf whose source is still
//!   running, or whose end cannot be confirmed, never makes it one. The count starts when the
//!   change is seen, not when a leaf becomes the root's business.
//! - **Two starts** are two different assignments this root began while its plan stayed empty
//!   (no task, whether never created or cleared): delegated runs and managed lanes, counted
//!   once the runtime registered them. A refused or unregistered start, an idempotent retry, a
//!   message to an existing run and a lane resumed or attached are not starts.
//! - Each reminder is given **once per plan revision**; a plan that changes again earns a new
//!   one. Observing never writes the plan, and nothing here is needed for a tool to work.
//!
//! # Where it is kept
//!
//! The counters live in the run's snapshot, so a restored root continues them; a snapshot
//! without them starts measuring from the restore. Which starts are still waiting for the
//! runtime to register them is kept in memory only: after a restart they are not counted.

use super::Caller;
use crate::agent_loop::LoopState;
use crate::{AgentRuntime, RunId};
use serde::{Deserialize, Serialize};
use storage::conversation_plan::{
    PLAN_MAX_BYTES, PLAN_MAX_NODES, PlanLeafFollow, PlanReminderDetail, PlanReminderRead,
    plan_id_for_thread,
};

/// Responses without a change of the plan before the stalled-plan reminder is due.
pub(crate) const STALLED_AFTER_RESPONSES: u64 = 24;
/// Different assignments started while the plan was empty before the empty-plan reminder.
pub(crate) const EMPTY_STARTS: usize = 2;
/// Tokens of room the request needs besides its current estimate for a reminder to be added.
const HEADROOM_TOKENS: u64 = 512;
/// Starts remembered while they wait to be registered; the oldest is dropped beyond it.
const PENDING_STARTS_MAX: usize = 16;

pub(crate) const STALLED_PLAN_REMINDER: &str = "[Plan reminder] Check whether the plan still reflects the work. Update only what changed; if the plan is no longer needed, use plan_update with clear as its only operation.";
pub(crate) const EMPTY_PLAN_REMINDER: &str = "[Plan reminder] Two assignments started while the plan was empty. If coordination is still needed, record the remaining milestones; otherwise leave it empty.";

/// A plan's identity and revision: what a change is measured against. The identity is the
/// plan's own ID, or, before the plan exists, the conversation it will belong to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Mark {
    pub(in crate::conversation_plan) identity: String,
    pub(in crate::conversation_plan) revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Quiet {
    mark: Mark,
    /// The response count when this mark was first seen.
    since: u64,
}

/// The empty stretch of a plan (one revision with no task) and the starts counted in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct EmptyStretch {
    mark: Mark,
    starts: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct IssuedStart {
    id: String,
    mark: Mark,
}

/// What the reminder keeps of a conversation root between requests.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PlanReminderState {
    #[serde(default)]
    responses: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quiet: Option<Quiet>,
    /// The stalled-plan reminder is owed no more for this mark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stalled_given: Option<Mark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    empty: Option<EmptyStretch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    empty_given: Option<Mark>,
    /// A restored root's first request is the one of a boundary that may change the tools or
    /// retry a saved input; nothing is added before it has been answered.
    #[serde(skip)]
    waiting_for_first_response: bool,
    /// Starts this root issued in the current empty stretch, until the runtime registers them.
    #[serde(skip)]
    issued: Vec<IssuedStart>,
    /// Registrations the runtime reported, until the next look at the plan.
    #[serde(skip)]
    registered: Vec<String>,
}

/// Which reminder is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Due {
    Stalled,
    Empty,
}

impl PlanReminderState {
    /// Whether there is nothing to save: only what is kept in the snapshot counts.
    pub(crate) fn is_unused(&self) -> bool {
        self.responses == 0
            && self.quiet.is_none()
            && self.stalled_given.is_none()
            && self.empty.is_none()
            && self.empty_given.is_none()
    }

    /// The state of a root restored from a snapshot.
    pub(crate) fn restored(mut self) -> Self {
        self.waiting_for_first_response = true;
        self
    }

    /// A response of this root was accepted.
    pub(crate) fn response_accepted(&mut self) {
        self.responses = self.responses.saturating_add(1);
        self.waiting_for_first_response = false;
    }

    /// This root began an assignment (`id` is what the runtime reports on registering it).
    /// Counted only if the plan was last seen empty, and the runtime registers it before the
    /// plan changes.
    pub(crate) fn start_issued(&mut self, id: String) {
        let Some(stretch) = &self.empty else {
            return;
        };
        if self.issued.len() == PENDING_STARTS_MAX {
            self.issued.remove(0);
        }
        self.issued.push(IssuedStart {
            id,
            mark: stretch.mark.clone(),
        });
    }

    /// Registrations the runtime reported for this root's children and lanes.
    pub(crate) fn starts_registered(&mut self, ids: impl IntoIterator<Item = String>) {
        for id in ids {
            if self.issued.iter().any(|issued| issued.id == id) {
                if self.registered.len() == PENDING_STARTS_MAX {
                    self.registered.remove(0);
                }
                self.registered.push(id);
            }
        }
    }

    /// The plan the unfinished leaves are wanted of: the one counted so far, while its reminder
    /// could be due. The read lists them only if that plan is still at that revision.
    fn detail_mark(&self) -> Option<&Mark> {
        self.quiet
            .as_ref()
            .filter(|quiet| {
                self.responses.saturating_sub(quiet.since) >= STALLED_AFTER_RESPONSES
                    && self.stalled_given.as_ref() != Some(&quiet.mark)
            })
            .map(|quiet| &quiet.mark)
    }

    /// Takes what a read of the plan shows: a changed mark restarts the count and the empty
    /// stretch; registrations of starts issued in this very stretch join it.
    pub(in crate::conversation_plan) fn observe(&mut self, mark: &Mark, empty: bool) {
        if self.quiet.as_ref().map(|quiet| &quiet.mark) != Some(mark) {
            self.quiet = Some(Quiet {
                mark: mark.clone(),
                since: self.responses,
            });
        }
        if !empty {
            self.empty = None;
            self.issued.clear();
            self.registered.clear();
            return;
        }
        let same = self.empty.as_ref().map(|stretch| &stretch.mark) == Some(mark);
        if !same {
            self.empty = Some(EmptyStretch {
                mark: mark.clone(),
                starts: Vec::new(),
            });
            self.issued.clear();
            self.registered.clear();
            return;
        }
        let registered = std::mem::take(&mut self.registered);
        let stretch = self.empty.as_mut().expect("the stretch is the same one");
        for id in registered {
            let issued_here = self
                .issued
                .iter()
                .any(|issued| issued.id == id && issued.mark == *mark);
            if issued_here && !stretch.starts.contains(&id) && stretch.starts.len() < EMPTY_STARTS {
                stretch.starts.push(id.clone());
            }
            self.issued.retain(|issued| issued.id != id);
        }
    }

    pub(in crate::conversation_plan) fn empty_due(&self, mark: &Mark) -> bool {
        self.empty
            .as_ref()
            .is_some_and(|stretch| stretch.mark == *mark && stretch.starts.len() >= EMPTY_STARTS)
            && self.empty_given.as_ref() != Some(mark)
    }

    fn stalled_due(&self, mark: &Mark) -> bool {
        self.quiet.as_ref().is_some_and(|quiet| {
            quiet.mark == *mark
                && self.responses.saturating_sub(quiet.since) >= STALLED_AFTER_RESPONSES
        }) && self.stalled_given.as_ref() != Some(mark)
    }

    fn given(&mut self, due: Due, mark: Mark) {
        match due {
            Due::Stalled => self.stalled_given = Some(mark),
            Due::Empty => self.empty_given = Some(mark),
        }
    }
}

/// What one look at the plan under the owner's authority found.
pub(in crate::conversation_plan) struct Look {
    pub(in crate::conversation_plan) mark: Mark,
    pub(in crate::conversation_plan) empty: bool,
    /// The plan has no room left for the reminder's advice to be followed.
    pub(in crate::conversation_plan) full: bool,
    /// Whether an unfinished leaf is the root's own business; `None` when not asked for.
    pub(in crate::conversation_plan) own_business: Option<bool>,
}

impl AgentRuntime {
    pub(in crate::conversation_plan) fn look_at_plan(
        &self,
        caller: &Caller<'_>,
        detail: impl Into<PlanReminderDetail>,
    ) -> Result<Look, String> {
        let detail = detail.into();
        self.with_plan_authority(caller, |store, thread| {
            let read = store
                .conversation_plan_reminder_read(thread, detail)
                .map_err(super::storage_error)?;
            Ok(self.judge(thread, &read))
        })
    }

    pub(in crate::conversation_plan) fn judge(
        &self,
        thread: &str,
        read: &PlanReminderRead,
    ) -> Look {
        let own_business = read.open_leaves.as_ref().map(|leaves| {
            leaves.iter().any(|leaf| match &leaf.follow {
                PlanLeafFollow::Manual => true,
                PlanLeafFollow::Delegate { source_id } => source_id
                    .parse::<RunId>()
                    .is_ok_and(|child| self.delegate_ended(child)),
                PlanLeafFollow::Lane { terminal } => *terminal,
            })
        });
        Look {
            mark: Mark {
                identity: read
                    .plan_id
                    .clone()
                    .unwrap_or_else(|| format!("thread:{}", plan_id_for_thread(thread))),
                revision: read.revision,
            },
            empty: read.node_count == 0,
            full: read.node_count as usize >= PLAN_MAX_NODES
                || read.plan_bytes as usize >= PLAN_MAX_BYTES,
            own_business,
        }
    }
}

impl LoopState {
    /// Whether this run has a plan to remind about: a conversation root that holds the plan
    /// tools. Read from the tools the model was given, not from its role.
    pub(crate) fn plan_reminder_applies(&self) -> bool {
        super::conversation_root(self)
            && self
                .tool_specs
                .iter()
                .any(|spec| spec.name == "plan_update")
    }

    /// Looks at the plan once at a request boundary and, when a reminder is due and nothing
    /// forbids it, appends it as the last message of the input. Returns whether it was added.
    ///
    /// Observation never fails a request: whatever cannot be read (no store, a writer that is
    /// gone, a deleted conversation, a root that was replaced) simply adds nothing and is not
    /// read as an empty or a stalled plan.
    pub(crate) fn append_plan_reminder(
        &mut self,
        benchmark: bool,
        estimated: u64,
        window: u64,
    ) -> bool {
        if benchmark || !self.plan_reminder_applies() {
            return false;
        }
        let Some(runtime) = self.runtime() else {
            return false;
        };
        let may_add = !self.boundary_pending
            && !self.boundary_context_deferred
            && !self.plan_reminder.waiting_for_first_response;
        let detail = match self.plan_reminder.detail_mark().filter(|_| may_add) {
            Some(mark) => PlanReminderDetail::IfCurrent {
                plan_id: mark.identity.clone(),
                revision: mark.revision,
            },
            None => PlanReminderDetail::Marker,
        };
        let caller = Caller {
            run: self.caller_run_id(),
            mailbox: &self.task.mailbox,
        };
        let Ok(look) = runtime.look_at_plan(&caller, detail) else {
            return false;
        };
        let state = &mut self.plan_reminder;
        state.observe(&look.mark, look.empty);
        let due = if look.empty {
            state.empty_due(&look.mark).then_some(Due::Empty)
        } else if !look.full && look.own_business == Some(true) && state.stalled_due(&look.mark) {
            Some(Due::Stalled)
        } else {
            None
        };
        let Some(due) = due.filter(|_| may_add) else {
            return false;
        };
        if estimated.saturating_add(HEADROOM_TOKENS) >= window {
            return false;
        }
        let raw_start = self.context.messages.len();
        self.context.push_user(match due {
            Due::Stalled => STALLED_PLAN_REMINDER,
            Due::Empty => EMPTY_PLAN_REMINDER,
        });
        self.context
            .provenance
            .generated_since(&self.context.messages, raw_start);
        self.plan_reminder.given(due, look.mark);
        self.publish_message_count();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(revision: u64) -> Mark {
        Mark {
            identity: "plan-a".into(),
            revision,
        }
    }

    fn respond(state: &mut PlanReminderState, count: u64) {
        for _ in 0..count {
            state.response_accepted();
        }
    }

    /// Whether the stalled-plan reminder would be added at this boundary, given that an
    /// unfinished leaf is the root's own business.
    fn stalled_at(state: &mut PlanReminderState, revision: u64) -> bool {
        let mark = mark(revision);
        state.observe(&mark, false);
        state.stalled_due(&mark)
    }

    #[test]
    fn the_count_starts_at_the_response_that_changed_the_plan_and_fires_once() {
        let mut state = PlanReminderState::default();
        respond(&mut state, 5);
        // The response that made the plan is the 0th: the change is seen at its boundary.
        assert!(!stalled_at(&mut state, 1));
        respond(&mut state, 23);
        assert!(!stalled_at(&mut state, 1), "23 responses");
        respond(&mut state, 1);
        assert!(stalled_at(&mut state, 1), "24 responses");
        state.given(Due::Stalled, mark(1));
        // 25, 48 and every later count: not again for the same revision.
        for responses in [1, 23, 24, 24] {
            respond(&mut state, responses);
            assert!(!stalled_at(&mut state, 1));
        }
    }

    #[test]
    fn a_new_revision_starts_a_new_count_of_twenty_four() {
        let mut state = PlanReminderState::default();
        assert!(!stalled_at(&mut state, 1));
        respond(&mut state, 24);
        assert!(stalled_at(&mut state, 1));
        state.given(Due::Stalled, mark(1));
        respond(&mut state, 10);
        // A change seen now restarts the count from here, not from the earlier one.
        assert!(!stalled_at(&mut state, 2));
        respond(&mut state, 23);
        assert!(!stalled_at(&mut state, 2));
        respond(&mut state, 1);
        assert!(stalled_at(&mut state, 2));
    }

    #[test]
    fn looking_again_at_an_unchanged_plan_never_restarts_the_count() {
        let mut state = PlanReminderState::default();
        assert!(!stalled_at(&mut state, 3));
        for _ in 0..23 {
            respond(&mut state, 1);
            // A read, a no-op update or a link refresh leaves the revision as it is.
            assert!(!stalled_at(&mut state, 3));
        }
        respond(&mut state, 1);
        assert!(stalled_at(&mut state, 3));
    }

    #[test]
    fn the_count_runs_whether_or_not_a_leaf_is_the_roots_business_yet() {
        // A leaf that only becomes the root's business after 30 responses (its source ended
        // without any revision) is reminded of at the first boundary after that.
        let mut state = PlanReminderState::default();
        assert!(!stalled_at(&mut state, 4));
        respond(&mut state, 30);
        assert!(state.detail_mark().is_some());
        assert!(stalled_at(&mut state, 4));
        // A leaf that never becomes the root's business means no reminder and no new count.
        let mut waiting = PlanReminderState::default();
        assert!(!stalled_at(&mut waiting, 4));
        respond(&mut waiting, 100);
        assert!(waiting.stalled_due(&mark(4)));
        assert!(
            waiting.detail_mark().is_some(),
            "it is asked again at every boundary"
        );
        assert_eq!(waiting.quiet.as_ref().unwrap().since, 0);
    }

    #[test]
    fn the_detail_is_wanted_only_when_a_reminder_could_be_due() {
        let mut state = PlanReminderState::default();
        assert!(!state.detail_mark().is_some(), "nothing seen yet");
        assert!(!stalled_at(&mut state, 1));
        respond(&mut state, 23);
        assert!(!state.detail_mark().is_some());
        respond(&mut state, 1);
        assert!(state.detail_mark().is_some());
        state.given(Due::Stalled, mark(1));
        assert!(
            !state.detail_mark().is_some(),
            "already given for this revision"
        );
    }

    fn start(state: &mut PlanReminderState, revision: u64, id: &str) {
        state.start_issued(id.to_owned());
        state.starts_registered([id.to_owned()]);
        state.observe(&mark(revision), true);
    }

    #[test]
    fn two_different_registered_starts_in_one_empty_stretch_are_due_once() {
        let mut state = PlanReminderState::default();
        state.observe(&mark(0), true);
        start(&mut state, 0, "run-1");
        assert!(!state.empty_due(&mark(0)), "one start");
        start(&mut state, 0, "run-1");
        assert!(!state.empty_due(&mark(0)), "the same ID again");
        start(&mut state, 0, "lane:lane-1");
        assert!(state.empty_due(&mark(0)), "a delegate and a lane");
        state.given(Due::Empty, mark(0));
        start(&mut state, 0, "run-3");
        assert!(!state.empty_due(&mark(0)), "given once per stretch");
    }

    #[test]
    fn only_starts_the_root_issued_and_the_runtime_registered_are_counted() {
        let mut state = PlanReminderState::default();
        state.observe(&mark(0), true);
        // Registered but never issued by this root (a grandchild, a restored run).
        state.starts_registered(["run-9".to_owned(), "lane:other".to_owned()]);
        state.observe(&mark(0), true);
        // Issued but not registered (a refused admission): nothing is counted.
        state.start_issued("run-1".into());
        state.start_issued("run-2".into());
        state.observe(&mark(0), true);
        assert!(state.empty.as_ref().unwrap().starts.is_empty());
        // The registration may come at a later boundary of the same stretch.
        state.starts_registered(["run-1".to_owned()]);
        state.observe(&mark(0), true);
        state.starts_registered(["run-2".to_owned()]);
        state.observe(&mark(0), true);
        assert!(state.empty_due(&mark(0)));
    }

    #[test]
    fn a_plan_that_gets_a_task_or_is_cleared_leaves_the_stretch_and_its_starts_behind() {
        let mut state = PlanReminderState::default();
        state.observe(&mark(0), true);
        start(&mut state, 0, "run-1");
        // The start was issued while the plan was empty but registered after a task was added.
        state.start_issued("run-2".into());
        state.observe(&mark(1), false);
        state.starts_registered(["run-2".to_owned()]);
        state.observe(&mark(1), false);
        // Cleared: empty again, as a new stretch (add and clear are two revisions).
        state.observe(&mark(2), true);
        assert!(state.empty.as_ref().unwrap().starts.is_empty());
        start(&mut state, 2, "run-3");
        assert!(
            !state.empty_due(&mark(2)),
            "run-1 and run-2 are not carried over"
        );
        start(&mut state, 2, "run-4");
        assert!(state.empty_due(&mark(2)));
        // An add and a clear between two looks leave the same emptiness at a new revision.
        state.observe(&mark(4), true);
        assert!(state.empty.as_ref().unwrap().starts.is_empty());
        assert!(!state.empty_due(&mark(4)));
    }

    #[test]
    fn a_start_issued_before_the_plan_was_ever_seen_is_not_counted() {
        let mut state = PlanReminderState::default();
        state.start_issued("run-1".into());
        state.starts_registered(["run-1".to_owned()]);
        state.observe(&mark(0), true);
        assert!(state.empty.as_ref().unwrap().starts.is_empty());
    }

    #[test]
    fn what_is_kept_in_the_snapshot_survives_and_the_rest_starts_over() {
        let mut state = PlanReminderState::default();
        assert!(state.is_unused());
        respond(&mut state, 7);
        state.observe(&mark(2), true);
        start(&mut state, 2, "run-1");
        state.start_issued("run-2".into());
        assert!(!state.is_unused());
        let saved = serde_json::to_string(&state).unwrap();
        let restored: PlanReminderState = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored.responses, 7);
        assert_eq!(restored.empty, state.empty);
        assert!(restored.issued.is_empty() && !restored.waiting_for_first_response);
        assert!(restored.restored().waiting_for_first_response);
        // A record that predates the counters is measured from the restore.
        let old: PlanReminderState = serde_json::from_str("{}").unwrap();
        assert!(old.is_unused());
    }
}
