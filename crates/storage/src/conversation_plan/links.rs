//! The runtime's link between a leaf of a conversation's plan and an observable source.
//!
//! A link says: "the runtime keeps this leaf's state in step with that source". It is made
//! and fed only by the two typed internal calls, [`crate::StorageHandle::bind_conversation_plan_link`]
//! and [`crate::StorageHandle::project_conversation_plan_link`]; neither takes a
//! [`crate::conversation_plan::PlanOperation`] from a caller, so a source can never make the
//! plan do more than set the state of its own leaf.
//!
//! # Rules
//!
//! - One leaf has at most one active source and one source has at most one leaf.
//! - A link holds identities only. Plan text, briefs and reports are never copied into it.
//! - The model's own change of a tracked leaf's state to another value, and the leaf's
//!   removal, clearing or turning into a parent, **release** the link in the same
//!   transaction. A released link is kept (not deleted), so a late notice or a retried bind
//!   for the same source finds it released and does not bring it back. Changing the title,
//!   the notes or the weight, moving the leaf, or setting its state to the value it has,
//!   keeps the link.
//! - A notice carries a stamp; one older than the last applied is ignored. A notice for a
//!   leaf whose plan is no longer the owner's, or whose thread is deleted, ends the link
//!   without changing the plan.
//! - A notice that sets the state the leaf already has changes nothing: no revision and no
//!   event.

use event_bus::PlanTaskStatus;

/// The management relation a lane's link follows when the lane is opened: its first.
/// A detach or a reattach starts the next one, and a link only ever belongs to one.
pub const LANE_OPENING_RELATION: u64 = 1;

/// The source ID of the link of a lane under its `relation`th management relation. Each
/// relation has its own key, so the link of an earlier relation, once ended, is never found
/// again by a later one.
#[must_use]
pub fn lane_link_source_id(lane_id: &str, relation: u64) -> String {
    format!("{lane_id}:{relation}")
}

/// The lane a lane link's source ID names.
#[must_use]
pub fn lane_of_link_source(source_id: &str) -> Option<&str> {
    source_id
        .rsplit_once(':')
        .map(|(lane_id, _)| lane_id)
        .filter(|lane_id| !lane_id.is_empty())
}

/// The state a managed lane shows its lead's plan leaf, from the lead's own view of the
/// ledger and nothing else. What the lead is not told is left out: a report of an older brief
/// or management relation, report and error text, and, under the summary policy, a report
/// that is not a closing one (it is neither notified nor projected into the plan).
///
/// | The lead's view of the lane | Leaf |
/// |---|---|
/// | closed by the lead or a human (also before the start) | `completed` |
/// | discarded (also before the start) | `interrupted` |
/// | intent made, never started | `pending` |
/// | intent stopped or cancelled before it started | `interrupted` |
/// | the current root was stopped, with no explicit resume since | `interrupted` |
/// | the current execution of the root ended by a confirmed cancel | `interrupted` |
/// | started, no current report, or `working` | `in_progress` |
/// | `waiting` / `blocked` (attached) | `blocked` |
/// | `ready` (waiting to be collected and closed), `failed` | `blocked` |
///
/// `root_ended` is whether the lane's current root is stopped (its delivery destination holds a
/// Stop for the root and generation, until an explicit resume) or its current execution ended by
/// a confirmed cancel (see `lane_root_ended`); a Stop or cancel of an older root or execution
/// never counts, and a report of the lane is not what tells a cancel from a failure.
#[must_use]
pub fn lane_plan_status(
    lane: &crate::lanes::LaneRecord,
    latest_report: Option<&crate::lanes::LaneReport>,
    close: Option<event_bus::lane::LaneCloseKind>,
    root_ended: bool,
) -> PlanTaskStatus {
    use crate::lanes::{LanePolicy, LaneStatus};
    use event_bus::lane::LaneCloseKind;
    match close {
        Some(LaneCloseKind::LeadClosed | LaneCloseKind::HumanClosed) => {
            return PlanTaskStatus::Completed;
        }
        Some(LaneCloseKind::Discarded) => return PlanTaskStatus::Interrupted,
        None => {}
    }
    if lane.start_blocked_reason.is_some() && !lane.is_started() {
        return PlanTaskStatus::Interrupted;
    }
    if !lane.is_started() {
        return PlanTaskStatus::Pending;
    }
    if root_ended {
        return PlanTaskStatus::Interrupted;
    }
    let current = latest_report.filter(|report| {
        report.management_revision == lane.management_revision
            && report.brief_revision == lane.brief_revision
    });
    match current.map(|report| report.status) {
        None | Some(LaneStatus::Working) => PlanTaskStatus::InProgress,
        Some(LaneStatus::Waiting | LaneStatus::Blocked) if lane.policy == LanePolicy::Summary => {
            PlanTaskStatus::InProgress
        }
        Some(
            LaneStatus::Waiting | LaneStatus::Blocked | LaneStatus::Ready | LaneStatus::Failed,
        ) => PlanTaskStatus::Blocked,
    }
}

/// Whether the lead's view of a lane (the same inputs as [`lane_plan_status`]) shows work that
/// ended without the lane being closed as done: its current report is `failed`, it was
/// discarded, its creation was stopped or cancelled before it started, or its current root
/// was stopped or cancelled. `pending`, `working`, `waiting`, `blocked`, `ready` and a close as
/// done are not an end of this kind. `lane_plan_status` folds `failed` and `ready` into the
/// same `blocked` leaf, so the plan reminder (which must not nudge about a lane that is only
/// waiting to be collected) reads the distinction here, next to the table that folds it.
#[must_use]
pub fn lane_plan_terminal(
    lane: &crate::lanes::LaneRecord,
    latest_report: Option<&crate::lanes::LaneReport>,
    close: Option<event_bus::lane::LaneCloseKind>,
    root_ended: bool,
) -> bool {
    use crate::lanes::LaneStatus;
    use event_bus::lane::LaneCloseKind;
    match close {
        Some(LaneCloseKind::Discarded) => return true,
        Some(LaneCloseKind::LeadClosed | LaneCloseKind::HumanClosed) => return false,
        None => {}
    }
    if !lane.is_started() {
        return lane.start_blocked_reason.is_some();
    }
    if root_ended {
        return true;
    }
    latest_report.is_some_and(|report| {
        report.management_revision == lane.management_revision
            && report.brief_revision == lane.brief_revision
            && report.status == LaneStatus::Failed
    })
}

