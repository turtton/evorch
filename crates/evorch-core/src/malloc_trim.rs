//! Periodic `malloc_trim(0)` for the long-running core process (#1093).
//!
//! glibc only returns memory to the OS automatically from the top of a heap. After hours of
//! uptime the core's single arena held roughly as much freed memory in its ordinary bins as it
//! had in use, and none of it was returned. `malloc_trim(0)` walks the bins and releases whole
//! free pages back to the OS. The task also logs one line per run (the arena's usage before the
//! trim, the return value and the time it took) so that the in-use trend can be observed.
//!
//! Only on Linux with glibc; elsewhere [`spawn_periodic`] does nothing.

/// How often the trim runs. One log line per period.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub const TRIM_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Main values of `mallinfo2`, in bytes.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapStats {
    /// Bytes obtained from the system (non-mmapped).
    pub arena: usize,
    /// Bytes in allocated chunks.
    pub uordblks: usize,
    /// Bytes in free chunks.
    pub fordblks: usize,
    /// Size of the top-most releasable chunk, the only part glibc trims by itself.
    pub keepcost: usize,
}

/// What one trim saw and did.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[derive(Debug, Clone, Copy)]
pub struct TrimReport {
    /// Heap statistics taken right before the trim.
    pub before: HeapStats,
    /// Return value of `malloc_trim`: 1 when memory was released, 0 when not.
    pub result: i32,
    pub elapsed: std::time::Duration,
}

/// Read the heap statistics, then call `malloc_trim(0)`. Blocks while glibc holds the arena
/// lock, so it must not run on an async worker thread.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn trim_once() -> TrimReport {
    // SAFETY: `mallinfo2` takes no arguments and returns a plain struct by value.
    let info = unsafe { libc::mallinfo2() };
    let before = HeapStats {
        arena: info.arena,
        uordblks: info.uordblks,
        fordblks: info.fordblks,
        keepcost: info.keepcost,
    };
    let started = std::time::Instant::now();
    // SAFETY: `malloc_trim` takes a plain integer and is safe to call from any thread.
    let result = unsafe { libc::malloc_trim(0) };
    TrimReport {
        before,
        result,
        elapsed: started.elapsed(),
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn log_report(report: &TrimReport) {
    tracing::info!(
        arena = report.before.arena,
        uordblks = report.before.uordblks,
        fordblks = report.before.fordblks,
        keepcost = report.before.keepcost,
        trim_result = report.result,
        elapsed_ms = u64::try_from(report.elapsed.as_millis()).unwrap_or(u64::MAX),
        "malloc trim"
    );
}

/// Start the background task on the current Tokio runtime. The trim itself runs on the
/// blocking pool; the task ends when the runtime is dropped at process exit.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn spawn_periodic() {
    use tokio::time::{Instant, MissedTickBehavior, interval_at};
    tokio::spawn(async {
        let mut ticks = interval_at(Instant::now() + TRIM_INTERVAL, TRIM_INTERVAL);
        // A trim that overran must not be followed by a burst of catch-up trims.
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            match tokio::task::spawn_blocking(trim_once).await {
                Ok(report) => log_report(&report),
                Err(error) => tracing::warn!(%error, "malloc trim task failed"),
            }
        }
    });
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn spawn_periodic() {}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::SubscriberExt;

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_trim_reports_the_heap_and_a_valid_result() {
        let held = vec![1u8; 64 * 1024];
        let report = trim_once();
        assert!(report.before.arena > 0);
        assert!(report.before.uordblks > 0);
        assert!(report.before.arena >= report.before.keepcost);
        assert!(matches!(report.result, 0 | 1), "{report:?}");
        assert_eq!(held.len(), 64 * 1024);
    }

    /// The product log filter keeps the line, which is the only way to see the trend.
    #[test]
    fn the_saved_log_keeps_the_trim_line_with_its_fields() {
        let sink = Sink::default();
        let writer = sink.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(crate::logging::file_layer(move || writer.clone())),
        );
        log_report(&trim_once());
        let saved = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        for field in [
            "malloc trim",
            "arena=",
            "uordblks=",
            "fordblks=",
            "keepcost=",
            "trim_result=",
            "elapsed_ms=",
        ] {
            assert!(saved.contains(field), "{field} missing: {saved}");
        }
    }
}
