//! Explicit test seams of lane delivery (feature `recovery-test-support`), never installed from
//! environment or persistence.
use crate::{AgentRuntime, RunId};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
};

/// Where the loop of a finished lane root that a lane input woke can be paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishedLaneBoundary {
    /// The loop has started; the lane input is not received yet.
    FinishedLaneRestored,
    /// The input is received and its mark completed; the history is not compacted yet.
    FinishedLaneReceived,
}

type ProbeFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
type Probe = Arc<dyn Fn(RunId, FinishedLaneBoundary) -> ProbeFuture + Send + Sync>;

#[derive(Default)]
pub(super) struct TestControl {
    manual: AtomicBool,
    /// Zero: the product lease.
    lease_ns: AtomicI64,
    probe: OnceLock<Probe>,
}

impl TestControl {
    pub(super) fn manual(&self) -> bool {
        self.manual.load(Ordering::SeqCst)
    }

    pub(super) fn lease_ns(&self) -> Option<i64> {
        let lease_ns = self.lease_ns.load(Ordering::SeqCst);
        (lease_ns > 0).then_some(lease_ns)
    }
}

impl AgentRuntime {
    /// `manual`: a bound host starts no delivery worker and no source commit schedules a
    /// delivery, so that the test drives each one. `lease_ns` overrides the claim lease of the
    /// claims made from now on.
    pub fn lane_delivery_test_control(&self, manual: bool, lease_ns: Option<i64>) {
        let control = &self.shared.lanes.delivery.test;
        control.manual.store(manual, Ordering::SeqCst);
        control
            .lease_ns
            .store(lease_ns.unwrap_or_default(), Ordering::SeqCst);
    }

    /// The loop of a woken finished lane root awaits `probe` at each boundary.
    ///
    /// # Panics
    /// A probe is already set.
    pub fn set_finished_lane_probe(
        &self,
        probe: impl Fn(RunId, FinishedLaneBoundary) -> ProbeFuture + Send + Sync + 'static,
    ) {
        assert!(
            self.shared
                .lanes
                .delivery
                .test
                .probe
                .set(Arc::new(probe))
                .is_ok(),
            "a finished lane probe is already set"
        );
    }

    pub(crate) async fn finished_lane_probe(&self, run: RunId, boundary: FinishedLaneBoundary) {
        if let Some(probe) = self.shared.lanes.delivery.test.probe.get() {
            probe(run, boundary).await;
        }
    }
}
