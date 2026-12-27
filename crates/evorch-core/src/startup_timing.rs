//! The main sections of a serving core's cold start, on one clock.
//! Lines go to [`storage::STARTUP_TIMING_LOG_TARGET`].

use std::time::Instant;
use storage::STARTUP_TIMING_LOG_TARGET;

/// The origin of `since_serve_ms`, taken on the first line of `serve()`.
#[derive(Debug, Clone, Copy)]
pub struct ServeClock(Instant);

impl ServeClock {
    pub fn start() -> Self {
        Self(Instant::now())
    }

    pub fn since_serve_ms(&self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }
}

/// Logs each section of `serve()` as it ends.
#[derive(Debug)]
pub struct Timeline {
    clock: ServeClock,
    last: Instant,
}

impl Timeline {
    pub fn new(clock: ServeClock) -> Self {
        Self {
            clock,
            last: clock.0,
        }
    }

    /// The section `step` ended: `step_ms` since the previous mark.
    pub fn mark(&mut self, step: &'static str) {
        let now = Instant::now();
        tracing::info!(
            target: STARTUP_TIMING_LOG_TARGET,
            site = format!("serve.{step}").as_str(),
            step_ms = now.duration_since(self.last).as_millis() as u64,
            since_serve_ms = self.clock.since_serve_ms(),
        );
        self.last = now;
    }
}
