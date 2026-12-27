//! Failure points and shorter deadlines, compiled in only with `fault-injection`.
//!
//! The executor reads `.evorch/faults.json` each time it reaches a point, so a test can
//! change it while the executor runs. Without the feature every point is empty.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// The deadlines of the executor (ADR 0056, decision D34).
pub(crate) const HELLO_DEADLINE: Duration = Duration::from_secs(30);
/// From admission; then the call is cancelled. The shell's own default timeout.
pub(crate) const CALL_EXEC_LIMIT: Duration = Duration::from_secs(3600);
/// From the decision; then the result frame goes out with `stopped: false`.
pub(crate) const RESULT_NOTIFY_DEADLINE: Duration = Duration::from_secs(35);
/// From the decision; then the executor aborts, leaving no `.stop`.
pub(crate) const STOP_PROOF_DEADLINE: Duration = Duration::from_secs(120);

/// Where a record publication can be made to fail.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Point {
    BeforeRename,
    AfterRename,
    SyncDir,
    /// The record is durable.
    Published,
}

#[derive(Debug, Clone)]
pub(crate) struct Faults {
    #[cfg_attr(not(feature = "fault-injection"), allow(dead_code))]
    file: PathBuf,
}

#[cfg(feature = "fault-injection")]
mod injected {
    use std::path::PathBuf;

    use serde::Deserialize;

    #[derive(Debug, Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    pub(super) struct Plan {
        pub hello_ms: Option<u64>,
        pub exec_limit_ms: Option<u64>,
        pub notify_ms: Option<u64>,
        pub proof_ms: Option<u64>,
        pub publish: Vec<Publish>,
        pub reader_sync: bool,
        pub drain: bool,
        pub reap: bool,
        pub reap_panic: bool,
        pub join_failures: u32,
        pub query_panic: bool,
        /// Holds the stop procedure before its first async step, with the call's runtime
        /// still polling its tasks.
        pub stop_hold: Option<Hold>,
    }

    /// Where to wait for a test: `reached` is written on arrival (a FIFO the test reads),
    /// then the point is held until the `release` file exists.
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Hold {
        pub reached: PathBuf,
        pub release: PathBuf,
    }

    impl Hold {
        pub(super) fn arrive(&self) {
            std::fs::write(&self.reached, "reached").expect("hold signal");
        }
    }

    /// A test reaches into the executor's process only through files, so a held point polls
    /// for its release. Nothing bounds the wait.
    pub(super) const POLL: std::time::Duration = std::time::Duration::from_millis(5);

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Publish {
        /// `start`, `result`, `stop` or `gate`.
        pub record: String,
        /// `before_rename`, `after_rename`, `sync_dir` or `published`.
        pub point: String,
        /// End the process instead of failing.
        #[serde(default)]
        pub abort: bool,
        /// Wait there instead of failing.
        #[serde(default)]
        pub hold: Option<Hold>,
    }
}

impl Faults {
    pub(crate) fn new(root: &Path) -> Self {
        Self {
            file: root.join(crate::layout::STATE_DIR).join("faults.json"),
        }
    }

    #[cfg(feature = "fault-injection")]
    fn plan(&self) -> injected::Plan {
        match std::fs::read(&self.file) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                panic!("invalid fault plan: {error}");
            }),
            Err(_) => injected::Plan::default(),
        }
    }

    /// Fails or aborts if the plan names this publication point.
    pub(crate) fn publication(&self, record: &str, point: Point) -> std::io::Result<()> {
        #[cfg(feature = "fault-injection")]
        {
            let name = match point {
                Point::BeforeRename => "before_rename",
                Point::AfterRename => "after_rename",
                Point::SyncDir => "sync_dir",
                Point::Published => "published",
            };
            for fault in self.plan().publish {
                if fault.record == record && fault.point == name {
                    if let Some(hold) = fault.hold {
                        hold.arrive();
                        while !hold.release.exists() {
                            std::thread::sleep(injected::POLL);
                        }
                        continue;
                    }
                    if fault.abort {
                        std::process::abort();
                    }
                    return Err(std::io::Error::other("injected publication failure"));
                }
            }
        }
        let _ = (record, point);
        Ok(())
    }

    pub(crate) fn hello_deadline(&self) -> Duration {
        #[cfg(feature = "fault-injection")]
        if let Some(ms) = self.plan().hello_ms {
            return Duration::from_millis(ms);
        }
        HELLO_DEADLINE
    }

    pub(crate) fn exec_limit(&self) -> Duration {
        #[cfg(feature = "fault-injection")]
        if let Some(ms) = self.plan().exec_limit_ms {
            return Duration::from_millis(ms);
        }
        CALL_EXEC_LIMIT
    }

    pub(crate) fn notify_deadline(&self) -> Duration {
        #[cfg(feature = "fault-injection")]
        if let Some(ms) = self.plan().notify_ms {
            return Duration::from_millis(ms);
        }
        RESULT_NOTIFY_DEADLINE
    }

    pub(crate) fn proof_deadline(&self) -> Duration {
        #[cfg(feature = "fault-injection")]
        if let Some(ms) = self.plan().proof_ms {
            return Duration::from_millis(ms);
        }
        STOP_PROOF_DEADLINE
    }

    /// Whether a reader's directory sync is to fail.
    pub(crate) fn reader_sync(&self) -> bool {
        #[cfg(feature = "fault-injection")]
        {
            self.plan().reader_sync
        }
        #[cfg(not(feature = "fault-injection"))]
        false
    }

    /// Records that a stop step ran, for the tests to count.
    #[cfg(feature = "fault-injection")]
    fn trace(&self, step: &str) {
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.file.with_extension("trace"))
        {
            let _ = writeln!(file, "{step}");
        }
    }

    /// Holds the stop procedure if the plan asks for it.
    pub(crate) async fn hold_stop(&self) {
        #[cfg(feature = "fault-injection")]
        if let Some(hold) = self.plan().stop_hold {
            hold.arrive();
            while !hold.release.exists() {
                tokio::time::sleep(injected::POLL).await;
            }
        }
    }

    pub(crate) fn drain_fails(&self) -> bool {
        #[cfg(feature = "fault-injection")]
        {
            self.trace("drain");
            self.plan().drain
        }
        #[cfg(not(feature = "fault-injection"))]
        false
    }

    pub(crate) fn reap_fails(&self) -> bool {
        #[cfg(feature = "fault-injection")]
        {
            self.trace("reap");
            let plan = self.plan();
            assert!(!plan.reap_panic, "injected panic while reaping");
            plan.reap
        }
        #[cfg(not(feature = "fault-injection"))]
        false
    }

    /// How many joins of one call are to fail.
    pub(crate) fn join_failures(&self) -> u32 {
        #[cfg(feature = "fault-injection")]
        {
            self.trace("join");
            self.plan().join_failures
        }
        #[cfg(not(feature = "fault-injection"))]
        0
    }

    pub(crate) fn query(&self) {
        #[cfg(feature = "fault-injection")]
        assert!(!self.plan().query_panic, "injected panic outside a call");
    }
}
