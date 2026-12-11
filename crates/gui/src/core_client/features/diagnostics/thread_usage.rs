//! The cost of the selected thread (ADR 0045 E4), shown in the conversation's header
//! (the whole thread, subagents included) and status line (the main agent only).
//!
//! The core answers it as a read operation of the usage ledger. The client keeps one
//! read for the selected thread, and the core's `usage_changed` event only says that
//! asking again may give another answer: a notice that arrives while the read waits
//! is asked once after it settled, never sooner than [`REASK_GAP`] after the last ask,
//! and only when it names the selected thread, a lane (the cost holds the lanes the thread
//! opened) or a run the client does not know.
use std::time::Duration;
use web_time::Instant;

use workbench_protocol::{
    errors::ErrorCode,
    ids::{RunId, ThreadId},
    namespaces::diagnostics::{GetThreadUsage, ReadOutcome, ThreadUsage, UsageChange, UsageValue},
    operation::OperationState,
};

use super::metrics::WallSample;
use super::read::{Phase, Read, retry_usage};
use super::usage::{add, cells, subtract};
use crate::core_client::cache::Cache;
use crate::model::telemetry::pricing::PARTIAL_COST_HINT;

/// Whether `thread` is a lane thread, whoever manages it.
fn is_lane(cache: &Cache, thread: &ThreadId) -> bool {
    cache
        .threads
        .get(thread.as_str())
        .is_some_and(|summary| summary.lane)
}

/// The shortest time between two asks made because of notices.
pub(super) const REASK_GAP: Duration = Duration::from_secs(2);

/// Runs noticed and not yet matched to the cache; more than this counts as every run.
const MAX_NOTICED_RUNS: usize = 256;

const RETENTION_HINT: &str =
    "Usage older than the retention period may be missing, so the cost is a lower bound.";

#[derive(Default)]
pub(super) struct ThreadUsageState {
    thread: Option<ThreadId>,
    read: Read,
    request: Option<GetThreadUsage>,
    data: Option<ThreadUsage>,
    /// The wall time of `data` with the moment it was taken, replaced with it and gone with it.
    wall: Option<WallSample>,
    root: Option<RunId>,
    blocked: bool,
    /// The thread was never asked, or something may have changed since.
    dirty: bool,
    asked_at: Option<Instant>,
    noticed: Vec<RunId>,
    noticed_all: bool,
    /// Replaces [`REASK_GAP`] when set.
    gap: Option<Duration>,
}

impl ThreadUsageState {
    pub(super) fn set_gap(&mut self, gap: Duration) {
        self.gap = Some(gap);
    }

    fn gap(&self) -> Duration {
        self.gap.unwrap_or(REASK_GAP)
    }

    pub(super) fn generation(&self) -> u64 {
        self.read.generation()
    }

    pub(super) fn read(&mut self) -> &mut Read {
        &mut self.read
    }

    /// The usage of `thread`, when it is the thread this state read.
    pub(super) fn usage(&self, thread: &ThreadId) -> Option<&ThreadUsage> {
        self.data.as_ref().filter(|data| &data.thread == thread)
    }

    /// The wall time of `thread`, when the core answered for it.
    pub(super) fn wall(&self, thread: &ThreadId) -> Option<WallSample> {
        self.usage(thread).and(self.wall)
    }

    pub(super) fn forget(&mut self) {
        self.read.forget();
        self.request = None;
        self.data = None;
        self.wall = None;
        self.root = None;
        self.blocked = false;
        self.asked_at = None;
        self.noticed.clear();
        self.noticed_all = false;
        self.dirty = self.thread.is_some();
    }

    /// Follow the selection: another thread starts over, so its cost is never
    /// shown under the earlier thread's.
    pub(super) fn follow(&mut self, thread: Option<&ThreadId>) {
        if self.thread.as_ref() != thread {
            self.thread = thread.cloned();
            self.forget();
        }
    }

