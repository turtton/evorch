//! Composition root of the management leaves (restart, quarantine, owned graphs).
//!
//! Installing a leaf is separate from publishing management: `AdminService`
//! refuses every operation until its switch is on, and the only product code
//! that turns it on is [`capability`]. Both product entries install once.
use crate::backend::HostBackend;
use storage::{StorageConfig, StorageHandle};
use workbench_host::bootstrap::BootstrappedHost;

pub mod capability;
mod recovery;
mod restart;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
impl crate::restart::RestartCoordinator {
    /// Invoke the internal shutdown owner with this host's authoritative
    /// bindings. No management operation or protocol command is installed.
    pub fn request_clean_stop(
        &self,
        host: &mut BootstrappedHost,
        origin: crate::restart::clean_stop::CleanStopOrigin,
        signals: u64,
        metadata: storage::recovery::restart::RestartMetadata,
    ) -> Result<crate::restart::clean_stop::CleanStop, String> {
        self.request_product_stop(host, origin, signals, Ok(metadata))
    }

    pub(crate) fn request_product_stop(
        &self,
        host: &mut BootstrappedHost,
        origin: crate::restart::clean_stop::CleanStopOrigin,
        signals: u64,
        metadata: Result<storage::recovery::restart::RestartMetadata, String>,
    ) -> Result<crate::restart::clean_stop::CleanStop, String> {
        let source = restart::recipes::HostRecipeSource::new(host);
        self.request_clean_stop_with_recipes(
            host,
            origin,
            signals,
            metadata,
            Box::pin(async move { source.collect_clean_stop().await }),
        )
    }
}

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
impl HostBackend {
    /// Install the management leaves the way the product's `main` does, for a fixture process
    /// that builds its own host, driver and exit context: the old-catalog predecessor of the
    /// cold cache contract answers a management client's Stop and Update like the product.
    pub fn install_management_for_fixture(
        &self,
        host: &BootstrappedHost,
        driver: &crate::lifecycle::LifecycleDriver,
        exit: &crate::lifecycle::product_exit::ProductExitContext,
    ) {
        let inputs = Inputs::new(host, self);
        #[cfg(target_os = "linux")]
        let inputs = inputs.with_finalization(driver.finalization(), exit);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let inputs = inputs.with_config_dir(exit.options().config_dir());
        let inputs = inputs.with_stop(driver.stop_handle());
        install(&inputs);
        self.finish_cold_startup();
    }
}

/// What the leaves are built from. Leaf changes read it and do not widen it
/// without the root's owner.
pub struct Inputs<'a> {
    pub host: &'a BootstrappedHost,
    pub backend: &'a HostBackend,
    #[cfg(target_os = "linux")]
    finalization: Option<(
        crate::lifecycle::finalization::FinalizationHandle,
        &'a crate::lifecycle::product_exit::ProductExitContext,
    )>,
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    stop: Option<crate::lifecycle::stop::StopHandle>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    config_dir: Option<&'a std::path::Path>,
}
impl<'a> Inputs<'a> {
    pub fn new(host: &'a BootstrappedHost, backend: &'a HostBackend) -> Self {
        Self {
            host,
            backend,
            #[cfg(target_os = "linux")]
            finalization: None,
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            stop: None,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            config_dir: None,
        }
    }
    /// The canonical config directory whose Update entries the Update leaf reads. On Linux the
    /// finalization context carries it.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn with_config_dir(mut self, config_dir: &'a std::path::Path) -> Self {
        self.config_dir = Some(config_dir);
        self
    }
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub fn with_stop(mut self, handle: crate::lifecycle::stop::StopHandle) -> Self {
        self.stop = Some(handle);
        self
    }
    /// Trusted entry-only wiring. Tests/shared callers may omit it; restart
    /// finalization then remains unavailable. Leaf installation uses the same
    /// coordinator, instance, signal reader and control-drain owner as the loop.
    #[cfg(target_os = "linux")]
    pub fn with_finalization(
        mut self,
        handle: crate::lifecycle::finalization::FinalizationHandle,
        context: &'a crate::lifecycle::product_exit::ProductExitContext,
    ) -> Self {
        self.finalization = Some((handle, context));
        self
    }
    #[cfg(target_os = "linux")]
    pub fn finalization(
        &self,
    ) -> Option<(
        &crate::lifecycle::finalization::FinalizationHandle,
        &'a crate::lifecycle::product_exit::ProductExitContext,
    )> {
        self.finalization
            .as_ref()
            .map(|(handle, context)| (handle, *context))
    }
    /// The exact collector installed before automatic recovery, shared by both leaves.
    pub fn graph_collector(
        &self,
    ) -> &'a std::sync::Arc<workbench_host::bootstrap::recovery_disposal::LiveGraphCollector> {
        self.host.graph_collector()
    }
    /// The production database configuration, read-only.
    pub fn storage_config(&self) -> &'a StorageConfig {
        self.host.storage_config()
    }
    /// The host's storage writer handle, read-only; clone it to share the writer.
    pub fn storage_writer(&self) -> &'a StorageHandle {
        self.host.storage_writer()
    }
}

/// Register the leaves, then publish management if and only if the one switch
/// in [`capability`] allows it.
pub fn install(inputs: &Inputs<'_>) -> capability::Publication {
    recovery::install(inputs);
    restart::install(inputs);
    // Detached: the link ends with the runtime it reads and writes through.
    drop(crate::federation::start(inputs.host));
    capability::publish(&inputs.host.admin, inputs.backend)
}
