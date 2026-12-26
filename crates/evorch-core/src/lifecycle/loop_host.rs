//! Shared hosts have neither an inbox nor a path to mutable finalization.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use super::finalization::{FinalizationHandle, FinalizationInbox, PreparedFinalization};
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use super::product_exit::ProductExitContext;
use workbench_host::bootstrap::BootstrappedHost;
pub(super) trait Listener {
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
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        inbox: Option<FinalizationInbox>,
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
    pub(super) async fn recv_finalization(&mut self) -> Option<PreparedFinalization> {
        match self {
            Self::Shared(_) => std::future::pending().await,
            Self::Owned {
                inbox: Some(inbox), ..
            } => inbox.recv().await,
            Self::Owned { inbox: None, .. } => std::future::pending().await,
        }
    }
    #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
    pub(super) async fn recv_finalization(&mut self) -> Option<()> {
        std::future::pending().await
    }
    /// A mailbox winner must observe an already-ready signal before capture.
    /// This adds no priority changes among the loop's non-mailbox branches.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub(super) async fn dispatch(
        &mut self,
        command: PreparedFinalization,
        handle: &FinalizationHandle,
        signals: &mut super::OperatorSignals,
    ) -> bool {
        tokio::select! {
            biased;
            _ = signals.received() => false,
            _ = std::future::ready(()) => {
                if let Self::Owned { host, context, .. } = self { command.execute(host, context, handle); }
                true
            },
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
    pub(super) fn close_finalization(&mut self) {
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        if let Self::Owned { inbox, .. } = self {
            drop(inbox.take());
        }
    }
}
