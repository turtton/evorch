//! Bounded online confirmation contracts. No persisted exploration or owner registry.
use super::{BindingInput, ConfirmedFamily, RetentionInput, ThreadRetentionPolicy};

/// Fixed per-candidate limits; the host measurement harness exercises these limits.
#[derive(Debug, Clone, Copy)]
pub struct OnlineBudget {
    pub members: usize,
    pub edges: u64,
    pub tasks: usize,
    pub side_effect_rows: usize,
    pub side_effect_bytes: u64,
    /// Usage-ledger rows one closure evaluation may examine to resolve run parents
    /// (reverse links and walk fallbacks); each run is read at most once per evaluation.
    pub ledger_scan_rows: u64,
}
/// The edge, ledger-row and side-effect limits were measured on real families (#1517 P0).
/// Measure again before changing them.
impl Default for OnlineBudget {
    fn default() -> Self {
        Self {
            members: 1_024,
            edges: 16_384,
            tasks: 256,
            side_effect_rows: 4_096,
            side_effect_bytes: 4 * 1024 * 1024,
            ledger_scan_rows: 131_072,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnlineClosure {
    pub threads: Vec<String>,
    pub runs: Vec<String>,
}
#[derive(Debug, Clone)]
pub struct OnlineRequest {
    /// Root-pair identity observed by preflight; compared inside the IMMEDIATE transaction.
    pub db_identity: String,
    pub seed: String,
    pub expected: OnlineClosure,
    pub input: RetentionInput,
    pub policy: ThreadRetentionPolicy,
    pub binding: BindingInput,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnlineOutcome {
    Ready(OnlineClosure),
    Hold(&'static str),
    Confirmed(ConfirmedFamily),
}
/// Memory-only callbacks invoked on the writer thread. Acquiring must atomically
/// compare the caller's admission stamps and seal, without waiting or I/O.
pub trait CommitFence: Send + Sync {
    fn try_seal(&self) -> Option<Box<dyn SealedCommit>>;
}
/// Drop unconditionally releases the seal (including rollback and unwinding).
/// `publish` is needed only when committing tombstones; it updates the shared
/// memory guard and cannot fail or do I/O.
pub trait SealedCommit: Send {
    fn publish(&mut self, confirmed: &ConfirmedFamily);
}
