//! Test-only composition root; scenarios live in `tests/`.
//!
//! A library target keeps the workspace valid when Crane replaces integration
//! tests with dependency-only dummy sources. Production adapters stay separate.

#[cfg(any(target_os = "linux", windows))]
pub mod update_driver;
