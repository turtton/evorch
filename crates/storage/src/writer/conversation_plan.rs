//! The conversation plan's writes and reads through the single writer.

use super::{Command, StorageHandle};
use crate::StorageError;
use crate::conversation_plan::{
    PlanApplied, PlanHistoryPage, PlanLinkBind, PlanLinkKind, PlanLinkProjection, PlanLinkView,
    PlanReminderDetail, PlanReminderRead, PlanSummary, PlanSummaryWithLinks, PlanTaskRead,
    PlanTreePage, PlanTreeWithLinks, PlanUpdate,
};
use crate::repo::conversation_plan::{self as repo, WriteRequest};

impl StorageHandle {
    /// Applies the model's batch of plan operations to the plan of `update.thread_id`.
    ///
    /// One transaction checks the thread, compares `expected_revision` with the plan's
    /// revision, validates the whole batch, rewrites the projection and stores the one
    /// change event with its history row. Any failure leaves nothing behind. A batch that
    /// changes nothing returns `changed == false` without a revision or an event.
    /// The returned `event` is the stored change: the caller publishes it to the bus as a
    /// notification only, because the recorder never stores this event kind.
    ///
    /// # Errors
    /// `StaleRevision { kind: "conversation_plan" }`, `ConversationPlan(..)` for a
    /// refused batch, `SecretDetected`, `LimitExceeded` (event size), `Tombstoned` or a closed
    /// writer.
    pub fn update_conversation_plan(
        &self,
        update: PlanUpdate,
    ) -> Result<PlanApplied, StorageError> {
        self.request(|reply| Command::ConversationPlan(WriteRequest::Update(update), reply))
    }

    /// The runtime's reconciliation: every `in_progress` leaf of the thread's plan becomes
    /// `interrupted` in one revision (cause `runtime_interrupt`). A plan with no such leaf,
    /// or a thread with no plan, is left alone (`changed == false`).
    ///
    /// # Errors
    /// As [`Self::update_conversation_plan`], except for the revision check.
    pub fn reconcile_conversation_plan(
        &self,
        thread_id: &str,
        source_run_id: Option<&str>,
    ) -> Result<PlanApplied, StorageError> {
        let request = WriteRequest::Reconcile {
            thread_id: thread_id.to_owned(),
            source_run_id: source_run_id.map(str::to_owned),
        };
        self.request(|reply| Command::ConversationPlan(request, reply))
    }

    /// Links a source to a leaf of the plan of `bind.thread_id`: takes the named leaf or adds
    /// a top-level one, sets its first state and records the link, in one transaction and one
    /// revision (cause `runtime_link`; none when the leaf already had the state). A source
    /// already linked by the same owner returns [`PlanLinkOutcome::AlreadyBound`] and one
    /// whose link ended returns [`PlanLinkOutcome::Released`]; neither changes anything. The
    /// result's `link` names the outcome.
    ///
    /// # Errors
    /// `ConversationPlan(UnknownTask | ForeignTask | LinkTargetNotLeaf | LinkTargetCompleted |
    /// LinkTargetTaken | TooManyNodes ..)` for a leaf or a plan that cannot take the link,
    /// `SecretDetected`, `Tombstoned` or a closed writer.
    pub fn bind_conversation_plan_link(
        &self,
        bind: PlanLinkBind,
    ) -> Result<PlanApplied, StorageError> {
        self.request(|reply| Command::ConversationPlan(WriteRequest::LinkBind(bind), reply))
    }

    /// Creates a lane (as [`Self::create_lane`] does) and, for a lane its lead manages, the leaf
    /// of the lead's plan that follows it, in one transaction: the lane's rows, the plan
    /// revision, its change event and the link commit together or not at all. A named leaf that
    /// cannot be taken fails the call and leaves no lane. A leaf the call did not name that
    /// cannot be made (the plan is full, say) does not stop the lane: it is created and
    /// `link_error` says why. A retry of the creation key finds the lane and the link it has,
    /// made or ended, and never makes a second or a revived one.
    ///
    /// # Errors
    /// As [`Self::create_lane`], and for a named leaf as [`Self::bind_conversation_plan_link`].
    pub fn create_lane_with_plan_link(
        &self,
        new: crate::lanes::NewLane,
        link: crate::conversation_plan::LaneLinkRequest,
    ) -> Result<crate::conversation_plan::LaneLinked, StorageError> {
        self.request(|reply| Command::LaneLinked(Box::new((new, link)), reply))
    }

