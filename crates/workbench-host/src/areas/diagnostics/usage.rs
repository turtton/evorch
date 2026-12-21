//! The usage of one thread or one run, read from the ledger rows of its runs
//! (ADR 0045 E4). The reduction is the summary's own ([`add_request`]), so a
//! request counts the same here as in the usage tab.
//!
//! A thread is its runs: every run `runs_of_thread` lists, whichever of them
//! started the conversation, continued it or was started by one of those. The
//! ledger's own run-to-thread attribution is not used (a request carries its
//! run, and the attribution is written late). Costs are the recorded ones.
mod wall;

pub(super) use wall::Observation;
use wall::Wall;

use super::{add_request, merge};
use crate::queries::{error, storage_error};
use std::collections::BTreeSet;
use storage::{
    Database, RunStateHistory,
    usage::{UsageRequestRecord, UsageRequestRow, UsageStatus},
};
use workbench_protocol::{
    errors::{ErrorCode, WorkbenchError},
    ids::{RunId, ThreadId},
    namespaces::diagnostics::{
        LaneUsage, RequestTiming, RootTiming, RunContextObservation, RunUsage, ThreadUsage,
        UsageContextSource, UsageTotals, UsageValue,
    },
};

const DAY_NS: i64 = 86_400 * 1_000_000_000;

/// Whether requests of something created at `created_at_ns` (`None` when that is
/// unknown) may have been rolled up into days by now. A rolled-up request keeps
/// neither its run nor its thread, so the rows that are left are a lower bound.
/// A retention of 0 days turns the roll-up off: nothing leaves the ledger.
pub(super) fn may_be_rolled_up(
    created_at_ns: Option<i64>,
    now_ns: i64,
    retention_days: u32,
) -> bool {
    if retention_days == 0 {
        return false;
    }
    let kept = i64::from(retention_days).saturating_mul(DAY_NS);
    created_at_ns.is_none_or(|created| created < now_ns.saturating_sub(kept))
}

fn totals_of<'a>(rows: impl IntoIterator<Item = &'a UsageRequestRow>) -> UsageTotals {
    let mut totals = UsageTotals::default();
    for row in rows {
        let mut one = UsageTotals::default();
        add_request(&mut one, row);
        merge(&mut totals, &one);
    }
    totals
}

#[derive(Default)]
struct Timing<'a> {
    latest: Option<&'a UsageRequestRecord>,
    /// Output tokens and the whole request time of the rows that have both.
    output: u128,
    request_ms: u128,
    ttft_ms: u128,
    ttft_count: u128,
    /// Numerator and denominator of the generation rate, summed over the rows that qualify.
    generation_output: u128,
    generation_ms: u128,
    /// Observed first generation output times.
    generation_ttft_ms: u128,
    generation_ttft_count: u128,
}

/// The generation span of `row`: `(output_tokens - 1, duration_ms - generation_ttft_ms)` when
/// the request observed a usable streamed generation span, reported usage and has more than
/// one output token, and `None` otherwise. The first observed output counts as one token, and
/// the span is the time after it, ending at completion. An inconsistent observation is not
/// corrected into a measurement.
fn generation_span(row: &UsageRequestRecord) -> Option<(u128, u128)> {
    let observation = row.generation?;
    let duration_ms = request_ms(row)?;
    if !observation.usable_span || row.output_tokens <= 1 || observation.first_ms >= duration_ms {
        return None;
    }
    Some((
        u128::from(row.output_tokens - 1),
        u128::from(duration_ms - observation.first_ms),
    ))
}

impl<'a> Timing<'a> {
    fn add(&mut self, row: &'a UsageRequestRecord) {
        if row.status != UsageStatus::Ok || !matches!(row.purpose.as_deref(), None | Some("agent"))
        {
            return;
        }
        if self
            .latest
            .is_none_or(|latest| (row.at_ns, &row.request_id) > (latest.at_ns, &latest.request_id))
        {
            self.latest = Some(row);
        }
        if let Some(request_ms) = request_ms(row) {
            self.output += u128::from(row.output_tokens);
            self.request_ms += u128::from(request_ms);
        }
        if let Some(ttft) = row.ttft_ms {
            self.ttft_ms += u128::from(ttft);
            self.ttft_count += 1;
        }
        // An observation later than the request duration is not a measurement of it; the
        // first output time is still counted only when it is within the duration.
        if let Some(observation) = row.generation
            && observation.first_ms <= row.duration_ms
        {
            self.generation_ttft_ms += u128::from(observation.first_ms);
            self.generation_ttft_count += 1;
        }
        if let Some((output, span_ms)) = generation_span(row) {
            self.generation_output += output;
            self.generation_ms += span_ms;
        }
    }

