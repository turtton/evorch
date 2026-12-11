//! The local core's link to the cluster cores it runs lanes on (ADR 0050). The link is a
//! background task per registered `(kube context, namespace)`: it reaches the cluster through a
//! relay process, reads the cluster's journal and lane states, and sends the operations the lead
//! queued. Everything it learns is committed to storage first; the lead's tools read storage.
pub mod bridge;
pub mod connector;

use std::sync::Arc;
use workbench_host::bootstrap::BootstrappedHost;

/// Start the link for a core that has registered clusters. A core with none starts nothing.
/// The task ends with the runtime; there is nothing to shut down, because every step commits
/// before the next and an interrupted one is repeated by its operation id.
pub fn start(host: &BootstrappedHost) -> Option<tokio::task::JoinHandle<()>> {
    let runtime = host.runtime.clone();
    let clusters = runtime.federation_clusters().to_vec();
    if clusters.is_empty() {
        return None;
    }
    let storage = host.storage_writer().clone();
    let present: Arc<dyn Fn() + Send + Sync> = {
        let runtime = runtime.clone();
        Arc::new(move || {
            let runtime = runtime.clone();
            tokio::spawn(async move { runtime.federation_present().await });
        })
    };
    let bridge = Arc::new(bridge::Bridge::new(
        storage,
        clusters,
        Arc::new(connector::CommandConnector::default()),
        runtime.federation_wake_handle(),
        present,
    ));
    runtime.federation_wake();
    Some(bridge.spawn(bridge::POLL))
}
