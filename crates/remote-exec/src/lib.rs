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

mod call_thread;
pub mod connect;
mod faults;
mod gate;
pub mod install;
mod io;
pub mod layout;
pub mod ledger;
pub mod protocol;
pub mod server;
pub mod session;
#[cfg(feature = "test-support")]
pub mod testing;