    pub(super) fn observe_root(&mut self, thread: Option<&ThreadId>, root: Option<&RunId>) {
        self.follow(thread);
        if self.root.as_ref() != root {
            self.root = root.cloned();
            let fetched_root = self
                .data
                .as_ref()
                .and_then(|usage| usage.current_root_latest.as_ref().map(|latest| &latest.run));
            self.dirty |= fetched_root != root;
        }
    }

    pub(super) fn notice(&mut self, change: &UsageChange) {
        if change.all_runs || self.noticed.len() + change.runs.len() > MAX_NOTICED_RUNS {
            self.noticed_all = true;
            self.noticed.clear();
        } else if !self.noticed_all {
            self.noticed.extend(change.runs.iter().cloned());
        }
    }

    /// Whether the notices so far may concern the thread: every run of it, a run of any lane
    /// (the thread's lanes are in its cost, and the client does not know whose they are), and
    /// every run the cache does not know yet, since that run may be new in this thread.
    fn absorb(&mut self, cache: &Cache) {
        let Some(thread) = &self.thread else {
            self.noticed.clear();
            self.noticed_all = false;
            return;
        };
        let concerned = std::mem::take(&mut self.noticed_all)
            || self.noticed.iter().any(|run| {
                cache.runs.get(run.as_str()).is_none_or(|summary| {
                    &summary.thread == thread || is_lane(cache, &summary.thread)
                })
            });
        self.noticed.clear();
        self.dirty |= concerned;
    }

    /// The request to send now, if any: a new read of the selected thread, or the
    /// settled one asked again for its data. `active` is whether the cost is wanted.
    pub(super) fn due(
        &mut self,
        selected: Option<&ThreadId>,
        cache: &Cache,
        now: Instant,
        active: bool,
    ) -> Option<GetThreadUsage> {
        self.follow(selected);
        self.absorb(cache);
        let thread = self.thread.clone()?;
        if !active || self.blocked {
            return None;
        }
        if *self.read.phase() == Phase::Waiting {
            return self
                .read
                .take_ask_again()
                .then(|| self.request.clone())
                .flatten();
        }
        // A thread not in the cache is a new conversation the core has not seen yet.
        if !self.dirty || !cache.threads.contains_key(thread.as_str()) {
            return None;
        }
        if self.asked_at.is_some_and(|at| now < at + self.gap()) {
            return None;
        }
        self.dirty = false;
        self.asked_at = Some(now);
        let request = GetThreadUsage {
            operation_id: self.read.begin("diagnostics-thread-usage"),
            thread,
        };
        self.request = Some(request.clone());
        Some(request)
    }

    /// How long until a notice may be asked, so the screen wakes for it.
    pub(super) fn wake_in(&self, now: Instant) -> Option<Duration> {
        if self.blocked
            || !self.dirty
            || self.thread.is_none()
            || *self.read.phase() == Phase::Waiting
        {
            return None;
        }
        self.asked_at
            .map(|at| (at + self.gap()).saturating_duration_since(now))
            .filter(|wait| !wait.is_zero())
    }

    /// `received_at` is when the reply reached the client: the wall time of a reply that is
    /// taken runs on from there.
    pub(super) fn reply(
        &mut self,
        generation: u64,
        outcome: ReadOutcome<ThreadUsage>,
        received_at: Instant,
    ) {
        if *self.read.phase() != Phase::Waiting
            || !self
                .read
                .matches(generation, &outcome.operation.operation_id)
        {
            return;
        }
        let error = match outcome.operation.state {
            OperationState::Failed { code } => Some(code),
            _ => None,
        };
        if let Some(usage) = self
            .read
            .accept(generation, &outcome.operation, outcome.data)
        {
            if Some(&usage.thread) == self.thread.as_ref() {
                self.wall = Some(WallSample::new(usage.wall_ms, usage.running, received_at));
                self.data = Some(usage);
            }
        } else if matches!(self.read.phase(), Phase::Failed(_)) {
            self.data = None;
            self.wall = None;
            if let Some(code) = error {
                self.failed(code);
            }
        }
    }

