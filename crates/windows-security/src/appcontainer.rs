//! Per-invocation, zero-capability Windows Less Privileged AppContainer.
//! Run a pinned program against a private snapshot with explicit grants.
//! The caller must supervise the Job until retirement is confirmed.
mod process;
mod profile;
mod session;
mod shell;
mod snapshot;
mod stage;
mod token;

pub use session::{Pipes, Preparation, Retired, RetiredProject, Session};
pub use shell::{Invocation, MediaTool, Verifier, git::NotRepository};
pub use snapshot::{Limits as SnapshotLimits, PendingEdit};
pub(crate) use token::ScratchOwner;

#[cfg(test)]
mod tests;
