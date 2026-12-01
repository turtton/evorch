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
