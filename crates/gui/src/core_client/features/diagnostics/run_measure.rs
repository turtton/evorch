//! The size the provider measured of the run the Context view shows. The host chooses it among
//! every retained request of the run (`get_run_usage`), so it does not depend on how many
//! requests the chart reads, nor on the period and filters the Usage tab narrows the chart by.
//! One read serves the Usage tab's Context view and the Context tab alike.
use workbench_protocol::{
    ids::RunId,
    namespaces::diagnostics::{GetRunUsage, RunUsage, UsageChange, UsageContextSource},
    operation::OperationView,
};

use super::read::{Phase, Read};

/// The context size of the run's conversation, and the request that says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Measured {
    pub tokens: u64,
    pub source: UsageContextSource,
    /// When the request ended, on the ledger's local clock.
    pub time: String,
}

#[derive(Default)]
pub(super) struct RunMeasure {
    read: Read,
    request: Option<GetRunUsage>,
    measured: Option<Measured>,
    stale: bool,
    due: bool,
}

impl RunMeasure {
    pub(super) fn phase(&self) -> &Phase {
        self.read.phase()
    }

    pub(super) fn generation(&self) -> u64 {
        self.read.generation()
    }

    pub(super) fn measured(&self) -> Option<&Measured> {
        self.measured.as_ref()
    }

    pub(super) fn stale(&self) -> bool {
        self.stale
    }

    /// Drops what was read and what was asked: nothing of an earlier run is shown.
    pub(super) fn forget(&mut self) {
        self.read.forget();
        self.request = None;
        self.measured = None;
        self.stale = false;
        self.due = false;
    }

    pub(super) fn begin(&mut self, run: RunId) -> GetRunUsage {
        self.forget();
        let request = GetRunUsage {
            operation_id: self.read.begin("diagnostics-context-measure"),
            run,
        };
        self.request = Some(request.clone());
        request
    }

    /// Starts a read of the same run beside the size on screen, which stays until the answer.
    pub(super) fn begin_again(&mut self) -> Option<GetRunUsage> {
        let request = self.request.as_mut()?;
        request.operation_id = self.read.begin("diagnostics-context-measure");
        self.stale = false;
        Some(request.clone())
    }

    /// The same question again, once its operation settled.
    pub(super) fn ask_again(&mut self) -> Option<GetRunUsage> {
        if self.read.take_ask_again() {
            return self.request.clone();
        }
        None
    }

    /// A failed read is read again from the screen's Retry.
    pub(super) fn retry(&mut self) {
        self.due = true;
    }

    pub(super) fn take_retry(&mut self) -> Option<RunId> {
        if !std::mem::take(&mut self.due) {
            return None;
        }
        self.request.as_ref().map(|request| request.run.clone())
    }

    pub(super) fn event(&mut self, view: &OperationView) {
        self.read.event(view);
    }

    /// Requests were recorded for the run: what was read is not the newest any more, and neither
    /// is what a read on its way will answer.
    pub(super) fn notice(&mut self, change: &UsageChange) {
        let Some(request) = &self.request else {
            return;
        };
        if change.all_runs || change.runs.contains(&request.run) {
            self.stale = true;
        }
    }

    pub(super) fn adopt(
        &mut self,
        generation: u64,
        operation: &OperationView,
        data: Option<RunUsage>,
    ) {
        if self.read.is_applied(generation) {
            return;
        }
        let run = self.request.as_ref().map(|request| &request.run);
        if let Some(usage) = self.read.accept(generation, operation, data)
            && Some(&usage.run) == run
        {
            self.measured = usage.measured.map(|observed| Measured {
                tokens: observed.tokens,
                source: observed.source,
                time: observed.local_time,
            });
        }
    }

    pub(super) fn fail(&mut self, generation: u64, text: String) {
        self.read.fail(generation, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::{
        namespaces::diagnostics::{RunContextObservation, UsageValue},
        operation::OperationState,
        wire::Revision,
    };

    fn run(name: &str) -> RunId {
        RunId::new(name).unwrap()
    }

    fn usage(run: RunId, measured: Option<(u64, &str)>) -> RunUsage {
        RunUsage {
            run,
            total: UsageValue::default(),
            latest: Default::default(),
            average: Default::default(),
            measured: measured.map(|(tokens, time)| RunContextObservation {
                tokens,
                source: UsageContextSource::ProviderContext,
                local_time: time.to_owned(),
            }),
            wall_ms: 0,
            running: false,
        }
    }

    fn ready(request: &GetRunUsage) -> OperationView {
        OperationView {
            operation_id: request.operation_id.clone(),
            state: OperationState::Ready,
            revision: Revision(1),
            result: None,
        }
    }

    #[test]
    fn the_observation_of_the_host_is_the_measured_size_with_its_time() {
        let mut measure = RunMeasure::default();
        let request = measure.begin(run("run-1"));
        assert_eq!(measure.phase(), &Phase::Waiting);
        measure.adopt(
            measure.generation(),
            &ready(&request),
            Some(usage(run("run-1"), Some((7, "2026-01-01 10:00:00")))),
        );
        assert_eq!(measure.phase(), &Phase::Ready);
        assert_eq!(
            measure.measured(),
            Some(&Measured {
                tokens: 7,
                source: UsageContextSource::ProviderContext,
                time: "2026-01-01 10:00:00".into(),
            })
        );
    }

    #[test]
    fn a_read_without_an_observation_is_ready_and_measures_nothing() {
        let mut measure = RunMeasure::default();
        let request = measure.begin(run("run-1"));
        measure.adopt(
            measure.generation(),
            &ready(&request),
            Some(usage(run("run-1"), None)),
        );
        assert_eq!(measure.phase(), &Phase::Ready);
        assert!(measure.measured().is_none());
    }

    #[test]
    fn an_answer_of_another_run_is_not_taken() {
        let mut measure = RunMeasure::default();
        let request = measure.begin(run("run-1"));
        measure.adopt(
            measure.generation(),
            &ready(&request),
            Some(usage(run("run-2"), Some((7, "t")))),
        );
        assert!(measure.measured().is_none());
    }

    #[test]
    fn forgetting_drops_the_size_and_a_late_answer() {
        let mut measure = RunMeasure::default();
        let request = measure.begin(run("run-1"));
        let generation = measure.generation();
        measure.forget();
        measure.adopt(
            generation,
            &ready(&request),
            Some(usage(run("run-1"), Some((7, "t")))),
        );
        assert!(measure.measured().is_none());
        assert_eq!(measure.phase(), &Phase::Idle);
    }

    #[test]
    fn a_notice_of_the_run_marks_the_read_stale_and_another_run_does_not() {
        let mut measure = RunMeasure::default();
        let request = measure.begin(run("run-1"));
        measure.adopt(
            measure.generation(),
            &ready(&request),
            Some(usage(run("run-1"), None)),
        );
        measure.notice(&UsageChange {
            all_runs: false,
            runs: vec![run("run-2")],
        });
        assert!(!measure.stale());
        measure.notice(&UsageChange {
            all_runs: false,
            runs: vec![run("run-1")],
        });
        assert!(measure.stale());
    }
}
