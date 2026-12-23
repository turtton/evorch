//! The Seatbelt (`sandbox-exec`) tool sandbox backend for macOS (ADR 0052).
//!
//! The profile compiler builds on every Unix, so its precedence, quoting and
//! size rules are tested on Linux as well. The launch path, [`SeatbeltSandbox`],
//! exists on macOS only, where [`crate::platform::detect`] returns it.

#[cfg(target_os = "macos")]
mod agent_sdk;
mod base;
#[cfg(target_os = "macos")]
mod home;
#[cfg(target_os = "macos")]
mod launch;
#[cfg(target_os = "macos")]
mod macho;
#[cfg(target_os = "macos")]
mod minimal;
mod profile;

#[cfg(target_os = "macos")]
pub use agent_sdk::AgentSdkSandbox;
#[cfg(target_os = "macos")]
pub use launch::{SANDBOX_EXEC, SeatbeltSandbox};
#[cfg(target_os = "macos")]
pub use minimal::MinimalSandbox;
pub use profile::{AgentSdkBoundary, SeatbeltProfile, system_arg_max};
