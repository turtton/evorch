//! The sandbox of one prebuilt program that needs nothing from the host (the
//! `run_js` worker, ADR 0039): bubblewrap ([`bwrap`]) where it exists, and
//! Seatbelt on macOS (ADR 0052, step 10).

#[cfg(not(target_os = "macos"))]
mod bwrap;

#[cfg(target_os = "macos")]
pub use crate::seatbelt::MinimalSandbox;
#[cfg(not(target_os = "macos"))]
pub use bwrap::{MinimalSandbox, Mount};
