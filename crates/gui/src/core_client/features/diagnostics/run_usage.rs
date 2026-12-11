use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::Duration,
};
use web_time::Instant;

use workbench_protocol::{
    errors::ErrorCode,
    ids::{RunId, ThreadId},
    namespaces::diagnostics::{GetRunUsage, ReadOutcome, RunUsage, UsageChange},
    operation::{OperationState, OperationView},
};

use super::{
    metrics::WallSample,
    read::{Phase, Read, retry_usage},
    thread_usage::REASK_GAP,
};

// Leave room in the core's shared read table for other diagnostics and clients.
const MAX_IN_FLIGHT: usize = 4;

struct Entry {
    data: Option<RunUsage>,
    /// The wall time of `data` with the moment it was taken.
    wall: Option<WallSample>,
    dirty: bool,
    blocked: bool,
}

impl Default for Entry {
    fn default() -> Self {
        Self {
            data: None,
            wall: None,
            dirty: true,
            blocked: false,
        }
    }
}

struct Flight {
    request: GetRunUsage,
    read: Read,
    selection: u64,
}

#[derive(Default)]
pub(super) struct RunUsageState {
    thread: Option<ThreadId>,
    selection: u64,
    entries: BTreeMap<RunId, Entry>,
    // Throttle by run across selections, without keeping their card data.
    asked_at: BTreeMap<RunId, Instant>,
    queue: VecDeque<RunId>,
    flights: BTreeMap<RunId, Flight>,
    noticed_all: bool,
}

impl RunUsageState {
    pub(super) fn follow(&mut self, thread: Option<&ThreadId>) {
        if self.thread.as_ref() != thread {
            self.thread = thread.cloned();
            self.selection += 1;
            self.queue.clear();
            self.entries.clear();
            self.noticed_all = false;
            // Previous selections still occupy a slot until their data is recovered.
        }
    }

    pub(super) fn usage(&self, thread: &ThreadId, run: &RunId) -> Option<&RunUsage> {
        if self.thread.as_ref() != Some(thread) {
            return None;
        }
        self.entries.get(run)?.data.as_ref()
    }

    pub(super) fn wall(&self, thread: &ThreadId, run: &RunId) -> Option<WallSample> {
        if self.thread.as_ref() != Some(thread) {
            return None;
        }
        self.entries.get(run)?.wall
    }

    pub(super) fn notice(&mut self, change: &UsageChange) {
        self.noticed_all |= change.all_runs;
        if !self.noticed_all {
            for run in &change.runs {
                if let Some(entry) = self.entries.get_mut(run) {
                    entry.dirty = true;
                }
            }
        }
    }

    pub(super) fn event(&mut self, view: &OperationView) {
        for flight in self.flights.values_mut() {
            flight.read.event(view);
        }
    }

