//! The process primitives of the exec boundary, one module per platform (ADR 0054 D1).
//!
//! `linux` holds the `/proc` reads that the Linux exec boundary (`handoff`) and the cold launch
//! (`LaunchGuard::adopt`) use, moved here unchanged. `darwin` holds their macOS equivalents and
//! the macOS-only parts of the boundary (the `SETEXEC` exec, the pipe ticket, the signal reader
//! and observer, the adoption deadline). ADR 0054 step 1 adds them; nothing in the product calls
//! the `darwin` module until the later steps wire it in.
#[cfg(target_os = "macos")]
pub mod darwin;
#[cfg(target_os = "linux")]
pub mod linux;
