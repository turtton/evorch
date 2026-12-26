//! F4-P: start the product — the ordinary `evorch-core` entry, built without
//! features and handed over as an immutable artifact — in directories of its
//! own, observe it from outside, and take it back completely.
//!
//! What this fixture is: a way to run a *separately built* binary through its
//! real arguments, config and public wire. What it is not: evidence that two
//! products hand over to each other. A harness that execs into the product
//! (see `tests/f4_product_fixture.rs`) measures the product's side only.
//!
//! The product gains nothing for this: no flag, no environment variable, no
//! feature. `CARGO_MANIFEST_DIR` and `CARGO_BIN_EXE_*` are read at run time
//! only, never with a compile-time macro.
//!
//! On macOS (ADR 0054, "Other `/proc` checks": test support) the reaper and the
//! observation have darwin modules: there is no subreaper, no pidfd and no
//! `/proc`, so the reaper passes the leader's pipes over a Unix socket and takes
//! the family back as one process group (`test_support::darwin_family`). The
//! old-core exec stand-in and the interval measurements stay Linux-only.
#![allow(dead_code)]

#[path = "product_exec/artifact.rs"]
pub mod artifact;
#[path = "product_exec/env.rs"]
pub mod env;
#[cfg(target_os = "linux")]
#[path = "product_exec/intervals.rs"]
pub mod intervals;
#[path = "product_exec/launch.rs"]
pub mod launch;
#[path = "product_exec/measure.rs"]
pub mod measure;
#[path = "product_exec/names.rs"]
pub mod names;
#[cfg(target_os = "linux")]
#[path = "product_exec/observe.rs"]
pub mod observe;
#[cfg(target_os = "macos")]
#[path = "product_exec/observe_darwin.rs"]
pub mod observe;
#[cfg(target_os = "linux")]
#[path = "product_exec/old_core.rs"]
pub mod old_core;
#[path = "product_exec/process.rs"]
pub mod process;
#[cfg(target_os = "linux")]
#[path = "product_exec/reaper.rs"]
pub mod reaper;
#[cfg(target_os = "macos")]
#[path = "product_exec/reaper_darwin.rs"]
pub mod reaper;
#[path = "product_exec/wire.rs"]
pub mod wire;
