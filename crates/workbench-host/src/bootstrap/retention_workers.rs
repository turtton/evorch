//! Production workers are unchanged; fake-model bootstrap fixtures opt in.
#[cfg(all(test, feature = "test-support"))]
#[path = "tool_body_retry_tests.rs"]
mod retry_tests;
#[cfg(all(test, feature = "test-support"))]
#[path = "tool_body_retention_tests.rs"]
mod tests;
use super::*;

pub(super) struct RetentionStartup {
    pub writer: storage::StorageHandle,
    pub storage: storage::StorageConfig,
    pub artifacts: Arc<runtime::artifacts::ArtifactStore>,
    pub ownership_root: PathBuf,
}

impl BootstrappedHost {
    pub(super) fn start_retention_workers(
        &mut self,
        startup: RetentionStartup,
    ) -> Result<(), BootstrapError> {
        // TestSeams constructors are test-support only. Production open never
        // reaches this branch, even when test-support is enabled by another target.
        #[cfg(any(test, feature = "test-support"))]
        if self.manual_retention_fixture {
            self.fixture_retention = Some(startup);
            return Ok(());
        }
        self.spawn_retention_workers(
            startup,
            #[cfg(feature = "test-support")]
            None,
        )
    }

    fn spawn_retention_workers(
        &mut self,
        startup: RetentionStartup,
        #[cfg(feature = "test-support")] before_archive_save: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<(), BootstrapError> {
        let send_slot = Arc::new(std::sync::Mutex::new(()));
        let mut reclaim = runtime::thread_retention::ExecutorConfig::new(
            startup.writer.clone(),
            startup.storage.clone(),
            Some(startup.artifacts),
        );
        reclaim.send_slot = send_slot.clone();
        reclaim.producer_gate = Some(self.retention_producer.clone());
        #[cfg(any(test, feature = "test-support"))]
        {
            reclaim.manual = self.manual_retention_fixture;
        }
        // Root contention disables only automatic archive/root cleanup, not DB reclaim.
        let archive = crate::thread_retention::AutoArchiveCoordinator::new(
            startup.storage,
            startup.ownership_root,
            storage::thread_retention::AutoArchivePolicy {
                after_days: self.config.storage.thread_retention.auto_archive_after_days,
            },
        )
        .with_close_recovery(self.recovery_diagnostics.clone())
        .with_closed_lane_archive_policy(
            self.config
                .storage
                .thread_retention
                .closed_lane_archive_after_days,
        )
        .with_tool_body_policy(
            self.config
                .storage
                .thread_retention
                .tool_body_delete_after_days,
        )
        .with_send_slot(send_slot)
        .with_delete_policy(storage::thread_retention::ThreadRetentionPolicy {
            archived_delete_after_days: self
                .config
                .storage
                .thread_retention
                .archived_delete_after_days,
            ..Default::default()
        });
        #[cfg(feature = "test-support")]
        let archive = {
            let mut archive = archive;
            archive.before_archive_save = before_archive_save;
            archive
        };
        self.auto_archive = Some(crate::thread_retention::AutoArchiveOwner::start(
            Arc::downgrade(&self.host),
            archive,
            self.writer_leases.clone(),
            self.retention_producer.clone(),
            #[cfg(any(test, feature = "test-support"))]
            self.manual_retention_fixture,
        )?);
        self.reclaim = Some(runtime::thread_retention::ReclaimExecutor::spawn(reclaim)?);
        Ok(())
    }

    /// Explicit clock/tick for bootstrap fixtures; unavailable before activation.
    #[cfg(any(test, feature = "test-support"))]
    pub fn tick_retention_for_test(
        &self,
        now_ns: i64,
    ) -> Result<crate::thread_retention::RetentionReport, BootstrapError> {
        self.auto_archive
            .as_ref()
            .ok_or("retention producer not activated")?
            .tick_for_test(now_ns)
            .map_err(Into::into)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn tick_reclaim_for_test(
        &self,
    ) -> Result<runtime::thread_retention::ExecutorReport, BootstrapError> {
        self.reclaim
            .as_ref()
            .ok_or("reclaim producer not activated")?
            .tick_for_test()
            .map_err(Into::into)
    }

    /// Await the recorder ACK before a fixture takes a durable retention snapshot.
    #[cfg(any(test, feature = "test-support"))]
    pub fn flush_retention_events_for_test(&mut self) -> Result<(), BootstrapError> {
        self.bridge
            .as_mut()
            .ok_or("storage bridge unavailable")?
            .flush()?;
        self.storage_writer().barrier()?;
        Ok(())
    }

    /// Start the real retention producers in a fake-model composition fixture.
    /// Other fixtures drive bounded ticks directly, so a paused Tokio clock cannot
    /// race real std-worker I/O through the preparation deadline. Enable-only:
    /// no production setting or transport API can disable maintenance.
    #[cfg(any(test, feature = "test-support"))]
    pub fn enable_retention_producers_for_test(&mut self) -> Result<(), BootstrapError> {
        if let Some(startup) = self.fixture_retention.take() {
            self.spawn_retention_workers(
                startup,
                #[cfg(feature = "test-support")]
                None,
            )?;
        }
        Ok(())
    }

    #[cfg(feature = "test-support")]
    pub fn before_retention_archive_save_for_test(
        &mut self,
        before_save: impl FnOnce() + Send + 'static,
    ) -> Result<(), BootstrapError> {
        let startup = self
            .fixture_retention
            .take()
            .ok_or("retention producer already activated")?;
        self.spawn_retention_workers(startup, Some(Box::new(before_save)))
    }

    #[cfg(feature = "test-support")]
    pub fn begin_retention_tick_for_test(
        &self,
        now_ns: i64,
    ) -> Result<std::sync::mpsc::Receiver<crate::thread_retention::RetentionReport>, BootstrapError>
    {
        self.auto_archive
            .as_ref()
            .ok_or("retention producer not activated")?
            .begin_tick_for_test(now_ns)
            .map_err(Into::into)
    }
}
