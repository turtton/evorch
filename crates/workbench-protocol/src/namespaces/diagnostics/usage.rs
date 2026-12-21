//! Scoped usage and the live usage window (ADR 0045 E4, PR 1).
//!
//! Costs here are the ones the ledger recorded with each request (the price of
//! that time), never recomputed from today's prices. A value is a
//! [`UsageTotals`] plus whether the ledger may be missing requests of its scope.
//!
//! The core answers these queries as read operations (see [`ReadOutcome`]); it
//! keeps no usage state between two queries. A client that wants the current
//! value asks again, and `usage_changed` only says that asking again may give
//! another answer: it carries no value and no delta.
//!
//! [`ReadOutcome`]: super::ReadOutcome
use super::{UsageRange, UsageTotals};
use crate::{
    ids::{OperationId, PageCursor, ProjectId, RunId, ThreadId},
    limits::{MAX_NAME_BYTES, MAX_PAGE_SIZE},
    queries::PageRequest,
    validation::{ValidationError, check_count, check_line},
};
use serde::{Deserialize, Serialize};

/// Most run ids one `usage_changed` event names; more is announced as a change
/// of every run.
pub const MAX_USAGE_CHANGED_RUNS: usize = 64;
/// Minute buckets of [`LiveUsage::minutes`]: the longest window the live view shows.
pub const LIVE_USAGE_MINUTES: usize = 180;
/// Most quota windows one [`LiveUsage`] sums.
pub const MAX_QUOTA_WINDOW_USAGES: usize = 32;

/// What a scope used, and whether the ledger may lack requests of that scope.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageValue {
    pub totals: UsageTotals,
    /// `true` when requests of this scope may have left the ledger (rolled up
    /// into days after the retention period, which drops their run and thread),
    /// so the totals are a lower bound.
    pub incomplete: bool,
}

/// The usage of one thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadUsage {
    pub thread: ThreadId,
    /// Every run of the thread: conversation roots, continued roots and the
    /// runs they started.
    pub total: UsageValue,
    /// The conversation roots only (the runs that have no parent run).
    pub conversation: UsageValue,
    /// The current root, if there is one, and any timing observed on its latest successful request.
    pub current_root_latest: Option<RootTiming>,
    /// Timing averaged over retained successful response requests of the conversation roots.
    pub conversation_average: RequestTiming,
    /// The lanes opened from this thread, which `total` does not include.
    pub lanes: LaneUsage,
    /// How long the thread was running, in milliseconds: the union of the Running intervals of
    /// every run of the thread (earlier roots and the runs they started included, lanes not),
    /// so two runs that overlap count once. An interval still open when the core answered is
    /// included up to that moment. A lower bound: time the stored history cannot prove is not
    /// counted.
    pub wall_ms: u64,
    /// `true` when `wall_ms` still grows: some run of the thread is running now. The client
    /// advances the value by the time since it received it, and only while this is set.
    pub running: bool,
}

/// What the lanes opened from a thread cost: every lane whose origin is the thread, closed
/// ones included and whoever manages them now (a detach or a reattach to another thread
/// does not move a lane's cost away from the thread that opened it).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneUsage {
    /// How many lanes the thread opened.
    pub lanes: u32,
    /// The usage of all their runs; `incomplete` when any lane's may have left the ledger.
    pub total: UsageValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootTiming {
    pub run: RunId,
    pub latest: RequestTiming,
}

