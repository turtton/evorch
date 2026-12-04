//! The sandbox review setting a thread carries on its own, and the default the next new
//! thread of a project starts with.
//!
//! The global setting is the Features page's (`SandboxEscalationFeature`); a thread may
//! override it. Only a human actor can set or reset an override (the same rule as the
//! other commands that widen what a run may do), and never through an agent's tool.
use serde::{Deserialize, Serialize};

use crate::namespaces::settings::SandboxEscalationFeature;
use crate::{ids::ProjectId, ids::ThreadId, wire::Revision};

/// Where a thread's own setting came from. The value alone cannot tell: a thread can be set to
/// what the global setting already is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadReviewOrigin {
    /// A person chose it for this thread.
    Explicit,
    /// It was copied when the thread was created.
    Inherited,
}

/// A thread's own review setting. A thread without one follows the global setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadSandboxReview {
    pub value: SandboxEscalationFeature,
    pub origin: ThreadReviewOrigin,
}

/// Pin (`Some`) or release (`None`) a thread's own review setting. Releasing returns the
/// thread to the global setting and clears the project's next-thread default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetThreadSandboxReview {
    pub thread: ThreadId,
    /// The thread revision of the detail the person was looking at.
    pub expected_revision: Revision,
    pub value: Option<SandboxEscalationFeature>,
}

/// What a client that creates a thread asks for its review setting. Absent on a
/// command, the thread starts with the project's default at the moment it is created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum NewThreadReview {
    /// The person left the shield alone. `expected_default` is the project's next-thread
    /// default the client showed (`None`: it showed none). If the project's default is
    /// something else when the thread is created, nothing is created and the command is
    /// refused as a conflict, so a warning the person never saw is not acted on.
    Inherit {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_default: Option<SandboxEscalationFeature>,
    },
    /// The person chose this setting for the new thread.
    Set { value: SandboxEscalationFeature },
    /// The person chose to follow the global setting, and to clear the project's default.
    Reset,
}

impl NewThreadReview {
    /// Whether the person changed something, which only a human actor may do.
    pub fn is_explicit(&self) -> bool {
        !matches!(self, Self::Inherit { .. })
    }
}

/// The review setting the next new thread of a project starts with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewThreadDefaults {
    pub project: ProjectId,
    /// `None`: no thread of the project was ever given its own setting by a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_review: Option<SandboxEscalationFeature>,
}
