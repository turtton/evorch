//! Test-only: run the bootstrap with an injected clock for the temporary file
//! grace (`[storage.thread_retention] archived_temp_file_delete_after_days`).
//! Every archive cleanup path of that start (cold sweep, startup attachment
//! cleanup, scratch checker, workspace service) then reads this clock, so a
//! test drives the grace with the same time it passes to retention ticks.
//!
//! The clock travels in a task-local of the future that opens the host, so no
//! signature of the bootstrap functions changes and a test that does not use
//! this entry sees nothing.
use super::{BootstrapError, BootstrapOptions, BootstrappedHost, TestSeams};
use std::sync::Arc;

type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

tokio::task_local! {
    static INJECTED: Clock;
}

/// The clock a test injected into the bootstrap that is running, if any.
pub(super) fn injected() -> Option<Clock> {
    INJECTED.try_with(Clone::clone).ok()
}

impl BootstrappedHost {
    /// [`Self::open_with_test_seams`] whose temporary file grace reads `clock`
    /// (Unix nanoseconds) instead of the system clock.
    ///
    /// # Errors
    /// As [`Self::open_with_test_seams`].
    pub async fn open_with_archive_clock_for_test(
        options: BootstrapOptions,
        seams: TestSeams,
        clock: Clock,
    ) -> Result<Self, BootstrapError> {
        INJECTED
            .scope(clock, Self::open_with_test_seams(options, seams))
            .await
    }
}
