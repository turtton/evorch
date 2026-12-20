//! Per-invocation, zero-capability Windows Less Privileged AppContainer.
//! Run a pinned inbox program against a private read-only snapshot.
//! The caller must supervise the Job until retirement is confirmed.
mod process;
mod profile;
mod session;
mod shell;
mod snapshot;
mod stage;
mod token;

pub use session::{Pipes, Retired, Session};
pub use shell::{Invocation, MediaTool, git::NotRepository};
pub(crate) use token::ScratchOwner;

#[cfg(test)]
mod tests;