    pub(super) fn reject(&mut self, generation: u64, code: ErrorCode, message: String) {
        if generation == self.read.generation() && *self.read.phase() == Phase::Waiting {
            self.read.fail(generation, message);
            self.failed(code);
        }
    }

    fn failed(&mut self, code: ErrorCode) {
        self.data = None;
        self.wall = None;
        self.dirty |= retry_usage(code);
        self.blocked = !retry_usage(code) && code != ErrorCode::NotFound;
    }
}

/// A cost as the header and the status line show it: `$1.50`, with `*` when it is a
/// lower bound, and `$—` when nothing was recorded or the cost is not known.
pub(crate) fn cost_text(value: Option<&UsageValue>) -> String {
    match value {
        Some(value) if value.totals.requests > 0 || value.incomplete => {
            let cells = cells(&value.totals);
            crate::format::cost_label(cells.cost, cells.lower_bound || value.incomplete)
        }
        _ => "$—".to_owned(),
    }
}

/// What a tooltip adds under `scope` when the cost is a lower bound.
pub(crate) fn cost_hint(scope: &str, value: Option<&UsageValue>) -> String {
    let mut hint = format!("{scope}: {}", cost_text(value));
    if let Some(value) = value {
        let cells = cells(&value.totals);
        if cells.lower_bound {
            hint = format!("{hint}\n{PARTIAL_COST_HINT}");
        }
        if value.incomplete {
            hint = format!("{hint}\n{RETENTION_HINT}");
        }
    }
    hint
}

