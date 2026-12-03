//! Test-only: run the bootstrap with an injected source for the setup
//! conversation's model-routing reference. Without it a test-support host uses
//! the bundled guide and never reaches the network.
//!
//! The source travels in a task-local of the future that opens the host, so no
//! signature of the bootstrap functions changes.
use runtime::setup::SetupGuideSource;
use std::sync::Arc;

type Source = Arc<dyn SetupGuideSource>;

tokio::task_local! {
    static INJECTED: Source;
}

pub(super) fn injected() -> Option<Source> {
    INJECTED.try_with(Clone::clone).ok()
}

/// Run `open` (a future that composes a host) with `guide` as its setup source.
#[cfg(test)]
pub(super) async fn scope<F: std::future::Future>(guide: Source, open: F) -> F::Output {
    INJECTED.scope(guide, open).await
}

/// Counts how often a new setup conversation asked for its reference, and
/// answers each ask with a different document so a re-fetch would show.
#[cfg(test)]
#[derive(Default)]
pub(super) struct CountingGuide {
    calls: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl CountingGuide {
    pub(super) fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(super) fn document(call: usize) -> String {
        format!("remote guide document {call}")
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl SetupGuideSource for CountingGuide {
    async fn initial_reference(&self) -> String {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        crate::setup::guide::reference_for(Some(&Self::document(call)))
    }
}
