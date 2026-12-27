//! Duration lines of the cold startup and recovery steps, saved by the core log.
//!
//! It lives in the lowest crate that takes those steps, so that `runtime` and
//! `evorch-core` log to the same target.

use std::time::Instant;

/// Target of the startup duration lines. A line holds a fixed site name, a fixed
/// outcome, generated IDs, counts and elapsed times only: never error text,
/// request or tool content.
pub const STARTUP_TIMING_LOG_TARGET: &str = "startup_timing";

/// Run `step` once and log how long it took and whether it failed. The result
/// is returned as it is; the error is not looked at.
pub fn timed_startup_step<T, E>(
    site: &'static str,
    manifest_id: Option<&str>,
    step: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let started = Instant::now();
    let result = step();
    tracing::info!(
        target: STARTUP_TIMING_LOG_TARGET,
        site,
        manifest_id,
        outcome = if result.is_ok() { "ok" } else { "err" },
        elapsed_us = started.elapsed().as_micros() as u64,
    );
    result
}
