//! The core side of remote execution in cloud lanes (ADR 0056). No product path installs it
//! yet, so every run executes locally.

mod interruptions;
#[cfg(unix)]
mod journal;
pub(crate) mod recovery;
mod refusal;
#[cfg(unix)]
mod route;
#[cfg(all(unix, any(test, feature = "recovery-test-support")))]
pub mod testing;
#[cfg(unix)]
mod view;

pub use interruptions::CloudInterruptionLedger;
pub(crate) use interruptions::{CLOUD_REUSED_TOOL_ID, CloudInterruptions, ENVIRONMENT_INTERRUPTED};
#[cfg(unix)]
pub use journal::StoreJournal;
#[cfg(unix)]
pub use recovery::RecoveryEnvironmentSource;
pub(crate) use refusal::{Refusal, refusal_before_write};
#[cfg(unix)]
pub use route::CloudExecution;
#[cfg(unix)]
pub use view::journal_view;

/// A run that used a cloud environment never falls back to this machine.
pub(crate) const RAN_IN_CLOUD: &str = "This run ran in a cloud environment before, but its cloud \
     binding cannot be confirmed now; it is not run locally.";

/// What stops a run when a call `run_js` made in the environment is not known to have
/// ended. The call may not even have been sent.
pub(crate) const CLOUD_CHILD_UNCONFIRMED: &str = "a call run_js made in the cloud environment may \
     still be running; its stop was not confirmed";

/// Whether an environment runs this tool in a cloud run.
pub(crate) fn is_environment_tool(name: &str) -> bool {
    #[cfg(unix)]
    {
        remote_exec::ENVIRONMENT_TOOLS.contains(&name)
    }
    #[cfg(not(unix))]
    {
        let _ = name;
        false
    }
}
