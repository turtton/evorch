//! Per-invocation, zero-capability Windows Less Privileged AppContainer.
//! One pinned command interpreter runs against a private read-only snapshot.
//! The caller must supervise the Job until retirement is confirmed.
mod process;
mod profile;
mod session;
mod shell;
mod snapshot;
mod stage;
mod token;

pub use session::{Pipes, Retired, Session};
pub(crate) use token::ScratchOwner;

#[cfg(test)]
mod tests;