/// Missing observations are not zero. Rates are rounded to the nearest tenth of a token/s.
///
/// `tokens_per_second_x10` is the effective throughput of the completed request: reported output
/// tokens / the whole request duration (`duration_ms`, which includes the time to the first
/// output). The output tokens may include reasoning produced before the first output, so that
/// time is part of the divisor. It is absent when the provider reported no usage or the request
/// has no duration; whether a first output was observed (`ttft_ms`) does not matter. An average
/// is the sum of the output tokens over the sum of the durations of the requests that have a
/// value, so it is weighted by duration.
///
/// `generation_tokens_per_second_x10` is an estimate of the generation rate after the first
/// streamed output: `(output_tokens - 1)` / (the request duration minus `generation_ttft_ms`),
/// counting reasoning deltas too, and including the wait from the last delta to completion. It
/// is present only for a streaming request that reported usage, has more than one output token,
/// observed a first output before its duration, observed a further nonempty generation delta in
/// a later receive unit, and (when the provider reported reasoning tokens) also observed a
/// reasoning delta. Its average sums the numerators and the denominators over the requests that
/// qualify, subtracting one token per request, so it is not the mean of the rates. A provider
/// that delivers its whole reasoning as one delta and then streams the visible text overstates
/// this estimate: the reasoning tokens are counted in the numerator but their time is not.
///
/// `ttft_ms` is the time to the first visible output (a nonempty text delta or a tool-call
/// delta); `generation_ttft_ms` is the time to the first observed generation output, which
/// includes reasoning deltas. They are different measurements of the same request and are never
/// substituted for one another. `generation_ttft_ms` is absent for rows written before it
/// existed, for non-streaming requests and for requests that observed no generation delta; its
/// average is the mean of the requests that observed one, whether or not they reported usage.
///
/// The token counts are of the latest successful response request alone, for the cache hit
/// rate of that request (`cache_read_tokens / input_tokens`, the input being the normalised
/// total that includes the cached part). They are absent in an average, and when the
/// provider reported no usage for the request.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestTiming {
    pub tokens_per_second_x10: Option<u64>,
    pub ttft_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_tokens_per_second_x10: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_ttft_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
}

/// The size of a run's conversation as the provider measured it, and the request that says so.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunContextObservation {
    pub tokens: u64,
    pub source: UsageContextSource,
    /// When that request ended, on the ledger's local clock, `YYYY-MM-DD HH:MM:SS`.
    pub local_time: String,
}

impl RunContextObservation {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("local_time", &self.local_time, 32, false)
    }
}

/// The usage of one run alone: the runs it started are not included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunUsage {
    pub run: RunId,
    pub total: UsageValue,
    /// Both figures are from the same latest successful response request.
    pub latest: RequestTiming,
    /// Average over retained successful response requests of this run.
    pub average: RequestTiming,
    /// The size of the conversation as of the newest retained request among the run's own model
    /// requests (not a title or a routing request): the context that request reported (a
    /// failed attempt's too), else the input the newest successful one reported, the cached
    /// part included; none when neither reported one. Chosen among every retained request of
    /// the run, however many there are, and never from an older request in place of a newer
    /// one that reported nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured: Option<RunContextObservation>,
    /// How long this run alone was running, in milliseconds (the runs it started are not
    /// included). An interval still open when the core answered is included up to that
    /// moment. A lower bound, like [`ThreadUsage::wall_ms`].
    pub wall_ms: u64,
    /// `true` when `wall_ms` still grows: the run is running now.
    pub running: bool,
}

impl RunUsage {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.measured
            .as_ref()
            .map_or(Ok(()), RunContextObservation::validate)
    }
}

/// What the requests of one profile used inside one quota window. The core
/// fills these in once it knows the quota windows; until then the list is empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaWindowUsage {
    pub profile: String,
    pub window: String,
    pub totals: UsageTotals,
    /// The window reaches beyond detailed ledger retention; these totals are a lower bound.
    pub incomplete: bool,
}

/// The usage a live view shows, as of one moment. Averages, burn rates and
/// forecasts are the client's to compute from these totals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveUsage {
    /// The moment the minute buckets end at, in Unix milliseconds.
    pub as_of_ms: u64,
    /// Exactly [`LIVE_USAGE_MINUTES`] buckets, oldest first: bucket `i` covers
    /// `[as_of - (180 - i) minutes, as_of - (179 - i) minutes)`. A minute
    /// without a request is an empty bucket.
    pub minutes: Vec<UsageTotals>,
    /// The ledger's local day (`YYYY-MM-DD`) and its bounds in Unix milliseconds.
    pub local_day: String,
    pub day_start_ms: u64,
    pub day_end_ms: u64,
    /// Everything of the local day so far.
    pub today: UsageTotals,
    /// Everything since the first of the local day's month.
    pub month: UsageTotals,
    pub quota_windows: Vec<QuotaWindowUsage>,
}

impl LiveUsage {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.minutes.len() != LIVE_USAGE_MINUTES {
            return Err(ValidationError::Inconsistent {
                field: "minutes",
                reason: "must hold exactly one bucket per minute of the window",
            });
        }
        if self.day_start_ms >= self.day_end_ms {
            return Err(ValidationError::Inconsistent {
                field: "day_end_ms",
                reason: "must be after the start of the day",
            });
        }
        check_line("local_day", &self.local_day, 16, false)?;
        check_count(
            "quota_windows",
            self.quota_windows.len(),
            MAX_QUOTA_WINDOW_USAGES,
        )?;
        for window in &self.quota_windows {
            check_line("profile", &window.profile, MAX_NAME_BYTES, false)?;
            check_line("window", &window.window, MAX_NAME_BYTES, false)?;
        }
        Ok(())
    }
}