    /// Sets the state of the leaf linked to a source (cause `runtime_link`). A notice that
    /// holds the state the leaf has, is older than one applied, or names a link that ended or
    /// does not exist changes nothing: no revision and no event. The result's `link` names
    /// which.
    ///
    /// # Errors
    /// `SecretDetected`, `LimitExceeded` (event size) or a closed writer.
    pub fn project_conversation_plan_link(
        &self,
        notice: PlanLinkProjection,
    ) -> Result<PlanApplied, StorageError> {
        self.request(|reply| Command::ConversationPlan(WriteRequest::LinkProject(notice), reply))
    }

    /// Makes the leaf of a lane's link (`source_id` as [`crate::conversation_plan::lane_link_source_id`]
    /// names it) hold the state the lane has now. The lane's state, its management relation
    /// and its lead are read in the same transaction that writes the leaf, so a call that is
    /// late, repeated or out of order cannot leave an older state: nothing a caller passes
    /// decides the state. A lane no longer managed by the link's owner under the relation the
    /// link was made for ends the link (see [`PlanLinkOutcome`]). The same state again changes
    /// nothing: no revision and no event.
    ///
    /// # Errors
    /// `SecretDetected`, `LimitExceeded` (event size) or a closed writer.
    pub fn sync_lane_plan_link(&self, source_id: &str) -> Result<PlanApplied, StorageError> {
        let request = WriteRequest::LaneSync {
            source_id: source_id.to_owned(),
        };
        self.request(|reply| Command::ConversationPlan(request, reply))
    }

    /// Whether `task_id` is an open leaf of the plan of `thread_id` that no source follows:
    /// what a bind with that target needs. Reads only.
    ///
    /// # Errors
    /// `ConversationPlan(UnknownTask | ForeignTask | LinkTargetNotLeaf | LinkTargetCompleted |
    /// LinkTargetTaken)`, `Tombstoned` or a closed writer.
    pub fn check_conversation_plan_link_target(
        &self,
        thread_id: &str,
        task_id: &str,
    ) -> Result<(), StorageError> {
        let (thread, task) = (thread_id.to_owned(), task_id.to_owned());
        self.lane_job(false, move |conn| {
            repo::check_link_target(conn, &thread, &task)
        })
    }

    /// Every link, ended ones included, of the plan owned by `thread_id`.
    ///
    /// # Errors
    /// A closed writer.
    pub fn conversation_plan_links(
        &self,
        thread_id: &str,
    ) -> Result<Vec<PlanLinkView>, StorageError> {
        let thread = thread_id.to_owned();
        self.lane_job(false, move |conn| repo::links_of_thread(conn, &thread))
    }

    /// The links of `kind` that are active, whichever thread owns them.
    ///
    /// # Errors
    /// A closed writer.
    pub fn active_conversation_plan_links(
        &self,
        kind: PlanLinkKind,
    ) -> Result<Vec<PlanLinkView>, StorageError> {
        self.lane_job(false, move |conn| repo::active_links_of_kind(conn, kind))
    }