    fn latest(&self) -> RequestTiming {
        self.latest
            .map_or_else(RequestTiming::default, |row| RequestTiming {
                tokens_per_second_x10: request_ms(row)
                    .and_then(|ms| rate(u128::from(row.output_tokens), u128::from(ms))),
                ttft_ms: row.ttft_ms,
                generation_tokens_per_second_x10: generation_span(row)
                    .and_then(|(output, span_ms)| rate(output, span_ms)),
                generation_ttft_ms: row
                    .generation
                    .filter(|observation| observation.first_ms <= row.duration_ms)
                    .map(|observation| observation.first_ms),
                input_tokens: row.usage_reported.then_some(row.input_tokens),
                cache_read_tokens: row.usage_reported.then_some(row.cache_read_tokens),
            })
    }

    fn average(&self) -> RequestTiming {
        RequestTiming {
            tokens_per_second_x10: rate(self.output, self.request_ms),
            ttft_ms: rounded_ratio(self.ttft_ms, self.ttft_count),
            generation_tokens_per_second_x10: rate(self.generation_output, self.generation_ms),
            generation_ttft_ms: rounded_ratio(self.generation_ttft_ms, self.generation_ttft_count),
            ..RequestTiming::default()
        }
    }
}

/// The two requests a run's measured size is chosen from, among the run's own model requests
/// (not a title or a routing request): the newest of any status and the newest successful
/// one. They are picked by the same order as [`Timing`]'s latest, `(at_ns, request_id)`, and
/// whether a request reported anything is not a condition of the pick: a newer request that
/// reported nothing is the newest, and nothing older stands in for it.
#[derive(Default)]
struct Observed<'a> {
    newest: Option<&'a UsageRequestRow>,
    newest_success: Option<&'a UsageRequestRow>,
}

impl<'a> Observed<'a> {
    fn add(&mut self, row: &'a UsageRequestRow) {
        let record = &row.record;
        if !matches!(record.purpose.as_deref(), None | Some("agent")) {
            return;
        }
        let newer = |held: Option<&UsageRequestRow>| {
            held.is_none_or(|held| {
                (record.at_ns, &record.request_id) > (held.record.at_ns, &held.record.request_id)
            })
        };
        if newer(self.newest) {
            self.newest = Some(row);
        }
        if record.status == UsageStatus::Ok && newer(self.newest_success) {
            self.newest_success = Some(row);
        }
    }

    /// The size of the conversation as the provider measured it: the context the newest
    /// request reported (a failed attempt's too); without one, the input the newest
    /// successful request reported, the cached part included; without that, none (a
    /// placeholder zero is not a measurement, and no older request is taken in its place).
    fn measured(&self) -> Option<RunContextObservation> {
        let observation = |row: &UsageRequestRow, tokens, source| RunContextObservation {
            tokens,
            source,
            local_time: format!("{} {}", row.day, row.time),
        };
        if let Some(row) = self.newest
            && let Some(tokens) = row.record.context_tokens
        {
            return Some(observation(
                row,
                tokens,
                UsageContextSource::ProviderContext,
            ));
        }
        let row = self.newest_success?;
        row.record.usage_reported.then(|| {
            observation(
                row,
                row.record.input_tokens,
                UsageContextSource::ReportedInput,
            )
        })
    }
}

/// The whole time of `row`, the span its output tokens are divided by. The throughput of a
/// completed request counts the time before the first output too, because the reported
/// output tokens may include reasoning produced then. `None` when the provider reported no
/// usage or the request has no duration (nothing to divide by). Whether a first output was
/// observed does not matter.
pub(super) fn request_ms(row: &UsageRequestRecord) -> Option<u64> {
    (row.usage_reported && row.duration_ms > 0).then_some(row.duration_ms)
}

fn rounded_ratio(numerator: u128, denominator: u128) -> Option<u64> {
    (denominator != 0)
        .then(|| u64::try_from((numerator + denominator / 2) / denominator).unwrap_or(u64::MAX))
}

pub(super) fn rate(output: u128, duration_ms: u128) -> Option<u64> {
    rounded_ratio(output * 10_000, duration_ms)
}