/// The usage of a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetThreadUsage {
    pub operation_id: OperationId,
    pub thread: ThreadId,
}

/// The usage of a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetRunUsage {
    pub operation_id: OperationId,
    pub run: RunId,
}

/// The live usage. Every question reads the ledger once; nothing is kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetLiveUsage {
    pub operation_id: OperationId,
    /// The period of the usage summary the client shows beside it: a request counts only if
    /// its local day lies in it, on top of the minute, today and month windows (the windows
    /// reach no further back than the month, so only a shorter period narrows them).
    pub range: UsageRange,
    /// Narrows the minute buckets, today and the month. The quota windows are the
    /// account's own and are never narrowed, by the filter or by the period.
    #[serde(default, skip_serializing_if = "UsageFilter::is_empty")]
    pub filter: UsageFilter,
}

/// Most values of one kind a [`UsageFacets`] lists.
pub const MAX_USAGE_FACETS: usize = 256;

/// How many local days back, today included, a thread's retained requests are counted in
/// the usage summary. A rolled-up day keeps no thread, so a thread's usage is what the
/// ledger still holds in detail inside this window; older detail is not counted.
pub const THREAD_USAGE_DAYS: u32 = 90;

/// What the usage reads that take it count, all of it at once (each set field must match;
/// an empty filter counts everything). Values are matched exactly, by id for a project and
/// a thread; names are shown by the client.
///
/// A thread is its runs, as the scoped usage of a thread counts them. A rolled-up day keeps
/// no run or thread, so while a thread is chosen the days are not counted: the figures are
/// the retained requests of that thread only. A project, a provider, a model, a role and a
/// purpose are all kept by a rolled-up day and narrow it like a request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The agent role that made the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
}

impl UsageFilter {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        for (field, value) in [
            ("provider", &self.provider),
            ("model", &self.model),
            ("role", &self.role),
            ("purpose", &self.purpose),
        ] {
            if let Some(value) = value {
                check_line(field, value, MAX_NAME_BYTES, false)?;
            }
        }
        Ok(())
    }
}

/// A provider and one of its models.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageModelRef {
    pub provider: String,
    pub model: String,
}

/// The values a [`UsageFilter`] can be set to: the ones the period holds, whatever the
/// filter is, so that one value can be replaced by another. Each list is sorted and holds
/// at most [`MAX_USAGE_FACETS`] values. Threads are not listed: a client knows its own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageFacets {
    pub models: Vec<UsageModelRef>,
    pub roles: Vec<String>,
    pub purposes: Vec<String>,
    pub projects: Vec<ProjectId>,
}

impl UsageFacets {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        check_count("facet models", self.models.len(), MAX_USAGE_FACETS)?;
        check_count("facet roles", self.roles.len(), MAX_USAGE_FACETS)?;
        check_count("facet purposes", self.purposes.len(), MAX_USAGE_FACETS)?;
        check_count("facet projects", self.projects.len(), MAX_USAGE_FACETS)?;
        for model in &self.models {
            check_line("provider", &model.provider, MAX_NAME_BYTES, true)?;
            check_line("model", &model.model, MAX_NAME_BYTES, true)?;
        }
        for value in self.roles.iter().chain(&self.purposes) {
            check_line("facet", value, MAX_NAME_BYTES, false)?;
        }
        Ok(())
    }
}

/// Which usage a `usage_changed` event says may have changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageChange {
    /// The runs whose usage may have changed (a ledger commit, or a state change that opens or
    /// closes a running interval), at most [`MAX_USAGE_CHANGED_RUNS`];
    /// empty when `all_runs` is set.
    pub runs: Vec<RunId>,
    /// Any run may have changed: more runs than `runs` can name, or a request
    /// that names no run. The live usage changes with every request, whatever
    /// this says.
    pub all_runs: bool,
}

impl UsageChange {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_count("runs", self.runs.len(), MAX_USAGE_CHANGED_RUNS)?;
        // Either the runs are named, or all of them are meant; never both or neither.
        if self.all_runs != self.runs.is_empty() {
            return Err(ValidationError::Inconsistent {
                field: "runs",
                reason: "either names the changed runs or says that all runs changed",
            });
        }
        Ok(())
    }
}

