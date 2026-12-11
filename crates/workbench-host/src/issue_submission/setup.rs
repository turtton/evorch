//! What the issue submission service needs from setup diagnostics, without
//! knowing how the host keeps summaries or registrations. A grant is produced
//! only from evidence that is current at that moment; it is never persisted.

use std::sync::Arc;

use issue_report::IssueDraftInput;
use storage::issue_submissions::{ExactFailure, SetupBinding, SetupProof};
use workbench_authority::VerifiedConnection;
use workbench_protocol::{errors::WorkbenchError, ids::OperationId};

/// Names the evidence a setup draft was prepared from.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SetupIdentity {
    pub summary_ref: String,
    pub fingerprint: String,
    pub selected: bool,
}

pub(crate) struct SetupGrant {
    pub identity: SetupIdentity,
    /// `None` when the evidence is not a reportable product problem.
    pub input: Option<IssueDraftInput>,
    live: Arc<dyn Fn() -> bool + Send + Sync>,
    exact: Option<ExactFailure>,
}

impl SetupGrant {
    pub fn new(
        identity: SetupIdentity,
        input: Option<IssueDraftInput>,
        live: Arc<dyn Fn() -> bool + Send + Sync>,
        exact: Option<ExactFailure>,
    ) -> Self {
        Self {
            identity,
            input,
            live,
            exact,
        }
    }

    /// The proof the ledger checks inside its transaction for `binding`.
    pub fn proof(&self, binding: &SetupBinding) -> SetupProof {
        SetupProof {
            binding: binding.clone(),
            live: self.live.clone(),
            exact: self.exact.clone(),
        }
    }
}

pub(crate) trait SetupSource: Send + Sync {
    /// Authorize a summary the caller quotes. `Err` when it is unknown to this
    /// caller; `Ok(None)` when it is known but its evidence changed since.
    fn grant(
        &self,
        actor: &VerifiedConnection,
        summary_ref: &OperationId,
    ) -> Result<Option<SetupGrant>, WorkbenchError>;

    /// The text of a summary the caller quotes, for attaching to a report the caller wrote.
    /// It needs only that the summary is the caller's own and the connection is alive: it
    /// reads no evidence and never needs the Settings assistant's workspace.
    fn summary_text(
        &self,
        actor: &VerifiedConnection,
        summary_ref: &OperationId,
    ) -> Result<String, WorkbenchError>;

    /// Re-establish the evidence a stored binding was prepared from, for the
    /// same live caller. `None` when any part of it is gone or has changed.
    fn verify(&self, actor: &VerifiedConnection, binding: &SetupBinding) -> Option<SetupGrant>;
}
