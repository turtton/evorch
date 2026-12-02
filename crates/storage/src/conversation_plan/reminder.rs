//! What the runtime's plan reminder reads of a plan: a small marker on every request, and,
//! only once a reminder could be due, the unfinished leaves and what follows each of them.
//! Nothing here carries plan text.

/// The marker of a thread's plan, with the unfinished leaves when they were asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanReminderRead {
    /// `None` until the plan's first change.
    pub plan_id: Option<String>,
    /// 0 until the first change; kept after `clear`.
    pub revision: u64,
    /// Every task, parents included.
    pub node_count: u32,
    /// The serialized size the plan limit counts.
    pub plan_bytes: u64,
    /// `Some` only when asked for: every leaf that is not `completed`, in plan order.
    pub open_leaves: Option<Vec<PlanOpenLeaf>>,
}

/// How much of the plan a reminder read returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanReminderDetail {
    /// The marker only.
    Marker,
    /// The marker and the open leaves.
    Always,
    /// The marker and, when that very plan is at that very revision in the same read, the open
    /// leaves; otherwise the marker only.
    IfCurrent { plan_id: String, revision: u64 },
}

impl From<bool> for PlanReminderDetail {
    fn from(leaves: bool) -> Self {
        if leaves { Self::Always } else { Self::Marker }
    }
}

/// A leaf without subtasks whose state is not `completed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanOpenLeaf {
    pub task_id: String,
    pub follow: PlanLeafFollow,
}

/// What keeps a leaf's state, as of the read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanLeafFollow {
    /// No active link: only the model changes it.
    Manual,
    /// A delegated run; the runtime decides whether it ended.
    Delegate { source_id: String },
    /// A lane the owner still manages under the link's relation. `terminal` is
    /// [`crate::conversation_plan::lane_plan_terminal`] of its ledger now. A lane the owner no
    /// longer manages, or that has no row, is never terminal here: its link is ended by the
    /// lane sync, not by the reminder.
    Lane { terminal: bool },
}
