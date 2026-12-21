//! A separately linked Core with the production entry point and identical
//! tool catalog. Built only for Windows handoff verification, never packaged.
#[cfg(windows)]
include!("../../src/main.rs");

#[cfg(not(windows))]
fn main() {}
