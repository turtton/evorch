//! Only the owned host can start a clean stop; shared hosts are read only.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use super::product_exit::ProductExitContext;
use workbench_host::bootstrap::BootstrappedHost;
pub(crate) trait Listener {
    fn accept(
        &self,
    ) -> impl std::future::Future<
        Output = std::io::Result<(tokio::net::UnixStream, tokio::net::unix::SocketAddr)>,
    > + Send;
}
impl Listener for tokio::net::UnixListener {
    fn accept(
        &self,
    ) -> impl std::future::Future<
        Output = std::io::Result<(tokio::net::UnixStream, tokio::net::unix::SocketAddr)>,
    > + Send {
        self.accept()
    }
}
pub(crate) enum LoopHost<'a> {
    Shared(&'a BootstrappedHost),
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    Owned {
        host: &'a mut BootstrappedHost,
        context: &'a ProductExitContext,
    },
}
impl LoopHost<'_> {
    pub(super) fn get(&self) -> &BootstrappedHost {
        match self {
            Self::Shared(host) => host,
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            Self::Owned { host, .. } => host,
        }
    }
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub(super) fn clean_stop(
        &mut self,
        coordinator: &crate::restart::RestartCoordinator,
        origin: crate::restart::clean_stop::CleanStopOrigin,
        receipts: u64,
    ) -> Result<crate::restart::clean_stop::CleanStop, String> {
        let Self::Owned { host, context, .. } = self else {
            return Err("clean stop requires the product host and instance".into());
        };
        let metadata = match origin {
            crate::restart::clean_stop::CleanStopOrigin::SignalReaderFailed => {
                Err("shutdown signal reader stopped without a confirmed receipt".into())
            }
            _ => context.clean_metadata(host),
        };
        coordinator.request_product_stop(host, origin, receipts, metadata)
    }
}
