//! Standalone composition root and transports (ADR 0045 P7a).
pub mod admin_composition;
pub mod allocator;
pub mod backend;
mod blocking;
pub mod connect_stdio;
pub(crate) mod connection_log;
pub mod federation;
pub mod federation_admin;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub mod handoff_description;
pub mod instance;
pub mod lifecycle;
pub mod logging;
pub mod malloc_trim;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub mod planned_bootstrap;
pub mod restart;
#[cfg(all(
    test,
    any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
))]
#[path = "../shared-test-support/signal_entry.rs"]
pub(crate) mod signal_test_entry;
// The shared entry shim names the darwin mask by crate name, in this crate's tests and in the
// integration tests alike.
#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
extern crate self as evorch_core;
// Only the core bootstrap installs graph recovery; embedded hosts remain legacy.
pub mod recovery_admin;
pub mod recovery_service;
pub mod recovery_startup;
pub(crate) mod renderer;
pub mod unix;
pub mod web_access;
pub mod web_ui_digest;
