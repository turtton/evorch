//! Tool execution inside a cloud lane environment (ADR 0056).
//!
//! * [`layout`]: where everything lives below the environment's root.
//! * [`protocol`]: the JSON Lines stream between the core and the executor (version 1).
//! * [`ledger`]: the per-call records and the environment-wide execution gate.
//! * [`server`]: the executor process behind the `evorch-tool-executor` binary.
//! * [`install`] and [`connect`]: placing the executor bundle and starting it through a
//!   [`cloud::CloudProvider`].
//! * [`session`]: the core side that dispatches calls to live executors.
//!
//! The layout, the protocol, the records and the gate are contracts that later parts of
//! cloud lanes build on. In short: a call's result is a different fact from the proof that
//! everything it started has stopped. Only that proof (a durable `.stop` record) releases
//! the gate, and a missing record never means "not executed".

#![cfg(unix)]

/// The tools offered in an environment, which a cloud run therefore executes there. `run_js`
/// runs in the core, and everything that outlives a call is not offered.
pub const ENVIRONMENT_TOOLS: [&str; 8] = [
    "read",
    "write",
    "edit",
    "apply_patch",
    "grep",
    "code_symbols",
    "git_diff",
    "shell",
];

// The side that runs inside the environment is Linux only: the executor needs the Linux
// process guard. The core side builds on every unix target.
#[cfg(target_os = "linux")]
mod call_thread;
pub mod connect;
// The core side only reads its deadlines.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod faults;
#[cfg(target_os = "linux")]
mod gate;
pub mod install;
#[cfg(target_os = "linux")]
mod io;
pub mod layout;
#[cfg(target_os = "linux")]
pub mod ledger;
pub mod protocol;
#[cfg(target_os = "linux")]
pub mod server;
pub mod session;
#[cfg(feature = "test-support")]
pub mod testing;