/// The usage of `thread`. A thread without a row and without runs is unknown; one
/// that has runs but no row cannot say when it began, so its usage is incomplete
/// (unless the ledger keeps every request). `observe` looks at the live process, and is
/// called only when a run has an interval with no recorded end.
pub(super) fn thread_usage(
    database: &Database,
    observe: &dyn Fn() -> Observation,
    thread: &ThreadId,
    now_ns: i64,
    retention_days: u32,
) -> Result<ThreadUsage, WorkbenchError> {
    let (runs, histories) = database
        .thread_state_histories(thread.as_str())
        .map_err(storage_error)?;
    let all: BTreeSet<&str> = runs.iter().map(|run| run.run_id.as_str()).collect();
    let roots: BTreeSet<&str> = runs
        .iter()
        .filter(|run| run.depth == 0)
        .map(|run| run.run_id.as_str())
        .collect();
    let rows = if all.is_empty() {
        Vec::new()
    } else {
        let ids: Vec<String> = all.iter().map(|id| (*id).to_owned()).collect();
        database
            .usage_requests_for_runs(&ids)
            .map_err(storage_error)?
    };
    let thread_row = database.thread(thread.as_str()).map_err(storage_error)?;
    let created_at_ns = thread_row.as_ref().map(|row| row.created_at_ns);
    let current_root = thread_row
        .and_then(|row| row.root_run_id)
        .and_then(|id| RunId::new(id).ok());
    if created_at_ns.is_none() && all.is_empty() {
        return Err(error(ErrorCode::NotFound, "unknown thread"));
    }
    let incomplete = may_be_rolled_up(created_at_ns, now_ns, retention_days);
    let in_roots = |row: &&UsageRequestRow| {
        row.record
            .run_id
            .as_deref()
            .is_some_and(|run| roots.contains(run))
    };
    let mut conversation_timing = Timing::default();
    for row in rows.iter().filter(in_roots) {
        conversation_timing.add(&row.record);
    }
    let current_root_latest = current_root.map(|run| {
        let mut timing = Timing::default();
        for row in &rows {
            if row.record.run_id.as_deref() == Some(run.as_str()) {
                timing.add(&row.record);
            }
        }
        RootTiming {
            run,
            latest: timing.latest(),
        }
    });
    let wall = wall_of_histories(&histories, observe);
    Ok(ThreadUsage {
        thread: thread.clone(),
        total: UsageValue {
            totals: totals_of(&rows),
            incomplete,
        },
        conversation: UsageValue {
            totals: totals_of(rows.iter().filter(in_roots)),
            incomplete,
        },
        current_root_latest,
        conversation_average: conversation_timing.average(),
        lanes: lane_usage(database, thread, now_ns, retention_days)?,
        wall_ms: wall.wall_ms,
        running: wall.running,
    })
}

/// What the lanes opened from `thread` cost. A lane belongs to the thread that opened it
/// (its origin) for good, so a detach, a reattach to another lead or a close moves nothing.
/// Each lane is read as a thread of its own, and is incomplete as such.
fn lane_usage(
    database: &Database,
    thread: &ThreadId,
    now_ns: i64,
    retention_days: u32,
) -> Result<LaneUsage, WorkbenchError> {
    let mut usage = LaneUsage::default();
    for lane in database
        .lane_threads_opened_from(thread.as_str())
        .map_err(storage_error)?
    {
        let ids: Vec<String> = database
            .runs_of_thread(&lane)
            .map_err(storage_error)?
            .into_iter()
            .map(|run| run.run_id)
            .collect();
        let rows = if ids.is_empty() {
            Vec::new()
        } else {
            database
                .usage_requests_for_runs(&ids)
                .map_err(storage_error)?
        };
        let created_at_ns = database
            .thread(&lane)
            .map_err(storage_error)?
            .map(|row| row.created_at_ns);
        usage.lanes += 1;
        merge(&mut usage.total.totals, &totals_of(&rows));
        usage.total.incomplete |= may_be_rolled_up(created_at_ns, now_ns, retention_days);
    }
    Ok(usage)
}

/// The usage of `run` alone. A run with no request, no thread and no saved context
/// is unknown; one whose thread is unknown cannot say when it began, so its usage
/// is incomplete (unless the ledger keeps every request).
pub(super) fn run_usage(
    database: &Database,
    observe: &dyn Fn() -> Observation,
    run: &RunId,
    now_ns: i64,
    retention_days: u32,
) -> Result<RunUsage, WorkbenchError> {
    let ids = [run.as_str().to_owned()];
    let rows = database
        .usage_requests_for_runs(&ids)
        .map_err(storage_error)?;
    let placement = database
        .thread_of_run(run.as_str())
        .map_err(storage_error)?;
    let created_at_ns = match placement {
        Some(placement) => database
            .thread(&placement.thread_id)
            .map_err(storage_error)?
            .map(|thread| thread.created_at_ns),
        None => None,
    };
    let saved = database
        .run_context_parent(run.as_str())
        .map_err(storage_error)?
        .is_some();
    if rows.is_empty() && created_at_ns.is_none() && !saved {
        return Err(error(ErrorCode::NotFound, "unknown run"));
    }
    let incomplete = may_be_rolled_up(created_at_ns, now_ns, retention_days);
    let mut timing = Timing::default();
    let mut observed = Observed::default();
    for row in &rows {
        timing.add(&row.record);
        observed.add(row);
    }
    let history = database
        .run_state_history(run.as_str())
        .map_err(storage_error)?;
    let wall = wall_of_histories(history.as_slice(), observe);
    Ok(RunUsage {
        run: run.clone(),
        total: UsageValue {
            totals: totals_of(&rows),
            incomplete,
        },
        latest: timing.latest(),
        average: timing.average(),
        measured: observed.measured(),
        wall_ms: wall.wall_ms,
        running: wall.running,
    })
}

/// The wall time of the runs whose state histories are given: the union of their running
/// intervals. The live process is observed only when some interval has no recorded end.
fn wall_of_histories(histories: &[RunStateHistory], observe: &dyn Fn() -> Observation) -> Wall {
    let spans: Vec<wall::RunSpans> = histories.iter().map(wall::fold).collect();
    let observation = wall::needs_observation(&spans).then(observe);
    wall::wall_of(&spans, observation.as_ref())
}
