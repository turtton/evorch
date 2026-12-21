//! The Seatbelt (`sandbox-exec`) tool sandbox backend for macOS (ADR 0052).
//!
//! The profile compiler builds on every Unix, so its precedence, quoting and
//! size rules are tested on Linux as well. The launch path, [`SeatbeltSandbox`],
//! exists on macOS only and is not reachable from production yet:
//! [`crate::platform::detect`] keeps reporting macOS as unavailable until the
//! remaining steps of the ADR are done.

mod base;
#[cfg(target_os = "macos")]
mod home;
#[cfg(target_os = "macos")]
mod launch;
mod profile;

#[cfg(target_os = "macos")]
pub use launch::{SANDBOX_EXEC, SeatbeltSandbox};
pub use profile::{SeatbeltProfile, system_arg_max};