/// What kind of source a link follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlanLinkKind {
    /// A run a conversation root delegated (`source_id` is its run ID).
    Delegate,
    /// A lane a lead manages (`source_id` is its lane ID).
    Lane,
}

impl PlanLinkKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Delegate => "delegate",
            Self::Lane => "lane",
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "delegate" => Some(Self::Delegate),
            "lane" => Some(Self::Lane),
            _ => None,
        }
    }
}

/// The source of a link, as its owner names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanLinkSource {
    pub kind: PlanLinkKind,
    pub source_id: String,
    /// The run of the owner that made the link, kept for audit; never an authority.
    pub parent_run_id: Option<String>,
    /// The source's management generation (a lane's); 0 where the source has none.
    pub generation: u64,
}

/// Which leaf a bind takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanLinkTarget {
    /// A leaf the plan has: not completed, with no active source.
    Existing { task_id: String },
    /// A new top-level leaf with this title, added by the bind.
    Create { title: String },
}

/// A request to link a source to a leaf of the plan of `thread_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanLinkBind {
    /// The thread that owns the plan. The caller resolves it; the model never names it.
    pub thread_id: String,
    pub source: PlanLinkSource,
    pub target: PlanLinkTarget,
    /// The state the leaf has once linked.
    pub initial_status: PlanTaskStatus,
    pub stamp: u64,
}

/// Whether a notice may set the state of a leaf that is not started or is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionGuard {
    /// Whatever state the leaf has.
    Any,
    /// Only a leaf that is `pending` or `in_progress` (a source that cannot be observed
    /// any more is given up on, but a state it already reported stays).
    OnlyWhileActive,
    /// The source's tracking ends with this notice: the leaf takes the state, finished work
    /// included, and the link is released in the same transaction.
    End,
}

/// The source a leaf currently follows, as a plan read reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CurrentPlanLink {
    /// A run the plan's thread delegated (its run ID).
    Delegate { run_id: String },
    /// A lane the thread currently manages (its lane ID).
    Lane { lane_id: String },
}

/// An active link of a plan read: the leaf and the source it follows now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanNodeLinkRead {
    pub task_id: String,
    pub link: CurrentPlanLink,
}

/// A tree page and the current links of the plan, read in one snapshot. Links whose row is
/// unreadable are left out and counted in `links.skipped`.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanTreeWithLinks {
    pub page: super::PlanTreePage,
    pub links: crate::lenient::Lenient<Vec<PlanNodeLinkRead>>,
}

/// A plan summary and the current links of the plan, read in one snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanSummaryWithLinks {
    pub summary: super::PlanSummary,
    pub links: crate::lenient::Lenient<Vec<PlanNodeLinkRead>>,
}

/// A notice of the state a source is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanLinkProjection {
    pub kind: PlanLinkKind,
    pub source_id: String,
    /// The owner's management generation the notice was computed under (a lane's); `None`
    /// where the source has none. A notice for another generation is ignored.
    pub generation: Option<u64>,
    pub stamp: u64,
    pub status: PlanTaskStatus,
    pub guard: ProjectionGuard,
    /// The run whose observation produced the notice, for the change event's audit field.
    pub source_run_id: Option<String>,
}

/// What a link call found or did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanLinkOutcome {
    /// A new link. `created` is whether the bind added the leaf.
    Bound {
        plan_id: String,
        task_id: String,
        created: bool,
    },
    /// The source was linked to this owner's leaf already; nothing changed.
    AlreadyBound { plan_id: String, task_id: String },
    /// The source's link ended earlier; nothing changed and it stays ended.
    Released,
    /// No link exists for the source.
    NotLinked,
    /// The notice is older than one applied already; nothing changed.
    Stale,
    /// The link is current. The leaf holds the notice's state (or the guard kept its own).
    Projected,
}

/// One link as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanLinkView {
    pub kind: PlanLinkKind,
    pub source_id: String,
    pub plan_id: String,
    pub task_id: String,
    pub owner_thread_id: String,
    pub parent_run_id: Option<String>,
    pub generation: u64,
    pub stamp: u64,
    pub active: bool,
}

/// What `lane_open` asks of its lead's plan when it creates a lane (see
/// [`crate::StorageHandle::create_lane_with_plan_link`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneLinkRequest {
    /// The leaf the call named; `None` makes a top-level leaf.
    pub task_id: Option<String>,
    /// The title of a made leaf, and the one used instead when the first holds a secret.
    pub title: String,
    pub fallback_title: String,
    /// The run that opened the lane, kept for audit only.
    pub parent_run_id: Option<String>,
}

/// A lane created together with its leaf.
#[derive(Debug)]
pub struct LaneLinked {
    pub creation: crate::lanes::LaneCreation,
    /// The plan change the link made, or what the link already was (see
    /// [`PlanApplied::link`]); `None` when the lane gets no leaf.
    pub applied: Option<crate::conversation_plan::PlanApplied>,
    /// Why a leaf the call did not name could not be made; the lane exists regardless.
    pub link_error: Option<crate::StorageError>,
}
