//! The wall time of a run or a thread: how long it was running, from the recorded state
//! transitions of its runs.
//!
//! This is a pure fold over what the log holds, plus one observation of the runtime for an
//! interval that has no recorded end. Nothing is kept between two queries.
//!
//! A run is running from a transition into `Running` until the next transition out of it.
//! `Waiting` ends an interval whatever it waits for (the reason is not looked at), while an
//! approval wait is an overlay on a running run and never leaves `Running`. A transition that
//! closes an interval adds it only when it leaves `Running` itself: a run that was recorded as
//! running by an earlier core and is found `Pending`, `Waiting` or `Stopped` by the next
//! transition has an end nobody saw, and the time up to it is not proven. A re-registration
//! (`Pending -> Pending`) discards an interval still open. A row the log cannot identify
//! between two transitions discards the interval that spans it. Every figure is therefore a
//! lower bound.
use event_bus::{AgentRunPhase, EventMeta};
use std::collections::BTreeSet;
use storage::{RunStateHistory, StateTransition};

/// One half-open interval `[start, end)` of Unix nanoseconds.
type Span = (i64, i64);

/// What the log says of one run: the intervals it closed and the start of one it did not.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct RunSpans {
    pub run_id: String,
    pub closed: Vec<Span>,
    pub open_since_ns: Option<i64>,
}

/// The wall time answered for a run or a thread.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Wall {
    pub wall_ms: u64,
    pub running: bool,
}

/// One look at the live process, taken at most once per query and only when an interval has
/// no recorded end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::areas::diagnostics) struct Observation {
    /// Now, on the wall clock, in Unix nanoseconds.
    pub now_ns: i64,
    /// How long this process's event clock has run: the longest an interval of this process
    /// can be. An interval recorded by an earlier core started before it.
    pub event_clock_ns: i64,
    /// The runs the runtime holds in the `Running` phase.
    pub running: BTreeSet<String>,
}

impl Observation {
    /// The clock of an observation taken now; `running` is what the runtime reported.
    pub(in crate::areas::diagnostics) fn at_now(running: BTreeSet<String>) -> Self {
        let meta = EventMeta::now();
        let now_ns = meta
            .wall_clock
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| {
                i64::try_from(since.as_nanos()).unwrap_or(i64::MAX)
            });
        Self {
            now_ns,
            event_clock_ns: i64::try_from(meta.monotonic.as_nanos()).unwrap_or(i64::MAX),
            running,
        }
    }

    /// Whether the open interval of `run`, begun at `start_ns`, is running now: the runtime
    /// holds the same run in `Running`, and the start is not older than this process's event
    /// clock, so an earlier core's `Running` that nothing closed is not carried to now.
    fn continues(&self, run: &str, start_ns: i64) -> bool {
        let age = self.now_ns.saturating_sub(start_ns);
        self.running.contains(run) && (0..=self.event_clock_ns).contains(&age)
    }
}

/// Folds the transitions of one run, in id order, into its intervals.
pub(super) fn fold(history: &RunStateHistory) -> RunSpans {
    let mut spans = RunSpans {
        run_id: history.run_id.clone(),
        ..RunSpans::default()
    };
    let mut open: Option<i64> = None;
    for transition in &history.transitions {
        step(&mut spans.closed, &mut open, transition);
    }
    spans.open_since_ns = if history.gap_after { None } else { open };
    spans
}

fn step(closed: &mut Vec<Span>, open: &mut Option<i64>, transition: &StateTransition) {
    if transition.gap_before {
        *open = None;
    }
    let at = transition.wall_clock_ns;
    match transition.to {
        AgentRunPhase::Running => {
            open.get_or_insert(at);
        }
        AgentRunPhase::Pending => *open = None,
        AgentRunPhase::Waiting
        | AgentRunPhase::Stopped
        | AgentRunPhase::Done
        | AgentRunPhase::Error => {
            if let (AgentRunPhase::Running, Some(start)) = (transition.from, open.take())
                && at > start
            {
                closed.push((start, at));
            }
            *open = None;
        }
    }
}

/// Whether any of `runs` has an interval with no recorded end, so the runtime must be asked.
pub(super) fn needs_observation(runs: &[RunSpans]) -> bool {
    runs.iter().any(|run| run.open_since_ns.is_some())
}

/// The union of the intervals of `runs`, the open ones ended now when `observation` says
/// they still run. Overlaps count once; milliseconds are cut off once, at the end.
pub(super) fn wall_of(runs: &[RunSpans], observation: Option<&Observation>) -> Wall {
    let mut spans: Vec<Span> = runs
        .iter()
        .flat_map(|run| run.closed.iter().copied())
        .collect();
    let mut running = false;
    if let Some(observation) = observation {
        for run in runs {
            if let Some(start) = run.open_since_ns
                && observation.continues(&run.run_id, start)
            {
                running = true;
                spans.push((start, observation.now_ns));
            }
        }
    }
    Wall {
        wall_ms: u64::try_from(union_ns(spans) / 1_000_000).unwrap_or(u64::MAX),
        running,
    }
}

fn union_ns(mut spans: Vec<Span>) -> i64 {
    spans.sort_unstable();
    let mut total = 0_i64;
    let mut reach: Option<i64> = None;
    for (start, end) in spans {
        if end <= start {
            continue;
        }
        let from = reach.map_or(start, |reach| start.max(reach));
        if end > from {
            total = total.saturating_add(end - from);
        }
        reach = Some(reach.map_or(end, |reach| reach.max(end)));
    }
    total
}

#[cfg(test)]
mod tests;
