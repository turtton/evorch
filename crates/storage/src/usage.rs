//! Per-request usage ledger records and their daily rollups.
//!
//! The ledger is written by the GUI storage bridge from provider attempt
//! terminal events. Thread and project ownership is attributed separately
//! because the GUI may bind a run to a thread after its requests complete.

/// Default number of days per-request rows are kept before being rolled up.
pub const USAGE_RETENTION_DAYS: u32 = 90;

/// Terminal outcome of one provider attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UsageStatus {
    Ok,
    Failed,
}

impl UsageStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
        }
    }

    pub(crate) fn parse(value: &str) -> Self {
        if value == "failed" {
            Self::Failed
        } else {
            Self::Ok
        }
    }
}

/// One provider attempt, as written to the ledger.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageRequestRecord {
    pub request_id: String,
    /// Wall-clock time of the terminal event in Unix nanoseconds.
    pub at_ns: i64,
    pub provider: String,
    pub profile: Option<String>,
    pub model: String,
    pub run_id: Option<String>,
    pub parent_run_id: Option<String>,
    pub role: Option<String>,
    /// [`event_bus::RequestPurpose`] label, `None` when unknown.
    pub purpose: Option<String>,
    pub status: UsageStatus,
    pub failure: Option<String>,
    pub finish_reason: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// `None` when the provider did not report a reasoning breakdown.
    pub reasoning_tokens: Option<u64>,
    pub ttft_ms: Option<u64>,
    /// The streamed generation observation of the request, `None` when none was observed
    /// and for rows written before it existed. Never inferred from `ttft_ms` or the saved
    /// deltas.
    pub generation: Option<event_bus::GenerationObservation>,
    /// Context the provider reported as occupied when the request ended (not the billed tokens).
    /// `None` when none was reported, and for rows written before it was recorded.
    pub context_tokens: Option<u64>,
    pub duration_ms: u64,
    /// Price at record time. `None` when the model had no known price, or when the
    /// provider reported no usage (`usage_reported == false`).
    pub cost_usd: Option<f64>,
    /// `false` when the provider finished the request without reporting usage. The token
    /// counts are then placeholder zeros, not a measurement: the request's cost is unknown.
    pub usage_reported: bool,
    /// [`event_bus::ServiceTier`] label, `None` for standard processing.
    pub service_tier: Option<String>,
}

/// Thread and project that own a run.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RunAttribution {
    pub run_id: String,
    pub thread_id: String,
    pub project_id: Option<String>,
}

/// A ledger row with the thread and project that own its run, resolved from the canonical run
/// ownership (none when no thread owns the run), not from [`RunAttribution`].
#[derive(Debug, Clone, PartialEq)]
pub struct UsageRequestRow {
    pub record: UsageRequestRecord,
    /// Local calendar day of `record.at_ns`, `YYYY-MM-DD`, matching [`UsageDailyRow::day`].
    pub day: String,
    /// Local wall-clock time of `record.at_ns`, `HH:MM:SS`.
    pub time: String,
    pub thread_id: Option<String>,
    pub project_id: Option<String>,
}

/// One page of the request log, newest first: the retained requests on the inclusive local
/// days `[from_day, to_day]` that every set condition matches, the ones strictly older than
/// `before` (an exclusive keyset on `(at_ns, request_id)`, so a page never depends on how many
/// rows were read before it), at most `limit` of them.
#[derive(Debug, Clone, Default)]
pub struct UsageRequestPageQuery<'a> {
    pub from_day: &'a str,
    pub to_day: &'a str,
    /// The project of the thread that owns the run, resolved as [`UsageRequestRow::project_id`] is.
    pub project_id: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub role: Option<&'a str>,
    pub purpose: Option<&'a str>,
    /// Exactly this run.
    pub run_id: Option<&'a str>,
    /// Any of these runs (the runs of a thread).
    pub run_ids: Option<&'a [String]>,
    pub failed_only: bool,
    /// The last row of the page before: `(at_ns, request_id)`.
    pub before: Option<(i64, &'a str)>,
    pub limit: usize,
}

/// Today's local day and its bounds, on the ledger's clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalClock {
    /// `YYYY-MM-DD`.
    pub today: String,
    /// Local midnight starting today, in Unix nanoseconds.
    pub day_start_ns: i64,
    /// Local midnight ending today, in Unix nanoseconds.
    pub day_end_ns: i64,
}

/// Totals for requests rolled up after the retention window. Unknown
/// dimensions are `None`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageDailyRow {
    /// Local calendar day, `YYYY-MM-DD`.
    pub day: String,
    pub provider: String,
    pub profile: Option<String>,
    pub model: String,
    pub project_id: Option<String>,
    pub role: Option<String>,
    pub purpose: Option<String>,
    pub request_count: u64,
    pub failed_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    /// Sum of the recorded costs. Tokens without one are in `unpriced_*`.
    pub cost_usd: f64,
    pub unpriced_input_tokens: u64,
    pub unpriced_output_tokens: u64,
    pub unpriced_cache_read_tokens: u64,
    pub unpriced_cache_write_tokens: u64,
    /// Requests that reported no usage. Their placeholder zeros are in the token sums.
    pub unreported_count: u64,
    pub ttft_sum_ms: u64,
    pub ttft_count: u64,
    pub duration_sum_ms: u64,
}

/// Internal evidence for one failed provider attempt. No provider/model,
/// conversation, or error message columns are read by this projection.
pub struct FailedAttempt {
    pub request_id: String,
    pub at_ns: i64,
    pub failure: Option<String>,
    pub role: Option<String>,
}
