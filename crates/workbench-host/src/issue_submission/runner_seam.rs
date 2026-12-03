//! Test-only: open the host with a recording `gh` runner. The runner records each call it
//! receives, before any process could be started, and starts nothing, so a test can tell
//! that no `gh` command was even attempted (an attempt that fails to spawn leaves no trace
//! in the process ledger).
//!
//! The runner travels in a task-local of the future that opens the host, so no signature
//! of the bootstrap functions changes.
use super::gh::{ProcessResult, Runner, Spec};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

tokio::task_local! {
    static INJECTED: Arc<RecordingRunner>;
}

#[derive(Default)]
pub(crate) struct RecordingRunner {
    calls: Mutex<Vec<Vec<String>>>,
    adopted: AtomicUsize,
}

impl RecordingRunner {
    /// The arguments of every `gh` call received so far.
    pub(crate) fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }

    /// How many issue submission services took this runner as their own.
    pub(crate) fn adopted(&self) -> usize {
        self.adopted.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl Runner for RecordingRunner {
    async fn run(
        &self,
        spec: Spec,
        _deadline: tokio::time::Instant,
        _stop: tokio::sync::watch::Receiver<bool>,
    ) -> ProcessResult {
        self.calls.lock().unwrap().push(spec.args);
        ProcessResult::NotStarted
    }
}

/// The injected runner for the service being built, counted as adopted.
pub(super) fn injected() -> Option<Arc<dyn Runner>> {
    INJECTED
        .try_with(|runner| {
            runner.adopted.fetch_add(1, Ordering::SeqCst);
            Arc::clone(runner) as Arc<dyn Runner>
        })
        .ok()
}

/// Run `open` (a future that composes a host) with `runner` as its `gh` runner.
pub(crate) async fn scope<F: std::future::Future>(
    runner: Arc<RecordingRunner>,
    open: F,
) -> F::Output {
    INJECTED.scope(runner, open).await
}