    /// Moves a plan, with its identity, revision and history, to another thread that has
    /// no plan. Returns whether a plan moved. A planned handoff does this itself when it
    /// commits; this call is for a caller that rebinds outside a handoff.
    ///
    /// # Errors
    /// `ConversationPlan(BindingConflict)` when the target has a plan, `Tombstoned`.
    pub fn rebind_conversation_plan(
        &self,
        from_thread: &str,
        to_thread: &str,
    ) -> Result<bool, StorageError> {
        let (from, to) = (from_thread.to_owned(), to_thread.to_owned());
        self.lane_job(true, move |conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let moved = repo::rebind_thread(&tx, &from, &to)?;
            tx.commit()?;
            Ok(moved)
        })
    }

    /// Installs the gate that holds this writer's plan writes at a point the test arms.
    /// Only in builds with the `plan-write-gate` feature.
    ///
    /// # Errors
    /// A closed writer.
    #[cfg(feature = "plan-write-gate")]
    pub fn install_plan_write_gate(
        &self,
        gate: std::sync::Arc<crate::plan_write_gate::PlanWriteGate>,
    ) -> Result<(), StorageError> {
        self.lane_job(false, move |_| {
            crate::plan_write_gate::install(gate);
            Ok(())
        })
    }

    /// The plan's revision and progress (revision 0, no plan ID: never created).
    ///
    /// # Errors
    /// `Tombstoned` or a closed writer.
    pub fn conversation_plan_summary(&self, thread_id: &str) -> Result<PlanSummary, StorageError> {
        let thread = thread_id.to_owned();
        self.lane_job(false, move |conn| repo::summary(conn, &thread))
    }

    /// [`Self::conversation_plan_summary`] and the links the thread's plan currently has,
    /// read in one snapshot. A link whose row, lane or receipts cannot be read is left out and
    /// counted; one that has ended is left out without being counted.
    ///
    /// # Errors
    /// `Tombstoned`, a database error or a closed writer.
    pub fn conversation_plan_summary_with_links(
        &self,
        thread_id: &str,
    ) -> Result<PlanSummaryWithLinks, StorageError> {
        let thread = thread_id.to_owned();
        self.lane_job(false, move |conn| repo::summary_with_links(conn, &thread))
    }

    /// The marker of the plan the runtime's reminder compares from one request to the next, with its
    /// open leaves and what follows them when `detail` is set. One read, no plan text.
    ///
    /// # Errors
    /// `Tombstoned` or a closed writer.
    pub fn conversation_plan_reminder_read(
        &self,
        thread_id: &str,
        detail: impl Into<PlanReminderDetail>,
    ) -> Result<PlanReminderRead, StorageError> {
        let thread = thread_id.to_owned();
        let detail = detail.into();
        self.lane_job(false, move |conn| {
            repo::reminder_read(conn, &thread, &detail)
        })
    }

    /// One page of the tree in display order. A cursor belongs to the revision that issued
    /// it: after the plan changed, it is refused with `StaleCursor`.
    ///
    /// # Errors
    /// `ConversationPlan(StaleCursor | InvalidCursor)`, `Tombstoned` or a closed writer.
    pub fn conversation_plan_tree(
        &self,
        thread_id: &str,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<PlanTreePage, StorageError> {
        let (thread, cursor) = (thread_id.to_owned(), cursor.map(str::to_owned));
        self.lane_job(false, move |conn| {
            repo::tree_page(conn, &thread, cursor.as_deref(), limit)
        })
    }

    /// [`Self::conversation_plan_tree`] and the links the thread's plan currently has, read
    /// in one snapshot (one page, one transaction). A link whose row, lane or receipts cannot
    /// be read is left out and counted; one that has ended is left out without being counted.
    ///
    /// # Errors
    /// As [`Self::conversation_plan_tree`], and a database error.
    pub fn conversation_plan_tree_with_links(
        &self,
        thread_id: &str,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<PlanTreeWithLinks, StorageError> {
        let (thread, cursor) = (thread_id.to_owned(), cursor.map(str::to_owned));
        self.lane_job(false, move |conn| {
            repo::tree_page_with_links(conn, &thread, cursor.as_deref(), limit)
        })
    }

    /// The full detail of one task.
    ///
    /// # Errors
    /// `ConversationPlan(UnknownTask | ForeignTask)`, `Tombstoned` or a closed writer.
    pub fn conversation_plan_task(
        &self,
        thread_id: &str,
        task_id: &str,
    ) -> Result<PlanTaskRead, StorageError> {
        let (thread, task) = (thread_id.to_owned(), task_id.to_owned());
        self.lane_job(false, move |conn| repo::task(conn, &thread, &task))
    }

    /// Change events of the plan after `after_revision`, oldest first, found through the
    /// history index (no scan of the event log).
    ///
    /// # Errors
    /// `Tombstoned` or a closed writer.
    pub fn conversation_plan_history(
        &self,
        thread_id: &str,
        after_revision: Option<u64>,
        limit: Option<u32>,
    ) -> Result<PlanHistoryPage, StorageError> {
        let thread = thread_id.to_owned();
        self.lane_job(false, move |conn| {
            repo::history(conn, &thread, after_revision, limit)
        })
    }
}