/// The text and the hover of the conversation header's total cost: the thread, its subagents
/// and the lanes it opened. The hover always splits the thread from its subagents and adds
/// a lanes line only when the thread opened a lane; each part keeps its lower-bound marking.
pub(crate) fn total_cost(usage: Option<&ThreadUsage>) -> (String, String) {
    let Some(usage) = usage else {
        return (cost_text(None), cost_hint("Total cost", None));
    };
    let mut sum = usage.total.clone();
    add(&mut sum.totals, &usage.lanes.total.totals);
    sum.incomplete |= usage.lanes.total.incomplete;
    let subagents = UsageValue {
        totals: subtract(&usage.total.totals, &usage.conversation.totals),
        incomplete: usage.total.incomplete,
    };
    let mut hint = format!(
        "{}\nThis thread: {}\nSubagents: {}",
        cost_hint("Total cost", Some(&sum)),
        cost_text(Some(&usage.conversation)),
        cost_text(Some(&subagents)),
    );
    if usage.lanes.lanes > 0 {
        hint.push_str(&format!(
            "\nLanes ({}): {}",
            usage.lanes.lanes,
            cost_text(Some(&usage.lanes.total)),
        ));
    }
    (cost_text(Some(&sum)), hint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::{
        namespaces::diagnostics::{RequestTiming, RootTiming},
        operation::OperationView,
        views::ThreadSummary,
        wire::Revision,
    };

    #[test]
    fn temporary_rejection_retries_and_mismatched_roots_only_invalidate_on_change() {
        let now = Instant::now();
        let thread = ThreadId::new("thread").unwrap();
        let mut cache = Cache::default();
        let summary: ThreadSummary = serde_json::from_value(serde_json::json!({
            "id": "thread", "project": "project", "title": "",
            "state": "idle", "updated_at": "1", "revision": "1",
        }))
        .unwrap();
        cache.threads.insert(thread.to_string(), summary);
        let mut state = ThreadUsageState::default();
        let old = RunId::new("old-root").unwrap();
        let current = RunId::new("current-root").unwrap();
        state.observe_root(Some(&thread), Some(&old));
        state.due(Some(&thread), &cache, now, true).unwrap();
        state.reject(state.generation(), ErrorCode::LimitExceeded, "busy".into());
        assert!(state.usage(&thread).is_none());
        assert!(state.due(Some(&thread), &cache, now, true).is_none());
        let now = now + REASK_GAP;
        let read = state.due(Some(&thread), &cache, now, true).unwrap();
        let outcome = |request: GetThreadUsage| ReadOutcome {
            operation: OperationView {
                operation_id: request.operation_id,
                state: OperationState::Ready,
                revision: Revision(2),
                result: None,
            },
            data: Some(ThreadUsage {
                wall_ms: 0,
                running: false,
                thread: thread.clone(),
                total: UsageValue::default(),
                conversation: UsageValue::default(),
                current_root_latest: Some(RootTiming {
                    run: old.clone(),
                    latest: RequestTiming::default(),
                }),
                conversation_average: RequestTiming::default(),
                lanes: Default::default(),
            }),
        };
        state.reply(state.generation(), outcome(read), now);
        assert!(state.usage(&thread).is_some());
        state.observe_root(Some(&thread), Some(&current));
        let now = now + REASK_GAP;
        let reask = state.due(Some(&thread), &cache, now, true).unwrap();
        state.reply(state.generation(), outcome(reask), now);
        state.observe_root(Some(&thread), Some(&current));
        assert!(
            state
                .due(Some(&thread), &cache, now + REASK_GAP, true)
                .is_none()
        );
    }

    // Given: a thread read answered with a running wall time, then a stray answer, then a
    //        later answer saying the thread stopped with less time than the clock had reached
    // Then: the sample is taken only with the accepted answer, a later answer replaces it
    //       whatever it says, and a failed read or another selection drops it
    #[test]
    fn the_wall_sample_is_taken_with_an_accepted_answer_and_replaced_or_dropped_with_it() {
        use std::time::Duration;
        let t0 = Instant::now();
        let thread = ThreadId::new("thread").unwrap();
        let mut cache = Cache::default();
        cache.threads.insert(
            thread.to_string(),
            serde_json::from_value(serde_json::json!({
                "id": "thread", "project": "project", "title": "",
                "state": "idle", "updated_at": "1", "revision": "1",
            }))
            .unwrap(),
        );
        let outcome = |request: &GetThreadUsage, wall_ms, running| ReadOutcome {
            operation: OperationView {
                operation_id: request.operation_id.clone(),
                state: OperationState::Ready,
                revision: Revision(2),
                result: None,
            },
            data: Some(ThreadUsage {
                thread: thread.clone(),
                total: UsageValue::default(),
                conversation: UsageValue::default(),
                current_root_latest: None,
                conversation_average: RequestTiming::default(),
                lanes: Default::default(),
                wall_ms,
                running,
            }),
        };
        let mut state = ThreadUsageState::default();
        let first = state.due(Some(&thread), &cache, t0, true).unwrap();
        let stray = GetThreadUsage {
            operation_id: workbench_protocol::ids::OperationId::new("another-operation").unwrap(),
            thread: thread.clone(),
        };
        state.reply(
            state.generation(),
            outcome(&stray, 9_000, true),
            t0 + Duration::from_secs(1),
        );
        assert!(state.wall(&thread).is_none());

        state.reply(
            state.generation(),
            outcome(&first, 5_000, true),
            t0 + Duration::from_secs(1),
        );
        let sample = state.wall(&thread).unwrap();
        assert_eq!(
            sample.shown(t0 + Duration::from_secs(3)),
            Duration::from_secs(7)
        );
        assert!(state.wall(&ThreadId::new("elsewhere").unwrap()).is_none());

        state.notice(&UsageChange {
            runs: Vec::new(),
            all_runs: true,
        });
        let at = t0 + REASK_GAP;
        let second = state.due(Some(&thread), &cache, at, true).unwrap();
        state.reply(state.generation(), outcome(&second, 4_000, false), at);
        let sample = state.wall(&thread).unwrap();
        assert!(!sample.running());
        assert_eq!(
            sample.shown(at + Duration::from_secs(60)),
            Duration::from_secs(4)
        );

        state.notice(&UsageChange {
            runs: Vec::new(),
            all_runs: true,
        });
        let at = at + REASK_GAP;
        state.due(Some(&thread), &cache, at, true).unwrap();
        state.reject(state.generation(), ErrorCode::LimitExceeded, "busy".into());
        assert!(state.wall(&thread).is_none());
    }
    fn value(requests: u64, micro: u64, unpriced: u64, incomplete: bool) -> UsageValue {
        UsageValue {
            totals: workbench_protocol::namespaces::diagnostics::UsageTotals {
                requests,
                recorded_cost_micro_usd: micro,
                unpriced_tokens: unpriced,
                ..Default::default()
            },
            incomplete,
        }
    }

    // Given: a thread's usage with and without lanes / When: the header's total is told
    // Then: the hover always gives the thread's and its subagents' share; the lanes line and
    //       their addition to the total appear only with lanes, keeping a lower bound
    #[test]
    fn the_total_adds_the_lanes_and_the_hover_splits_thread_subagents_and_lanes() {
        let usage = |lanes: u32, lane_value: UsageValue| ThreadUsage {
            wall_ms: 0,
            running: false,
            thread: ThreadId::new("t").unwrap(),
            total: value(3, 2_000_000, 0, false),
            conversation: value(1, 1_500_000, 0, false),
            current_root_latest: None,
            conversation_average: RequestTiming::default(),
            lanes: workbench_protocol::namespaces::diagnostics::LaneUsage {
                lanes,
                total: lane_value,
            },
        };
        let (text, hint) = total_cost(Some(&usage(0, UsageValue::default())));
        assert_eq!(text, "$2.00");
        assert!(hint.starts_with("Total cost: $2.00"), "{hint}");
        assert!(hint.contains("This thread: $1.50"), "{hint}");
        assert!(hint.contains("Subagents: $0.50"), "{hint}");
        assert!(!hint.contains("Lanes"), "{hint}");
        assert_eq!(total_cost(None).0, "$—");

        let (text, hint) = total_cost(Some(&usage(2, value(2, 500_000, 0, false))));
        assert_eq!(text, "$2.50");
        assert!(hint.starts_with("Total cost: $2.50"), "{hint}");
        assert!(hint.contains("This thread: $1.50"), "{hint}");
        assert!(hint.contains("Subagents: $0.50"), "{hint}");
        assert!(
            hint.lines().any(|line| line == "Lanes (2): $0.50"),
            "{hint}"
        );

        let (text, hint) = total_cost(Some(&usage(1, value(1, 500_000, 0, true))));
        assert_eq!(text, "$2.50*");
        assert!(
            hint.lines().any(|line| line == "Lanes (1): $0.50*"),
            "{hint}"
        );
        assert!(hint.contains(RETENTION_HINT), "{hint}");
    }

    #[test]
    fn a_cost_is_marked_a_lower_bound_and_nothing_recorded_is_a_dash() {
        assert_eq!(cost_text(None), "$—");
        assert_eq!(cost_text(Some(&value(0, 0, 0, false))), "$—");
        assert_eq!(cost_text(Some(&value(2, 1_500_000, 0, false))), "$1.50");
        assert_eq!(cost_text(Some(&value(2, 1_500_000, 9, false))), "$1.50*");
        assert_eq!(cost_text(Some(&value(0, 0, 0, true))), "$0.00*");
        assert_eq!(cost_text(Some(&value(2, 1_500_000, 0, true))), "$1.50*");
    }

    #[test]
    fn the_tooltip_explains_why_a_cost_is_a_lower_bound() {
        let plain = cost_hint("Scope", Some(&value(1, 1_000_000, 0, false)));
        assert_eq!(plain, "Scope: $1.00");
        let partial = cost_hint("Scope", Some(&value(1, 1_000_000, 5, false)));
        assert!(partial.contains(PARTIAL_COST_HINT));
        let rolled = cost_hint("Scope", Some(&value(1, 1_000_000, 0, true)));
        assert!(rolled.contains(RETENTION_HINT));
    }
}