    pub(super) fn recover(&mut self) -> Vec<GetRunUsage> {
        self.flights
            .values_mut()
            .filter_map(|flight| {
                if flight.read.take_ask_again() {
                    Some(flight.request.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Reconcile against the viewport of this frame, not the loaded page. An
    /// unsent row can be dropped; an operation already in the core cannot.
    pub(super) fn start_visible(
        &mut self,
        visible: BTreeSet<RunId>,
        now: Instant,
    ) -> Vec<GetRunUsage> {
        self.asked_at.retain(|_, at| now < *at + REASK_GAP);
        if std::mem::take(&mut self.noticed_all) {
            for entry in self.entries.values_mut() {
                entry.dirty = true;
            }
        }
        self.queue.retain(|run| visible.contains(run));
        if self.thread.is_none() {
            return Vec::new();
        }
        let queued: BTreeSet<_> = self.queue.iter().cloned().collect();
        for run in visible {
            let entry = self.entries.entry(run.clone()).or_default();
            if entry.dirty
                && !entry.blocked
                && !self.flights.contains_key(&run)
                && !queued.contains(&run)
            {
                self.queue.push_back(run);
            }
        }

        let mut requests = Vec::new();
        for _ in 0..self.queue.len() {
            if self.flights.len() == MAX_IN_FLIGHT {
                break;
            }
            let run = self.queue.pop_front().unwrap();
            if self.asked_at.contains_key(&run) {
                self.queue.push_back(run);
                continue;
            }
            self.entries.get_mut(&run).unwrap().dirty = false;
            self.asked_at.insert(run.clone(), now);
            let mut read = Read::default();
            let request = GetRunUsage {
                operation_id: read.begin("diagnostics-run-usage"),
                run: run.clone(),
            };
            self.flights.insert(
                run,
                Flight {
                    request: request.clone(),
                    read,
                    selection: self.selection,
                },
            );
            requests.push(request);
        }
        requests
    }

    pub(super) fn wake_in(&self, now: Instant) -> Option<Duration> {
        (self.flights.len() < MAX_IN_FLIGHT)
            .then(|| {
                self.queue
                    .iter()
                    .map(|run| {
                        self.asked_at.get(run).map_or(Duration::ZERO, |at| {
                            (*at + REASK_GAP).saturating_duration_since(now)
                        })
                    })
                    .min()
            })
            .flatten()
    }

    pub(super) fn reply(
        &mut self,
        request: &GetRunUsage,
        reply: Result<ReadOutcome<RunUsage>, ErrorCode>,
        received_at: Instant,
    ) {
        let Some(flight) = self.flights.get_mut(&request.run) else {
            return;
        };
        if &flight.request != request {
            return;
        }
        let mut failure = None;
        let data = match reply {
            Ok(outcome) => {
                let generation = flight.read.generation();
                if !flight
                    .read
                    .matches(generation, &outcome.operation.operation_id)
                {
                    return;
                }
                if let OperationState::Failed { code } = outcome.operation.state {
                    failure = Some(code);
                }
                let data = flight
                    .read
                    .accept(generation, &outcome.operation, outcome.data);
                if *flight.read.phase() == Phase::Waiting {
                    return;
                }
                data.filter(|data| data.run == request.run)
            }
            Err(code) => {
                failure = Some(code);
                None
            }
        };
        let selection = flight.selection;
        self.flights.remove(&request.run);
        if selection == self.selection
            && let Some(entry) = self.entries.get_mut(&request.run)
        {
            entry.wall = data
                .as_ref()
                .map(|usage| WallSample::new(usage.wall_ms, usage.running, received_at));
            entry.data = data;
            if let Some(code) = failure {
                entry.dirty |= retry_usage(code);
                entry.blocked = !retry_usage(code) && code != ErrorCode::NotFound;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::{namespaces::diagnostics::UsageValue, wire::Revision};

    fn ready(request: &GetRunUsage) -> ReadOutcome<RunUsage> {
        ReadOutcome {
            operation: OperationView {
                operation_id: request.operation_id.clone(),
                state: OperationState::Ready,
                revision: Revision(2),
                result: None,
            },
            data: Some(RunUsage {
                measured: None,
                run: request.run.clone(),
                total: UsageValue::default(),
                latest: Default::default(),
                average: Default::default(),
                wall_ms: 0,
                running: false,
            }),
        }
    }

    fn rows(range: std::ops::Range<usize>) -> BTreeSet<RunId> {
        range
            .map(|n| RunId::new(format!("run-{n:03}")).unwrap())
            .collect()
    }

    // Given: card reads answered with a running wall time, a failure and a selection change
    // Then: the sample is kept with the answer it came with and goes with it
    #[test]
    fn a_cards_wall_sample_is_taken_with_its_answer_and_dropped_with_it() {
        let t0 = Instant::now();
        let thread = ThreadId::new("thread").unwrap();
        let mut state = RunUsageState::default();
        state.follow(Some(&thread));
        let requests = state.start_visible(rows(0..2), t0);
        let with_wall = |request: &GetRunUsage| {
            let mut outcome = ready(request);
            let data = outcome.data.as_mut().unwrap();
            data.wall_ms = 12_000;
            data.running = true;
            outcome
        };
        state.reply(&requests[0], Ok(with_wall(&requests[0])), t0);
        state.reply(&requests[1], Err(ErrorCode::LimitExceeded), t0);
        let later = t0 + Duration::from_secs(3);
        let shown = state
            .wall(&thread, &requests[0].run)
            .map(|sample| sample.shown(later));
        assert_eq!(shown, Some(Duration::from_secs(15)));
        assert!(state.wall(&thread, &requests[1].run).is_none());
        assert!(
            state
                .wall(&ThreadId::new("other").unwrap(), &requests[0].run)
                .is_none()
        );
        state.follow(Some(&ThreadId::new("other").unwrap()));
        assert!(state.wall(&thread, &requests[0].run).is_none());
    }

    #[test]
    fn scrolling_drops_unsent_rows_and_four_slots_are_held_until_data_is_recovered() {
        let now = Instant::now();
        let thread = ThreadId::new("thread").unwrap();
        let mut state = RunUsageState::default();
        state.follow(Some(&thread));
        let mut sent = BTreeSet::new();
        // Two pages, 100 loaded runs, rolling windows of ten rendered rows.
        for from in (0..100).step_by(10) {
            let visible = rows(from..from + 10);
            let initial = state.start_visible(visible.clone(), now);
            assert_eq!(initial.len(), 4);
            for request in &initial {
                state.event(&ready(request).operation);
            }
            assert_eq!(state.recover(), initial);
            assert!(state.start_visible(visible.clone(), now).is_empty());
            for request in initial {
                assert!(sent.insert(request.run.clone()));
                state.reply(&request, Ok(ready(&request)), Instant::now());
            }
            if from == 0 {
                // Leave six unsent before the scroll. They are neither read
                // offscreen nor duplicated when the rest of the page appears.
                continue;
            }
            for count in [4, 2] {
                let batch = state.start_visible(visible.clone(), now);
                assert_eq!(batch.len(), count);
                for request in batch {
                    assert!(visible.contains(&request.run) && sent.insert(request.run.clone()));
                    state.reply(&request, Ok(ready(&request)), Instant::now());
                }
            }
            assert!(state.start_visible(visible, now).is_empty());
        }
        assert_eq!(sent, rows(0..4).union(&rows(10..100)).cloned().collect());
    }

    #[test]
    fn notices_coalesce_during_recovery_and_only_temporary_rejection_retries() {
        let now = Instant::now();
        let thread = ThreadId::new("thread").unwrap();
        let mut state = RunUsageState::default();
        state.follow(Some(&thread));
        let visible = rows(0..3);
        let first = state.start_visible(visible.clone(), now);
        state.event(&ready(&first[0]).operation);
        assert_eq!(state.recover(), first[..1]);
        for _ in 0..6 {
            state.notice(&UsageChange {
                all_runs: true,
                runs: Vec::new(),
            });
        }
        state.reply(&first[0], Ok(ready(&first[0])), Instant::now());
        state.reply(&first[1], Err(ErrorCode::LimitExceeded), Instant::now());
        state.reply(&first[2], Err(ErrorCode::PermissionDenied), Instant::now());
        assert!(state.usage(&thread, &first[0].run).is_some());
        assert!(state.usage(&thread, &first[1].run).is_none());
        assert!(state.start_visible(visible.clone(), now).is_empty());
        assert_eq!(state.wake_in(now), Some(REASK_GAP));

        let now = now + REASK_GAP;
        let second = state.start_visible(visible.clone(), now);
        assert_eq!(
            second
                .iter()
                .map(|r| r.run.clone())
                .collect::<BTreeSet<_>>(),
            rows(0..2)
        );
        for request in second {
            state.reply(&request, Ok(ready(&request)), Instant::now());
        }
        assert!(state.start_visible(visible, now + REASK_GAP).is_empty());
    }

    #[test]
    fn switching_away_and_back_discards_stale_replies_but_keeps_the_reask_gap() {
        let now = Instant::now();
        let thread = ThreadId::new("thread").unwrap();
        let mut state = RunUsageState::default();
        state.follow(Some(&thread));
        let visible = rows(0..4);
        let first = state.start_visible(visible.clone(), now);
        state.reply(&first[0], Ok(ready(&first[0])), Instant::now());
        assert!(state.usage(&thread, &first[0].run).is_some());
        state.follow(Some(&ThreadId::new("other").unwrap()));
        state.follow(Some(&thread));
        assert!(state.usage(&thread, &first[0].run).is_none());
        assert!(state.start_visible(visible.clone(), now).is_empty());

        for request in &first[1..] {
            state.reply(request, Ok(ready(request)), Instant::now());
            assert!(state.usage(&thread, &request.run).is_none());
        }
        let just_before_gap = now + REASK_GAP - Duration::from_millis(1);
        assert!(
            state
                .start_visible(visible.clone(), just_before_gap)
                .is_empty()
        );
        assert_eq!(
            state.wake_in(just_before_gap),
            Some(Duration::from_millis(1))
        );
        let current = state.start_visible(visible, now + REASK_GAP);
        assert_eq!(current.len(), first.len());
        let current = current
            .iter()
            .find(|request| request.run == first[0].run)
            .unwrap();
        state.reply(&first[0], Ok(ready(&first[0])), Instant::now());
        assert!(state.usage(&thread, &current.run).is_none());
        state.reply(current, Ok(ready(current)), Instant::now());
        assert!(state.usage(&thread, &current.run).is_some());
    }
}
