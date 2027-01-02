//! String identifiers.
//!
//! Every id is a validated newtype: non-empty, at most
//! [`MAX_ID_BYTES`](crate::limits::MAX_ID_BYTES) bytes and free of control
//! characters. Deserialization applies the same check, so a value of one of
//! these types is always well formed. The one exception to the length is
//! [`MemoryId`], whose bound is
//! [`MAX_MEMORY_ID_BYTES`](crate::limits::MAX_MEMORY_ID_BYTES).

use crate::limits::{MAX_ID_BYTES, MAX_MEMORY_ID_BYTES};
use crate::validation::{ValidationError, check_line};
use std::fmt;

/// Check an id string.
pub fn validate_id(field: &'static str, value: &str) -> Result<(), ValidationError> {
    check_line(field, value, MAX_ID_BYTES, false)
}

macro_rules! wire_id {
    ($(#[$meta:meta])* $name:ident) => {
        wire_id!($(#[$meta])* $name, MAX_ID_BYTES);
    };
    ($(#[$meta:meta])* $name:ident, $max:expr) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash,
                 serde::Serialize, serde::Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// Build an id, rejecting malformed values.
            pub fn new(value: impl Into<String>) -> Result<Self, ValidationError> {
                let value = value.into();
                check_line(stringify!($name), &value, $max, false)?;
                Ok(Self(value))
            }

            /// The id as text.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = ValidationError;
            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

wire_id!(
    /// A project.
    ProjectId
);
wire_id!(
    /// A conversation thread.
    ThreadId
);
wire_id!(
    /// One agent run.
    RunId
);
wire_id!(
    /// A client process instance (one desktop window, browser tab or CLI call).
    ClientId
);
wire_id!(
    /// One connection between a client and the core.
    SessionId
);
wire_id!(
    /// A request, unique within its session. Replies and receipts are keyed by it.
    RequestId
);
wire_id!(
    /// A composer message across its delivery states.
    SubmissionId
);
wire_id!(
    /// A live event subscription.
    SubscriptionId
);
wire_id!(
    /// A tool approval request.
    ApprovalId
);
wire_id!(
    /// A question an agent asked.
    QuestionId
);
wire_id!(
    /// One `ask_user` call: the questions it created, answered together.
    QuestionGroupId
);
wire_id!(
    /// A message body stored apart from its message.
    BodyId
);
wire_id!(
    /// A user attachment uploaded before the command that references it.
    AttachmentId
);
wire_id!(
    /// A goal on a thread.
    GoalId
);
wire_id!(
    /// A scheduled reminder on a thread.
    ReminderId
);
wire_id!(
    /// A snapshot a subscription starts from.
    SnapshotId
);
wire_id!(
    /// Which core a peer talks to; derived from the configuration directory.
    CoreIdentity
);
wire_id!(
    /// Opaque position in a paged result.
    PageCursor
);
wire_id!(
    /// A capability as a peer spelled it. Unknown names are representable so a
    /// peer can name what it requires without this crate knowing it.
    CapabilityName
);

wire_id!(
    /// A process-local restart preparation attempt (not durable commit evidence).
    RestartId
);

wire_id!(
    /// One CLI invocation (`evorch run`), chosen by the client.
    InvocationId
);
wire_id!(
    /// One asynchronous operation, chosen by the client (any unique id, a UUID
    /// say) so that it can find the outcome again without resending. See
    /// [`crate::operation`].
    OperationId
);
wire_id!(
    /// A lesson of the memory area (shared management data, see [`crate::management`]).
    MemoryId,
    MAX_MEMORY_ID_BYTES
);
wire_id!(
    /// A self-improvement candidate (shared management data).
    ImprovementCandidateId
);
wire_id!(
    /// A reviewed proposal about one instruction file (`fp-` and 32 hex digits).
    FileProposalId
);
wire_id!(
    /// A group of evaluation members that is judged together.
    EvaluationGroupId
);
wire_id!(
    /// One member of an evaluation group.
    EvaluationMemberId
);
wire_id!(
    /// One evaluation job: a run, a report generation or a rejudge.
    EvaluationJobId
);

impl RunId {
    /// Orders two runs newest first, by when each was created.
    ///
    /// The runtime allocates a run's id as `run-` and a fixed-width, increasing time-ordered
    /// body, or, in the legacy form, an unpadded decimal sequence number. A longer id was
    /// therefore allocated later than a shorter one, and equally long ids order as text, which
    /// is numerically for the sequence numbers. Any other id that [`RunId::new`] accepts gets
    /// the same total order, and no creation time is inferred for it. Lists of runs sort with
    /// this one comparison so that their order cannot differ between a host and a client.
    pub fn cmp_newest_first(&self, other: &Self) -> std::cmp::Ordering {
        (other.0.len(), &other.0).cmp(&(self.0.len(), &self.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn newest_first(ids: &[&str]) -> Vec<String> {
        let mut runs: Vec<RunId> = ids.iter().map(|id| RunId::new(*id).unwrap()).collect();
        runs.sort_by(RunId::cmp_newest_first);
        runs.iter().map(|run| run.as_str().to_owned()).collect()
    }

    // Given: runs of the time-ordered form, in any order
    // When: they are sorted newest first / Then: the later body comes first
    #[test]
    fn time_ordered_ids_sort_newest_first() {
        assert_eq!(
            newest_first(&[
                "run-01k0000000000000000000000b",
                "run-01k0000000000000000000000c",
                "run-01k0000000000000000000000a",
            ]),
            [
                "run-01k0000000000000000000000c",
                "run-01k0000000000000000000000b",
                "run-01k0000000000000000000000a",
            ]
        );
    }

    // Given: legacy sequence numbers across a digit boundary
    // When: they are sorted newest first / Then: the order is numeric, which a text order is not
    #[test]
    fn sequence_numbers_sort_numerically_across_a_digit_boundary() {
        assert_eq!(
            newest_first(&["run-9", "run-10", "run-100", "run-2"]),
            ["run-100", "run-10", "run-9", "run-2"]
        );
    }

    // Given: legacy and time-ordered ids together
    // When: they are sorted newest first / Then: every time-ordered id precedes every legacy one
    #[test]
    fn time_ordered_ids_come_before_legacy_sequence_numbers() {
        assert_eq!(
            newest_first(&[
                "run-12345",
                "run-01k0000000000000000000000a",
                "run-7",
                "run-01k0000000000000000000000b",
            ]),
            [
                "run-01k0000000000000000000000b",
                "run-01k0000000000000000000000a",
                "run-12345",
                "run-7",
            ]
        );
    }

    // Given: ids the runtime never allocates / When: they are compared
    // Then: the order is total and decided by length, then text; equal ids are equal
    #[test]
    fn any_accepted_id_has_a_deterministic_place() {
        assert_eq!(
            newest_first(&["zeta", "alpha-long", "beta", "alpha"]),
            ["alpha-long", "alpha", "zeta", "beta"]
        );
        let id = RunId::new("run-1").unwrap();
        assert_eq!(id.cmp_newest_first(&id.clone()), std::cmp::Ordering::Equal);
    }
}