// ---- request events -----------------------------------------------------------

/// Which requests the request log lists, on top of the filter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageRequestStatus {
    #[default]
    All,
    /// Only the attempts that failed.
    Failed,
}

/// One page of the log of retained requests, newest first.
///
/// The conditions are the ones of the usage summary: the period, the [`UsageFilter`] (one
/// predicate for every usage read, a thread counting the last [`THREAD_USAGE_DAYS`] days),
/// and, on top, one run and whether only the failed attempts are listed. A request that a
/// roll-up already folded into a day is not listed: a rolled-up day keeps no request.
///
/// Each page is a read operation of its own, named by `operation_id`: the same id with the
/// same request (cursor included) answers the same page again. `page.cursor` is the
/// `next_cursor` of the page before and is valid only for the same conditions: another
/// condition, a cursor the core no longer holds (it keeps a bounded number, and none
/// survives a restart) or one it never issued is a `Conflict`, to be answered by asking
/// for the first page again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetUsageRequests {
    pub operation_id: OperationId,
    pub range: UsageRange,
    #[serde(default, skip_serializing_if = "UsageFilter::is_empty")]
    pub filter: UsageFilter,
    /// Only the requests of this run (the run alone, not the runs it started).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
    #[serde(default)]
    pub status: UsageRequestStatus,
    #[serde(default)]
    pub page: PageRequest,
}

/// Where the context figure of a request comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageContextSource {
    /// The context the provider reported as occupied when the request ended.
    ProviderContext,
    /// No such report: the input the provider reported for this successful request, the
    /// cached part included.
    ReportedInput,
}

/// The context a request ran with, and what says so. A request that has neither a reported
/// context nor reported input (a failed attempt, or one whose provider reported no usage)
/// has none: a placeholder zero is not a measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageRequestContext {
    pub tokens: u64,
    pub source: UsageContextSource,
}

/// One retained request of the ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageRequestEvent {
    pub request_id: String,
    /// When the request ended, in Unix milliseconds.
    pub at_ms: u64,
    /// The same moment on the ledger's local clock, `YYYY-MM-DD HH:MM:SS`.
    pub local_time: String,
    /// The thread that owns the run, if the ledger knows it (it can be bound after the
    /// request was recorded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub model: String,
    /// The agent role that made the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    pub failed: bool,
    /// Why a failed attempt failed (the ledger's label).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    /// `false` when the provider reported no usage: the token counts are then placeholder
    /// zeros and the cost is unknown.
    pub usage_reported: bool,
    /// The reasoning part of the output, when the provider broke it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    pub duration_ms: u64,
    /// Output tokens over the whole duration, in tenths of a token/s, as
    /// [`RequestTiming::tokens_per_second_x10`] defines it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_per_second_x10: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<UsageRequestContext>,
    /// This request alone, counted as the usage summary counts a request (`requests` is 1):
    /// its tokens, its recorded cost and, in `current`, the same request at the prices in
    /// force when the page was read. The two costs read like the summary's.
    pub usage: UsageTotals,
}

impl UsageRequestEvent {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("request_id", &self.request_id, MAX_NAME_BYTES, false)?;
        check_line("local_time", &self.local_time, 32, false)?;
        check_line("provider", &self.provider, MAX_NAME_BYTES, true)?;
        check_line("model", &self.model, MAX_NAME_BYTES, true)?;
        for (field, value) in [
            ("profile", &self.profile),
            ("role", &self.role),
            ("purpose", &self.purpose),
            ("failure", &self.failure),
            ("finish_reason", &self.finish_reason),
            ("service_tier", &self.service_tier),
        ] {
            if let Some(value) = value {
                check_line(field, value, MAX_NAME_BYTES, true)?;
            }
        }
        Ok(())
    }
}

/// One page of [`GetUsageRequests`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageRequestPage {
    /// Newest first; at most the requested page size.
    pub items: Vec<UsageRequestEvent>,
    /// Present when older requests follow. Opaque: valid only for the same conditions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<PageCursor>,
}

impl UsageRequestPage {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_count("items", self.items.len(), MAX_PAGE_SIZE as usize)?;
        self.items.iter().try_for_each(UsageRequestEvent::validate)
    }
}
