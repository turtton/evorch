//! The executor against `LocalProvider`, with the real binary and a real guard bundle
//! (`EVORCH_PROCESS_GUARD_BUNDLE`, from `scripts/guard-artifact.sh prepare`). The local
//! provider is not isolation; it stands in for an environment.
//!
//! Nothing here sleeps or bounds a wait: a test waits for a frame, for a FIFO a process
//! writes, or for an exit, and the runner detects a hang. Where the executor's own deadline
//! is what is tested, a fault plan shortens it.

#![cfg(target_os = "linux")]

// Part of the support serves only the fault-injection modules below.
#[cfg_attr(not(feature = "fault-injection"), allow(dead_code))]
mod support;

mod install;
mod layout;
mod ledger;
mod tools;

// The session pool; its tests that hold calls are behind fault injection.
#[cfg_attr(not(feature = "fault-injection"), allow(dead_code, unused_imports))]
mod session;

// These hold calls with the executor's test tools and fault plan.
#[cfg(feature = "fault-injection")]
mod execution;
#[cfg(feature = "fault-injection")]
mod gate;
