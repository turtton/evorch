//! Diagnostics namespace (ADR 0045, PR 13): the usage ledger summary and the
//! context a run last saved. Everything here is read-only; no query writes,
//! generates or repairs anything.
//!
//! This module also owns the vocabulary the four read areas of PR 13
//! (`diagnostics`, `memory`, `improvement`, `evaluation`) share, because the
//! shared files of the protocol belong to the integration PRs:
//!
//! * [`ReadOutcome`] is how a *read operation* answers. Every query of these
//!   namespaces that runs as a background operation names a client-chosen
//!   [`OperationId`]. The core answers at once with the operation's
//!   [`OperationView`] and, once it is `Ready`, with the data. Asking again with
//!   the same id and the same request joins the operation (and returns the
//!   data it kept); the same id with another request is a `Conflict`. The
//!   outcome of an operation is also announced as an `<area>_operation_changed` event
//!   of the namespace, so a client that sent the query need not poll.
//! * [`BoundedText`] is how a body is returned: never more than
//!   [`MAX_TEXT_BYTES`] bytes, with the full size and whether it was cut.
//! * [`OperationTarget`] names an operation for `get_<area>_operation`.
//!
//! The operation table is memory only: an operation does not survive a restart
//! of the core (the instance epoch changes) and a read is simply asked again.
//! Setup diagnostics instead return a bounded, connection-scoped local view
//! directly; neither evidence nor selection refs appear in events/receipts.
mod setup;
pub use setup::*;

use crate::{
    handshake::{Capability, WireLimits},
    ids::{OperationId, RunId},
    limits::MAX_NAME_BYTES,
    operation::OperationView,
    queries::PageRequest,
    validation::{ValidationError, check_bytes, check_count, check_line},
    views::Page,
};
use serde::{Deserialize, Serialize};

mod context_preview;
pub use context_preview::*;
mod quota;
pub use quota::*;
mod system_stats;
pub use system_stats::{ByteUsage, MAX_CPU_BASIS_POINTS, SystemStats};
mod usage;
pub use usage::{
    GetLiveUsage, GetRunUsage, GetThreadUsage, GetUsageRequests, LIVE_USAGE_MINUTES, LaneUsage,
    LiveUsage, MAX_QUOTA_WINDOW_USAGES, MAX_USAGE_CHANGED_RUNS, MAX_USAGE_FACETS, QuotaWindowUsage,
    RequestTiming, RootTiming, RunContextObservation, RunUsage, THREAD_USAGE_DAYS, ThreadUsage,
    UsageChange, UsageContextSource, UsageFacets, UsageFilter, UsageModelRef, UsageRequestContext,
    UsageRequestEvent, UsageRequestPage, UsageRequestStatus, UsageValue,
};
mod calendar;
pub use calendar::{day_label, day_number, span_starts};
mod usage_analysis;
pub use usage_analysis::{
    GetUsageAnalysis, LatencyPoint, MAX_ANALYSIS_GROUPS, MAX_ANALYSIS_MATRIX_COLUMNS,
    MAX_ANALYSIS_MATRIX_ROWS, MAX_ANALYSIS_SERIES, MAX_ANALYSIS_SERIES_DAYS, MAX_LATENCY_POINTS,
    TtftQuantiles, UsageAnalysis, UsageDayLatency, UsageGroup, UsageGroupKey, UsageGroups,
    UsageLatency, UsageMatrix, UsageModelDays, UsageModelGroups,
};

pub const COMMAND_OPERATIONS: &[&str] = &[];
pub const QUERY_OPERATIONS: &[&str] = &[
    "get_usage_summary",
    "get_run_context",
    "get_context_message",
    "get_context_preview",
    "get_context_section",
    "get_diagnostics_operation",
    "get_thread_usage",
    "get_run_usage",
    "get_live_usage",
    "list_usage_requests",
    "get_usage_analysis",
    "get_provider_quotas",
    "get_setup_summary",
    "list_setup_failures",
];
pub const EVENT_TYPES: &[&str] = &[
    "diagnostics_operation_changed",
    "usage_changed",
    "provider_quotas_changed",
    "system_stats_changed",
];
/// Tagged choices inside a command's payload that classification names (none).
pub const NESTED_COMMANDS: &[super::NestedOperation] = &[];

/// Longest body one reply carries (see [`BoundedText`]).
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
/// Most days one [`UsageSummary`] lists (the newest).
pub const MAX_USAGE_DAYS: usize = 400;
/// Most models one [`UsageSummary`] lists (the most used).
pub const MAX_USAGE_MODELS: usize = 64;
/// Most tool names one [`RunContextOverview`] lists.
pub const MAX_CONTEXT_TOOLS: usize = 256;
/// Most budget segments of a [`RunContextOverview`].
pub const MAX_CONTEXT_SEGMENTS: usize = 16;
/// Longest [`ContextMessage::summary`], in bytes.
pub const MAX_CONTEXT_SUMMARY_BYTES: usize = 256;
/// Length of a [`RunContextOverview::snapshot_ref`]: a SHA-256 digest in lowercase hex.
pub const CONTEXT_SNAPSHOT_REF_LEN: usize = 64;

no_commands!(DiagnosticsCommand);
no_results!(DiagnosticsResult);

// ---- shared read vocabulary -------------------------------------------------

/// How a read operation answers (see the module documentation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(
        serialize = "T: Serialize",
        deserialize = "T: serde::de::DeserializeOwned"
    )
)]
pub struct ReadOutcome<T> {
    pub operation: OperationView,
    /// Present only while the operation is `Ready`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
}

impl<T> ReadOutcome<T> {
    /// Check the view, that only a ready operation carries data, and the data.
    ///
    /// # Errors
    /// An inconsistent view or data that fails `check`.
    pub fn validate_with(
        &self,
        check: impl FnOnce(&T) -> Result<(), ValidationError>,
    ) -> Result<(), ValidationError> {
        self.operation.validate()?;
        match &self.data {
            Some(_) if self.operation.state != crate::operation::OperationState::Ready => {
                Err(ValidationError::Inconsistent {
                    field: "data",
                    reason: "only a ready operation carries data",
                })
            }
            Some(data) => check(data),
            None => Ok(()),
        }
    }
}

/// An operation, by the id the client chose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationTarget {
    pub operation_id: OperationId,
}

/// Text cut to a bound; the whole is never part of a snapshot or an event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundedText {
    pub text: String,
    /// Size of the whole text in bytes.
    pub total_bytes: u64,
    pub truncated: bool,
}

impl BoundedText {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_bytes("text", &self.text, MAX_TEXT_BYTES, true)?;
        if self.total_bytes < self.text.len() as u64
            || (self.total_bytes > self.text.len() as u64 && !self.truncated)
        {
            return Err(ValidationError::Inconsistent {
                field: "total_bytes",
                reason: "must match the text and the truncated flag",
            });
        }
        Ok(())
    }
}

// ---- usage ------------------------------------------------------------------

/// The period of a usage summary, ending today (the ledger's local day).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageRange {
    Today,
    Last7Days,
    Last30Days,
    ThisMonth,
    Last90Days,
    AllTime,
}

/// What a set of requests used. Costs are the ones recorded with the requests,
/// in millionths of a US dollar; tokens of a request without a recorded price
/// are counted in `unpriced_tokens` and never priced here (see
/// [`CurrentCost`] for the same requests at today's prices).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageTotals {
    pub requests: u64,
    pub failed: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub recorded_cost_micro_usd: u64,
    pub unpriced_tokens: u64,
    /// Requests whose provider reported no usage; their token counts are zero.
    pub unreported_requests: u64,
    /// Sum of the first-token times (ms) of the requests that observed one, and how many
    /// did: the average is `ttft_sum_ms / ttft_count`, and no observation is no average.
    /// A roll-up carries the same pair, so the two parts add up exactly.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ttft_sum_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ttft_count: u64,
    /// Sum of the durations (ms) of the requests. Every request of the ledger has a duration
    /// (a request that ended at once has a very short one), so the average is
    /// `duration_sum_ms / requests`. A roll-up carries the same sum.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub duration_sum_ms: u64,
    /// The same requests priced at today's prices. Only a read that prices them (the usage
    /// summary and the live usage) fills it; every other read leaves it out, never as zeros.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<CurrentCost>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// What the requests of a [`UsageTotals`] cost at the prices in force when the read began,
/// in millionths of a US dollar. Each request is priced as the recorder prices it (its
/// own size selects the tier, its service tier the speed). A request that has no price is
/// unknown, not free; one with prices for only some of its token kinds adds the known part,
/// so the cost is a lower bound.
///
/// A roll-up keeps no request sizes or service tiers, so its days are priced at the
/// standard base prices per token kind. That part is an approximation, and
/// `approx_cost_micro_usd` says how much of the cost is one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurrentCost {
    /// The known cost, approximate part included.
    pub cost_micro_usd: u64,
    /// The part of `cost_micro_usd` that comes from rolled-up days.
    pub approx_cost_micro_usd: u64,
    /// Requests priced from rolled-up days (the approximate ones).
    pub approx_requests: u64,
    /// Tokens of reported requests that have no price at all.
    pub unpriced_tokens: u64,
    /// Requests whose price covers only some of their token kinds.
    pub partial_requests: u64,
    /// Requests that have a known price for at least one of their token kinds (a rolled-up
    /// day counts all its requests). Without one, `cost_micro_usd` is unknown rather than
    /// zero; with one, `unpriced_tokens` / `partial_requests` make it a lower bound.
    pub priced_requests: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageDay {
    /// Local `YYYY-MM-DD`.
    pub day: String,
    pub totals: UsageTotals,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageModel {
    pub provider: String,
    pub model: String,
    pub totals: UsageTotals,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageSummary {
    pub range: UsageRange,
    /// First and last day the summary covers (`YYYY-MM-DD`).
    pub from_day: String,
    pub to_day: String,
    pub totals: UsageTotals,
    /// Oldest first; at most [`MAX_USAGE_DAYS`] (the newest).
    pub days: Vec<UsageDay>,
    pub days_omitted: u32,
    /// Most requests first; at most [`MAX_USAGE_MODELS`].
    pub models: Vec<UsageModel>,
    pub models_omitted: u32,
    /// What the filter can be set to in this period, whatever the filter of the question.
    #[serde(default, skip_serializing_if = "UsageFacets::is_empty")]
    pub facets: UsageFacets,
    /// Requests of rolled-up days that the question's other conditions match but that a
    /// thread filter leaves out, because a rolled-up day keeps no thread. Zero without a
    /// thread filter.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rolled_up_requests_excluded: u64,
    /// Retained requests older than [`THREAD_USAGE_DAYS`] local days that the question's other
    /// conditions match but that a thread filter leaves out (the thread's usage is counted
    /// over that window only). Zero without a thread filter. Not the rolled-up requests,
    /// which are `rolled_up_requests_excluded`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub older_requests_excluded: u64,
}

impl UsageSummary {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.facets.validate()?;
        check_line("from_day", &self.from_day, 16, false)?;
        check_line("to_day", &self.to_day, 16, false)?;
        check_count("days", self.days.len(), MAX_USAGE_DAYS)?;
        check_count("models", self.models.len(), MAX_USAGE_MODELS)?;
        for day in &self.days {
            check_line("day", &day.day, 16, false)?;
        }
        for model in &self.models {
            check_line("provider", &model.provider, MAX_NAME_BYTES, true)?;
            check_line("model", &model.model, MAX_NAME_BYTES, true)?;
        }
        Ok(())
    }
}

// ---- run context ------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextMessageRole {
    System,
    User,
    Assistant,
    ToolResult,
}

/// One saved message, reduced to what a person scans: its role, the first line
/// and an estimate of its tokens. The text itself is not carried.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextMessage {
    pub index: u32,
    pub role: ContextMessageRole,
    pub summary: String,
    pub tokens: u64,
    /// `false` for a message that only holds state replayed to the provider; it
    /// is counted in the budget and has nothing to show.
    pub listed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextSegment {
    pub label: String,
    pub tokens: u64,
}

/// Where the context window of a run comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextWindowSource {
    /// The window the run's last request used, in the execution that is running now.
    Observed,
    /// Resolved now from the current settings: a model override or a value the configuration
    /// gives the model.
    Override,
    /// Resolved now from the current settings: the model catalog or the provider's own limit.
    Catalog,
    /// Resolved now from the current settings: neither of the above, the default window.
    Default,
}

impl ContextWindowSource {
    /// Whether the window was read from the settings now in force rather than observed on the
    /// run: what the run's own requests used earlier is not known to be the same.
    pub const fn resolved_from_settings(self) -> bool {
        !matches!(self, Self::Observed)
    }
}

/// The context window of a run, in tokens, and where it comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextWindow {
    pub tokens: u64,
    pub source: ContextWindowSource,
}

/// When compaction starts, by the settings now in force (not necessarily the ones the run
/// started with).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextCompaction {
    pub enabled: bool,
    /// The share of the window at which it starts, as a whole percent, 1 to 100.
    pub threshold_percent: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunContextOverview {
    pub run: RunId,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// `checkpoint` for a live run, otherwise the terminal phase.
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_model: Option<String>,
    pub updated_at_ms: u64,
    pub tools: Vec<String>,
    pub tools_omitted: u32,
    pub message_count: u32,
    pub compaction_checkpoints: u32,
    /// The saved history's tokens by message role, largest first.
    pub segments: Vec<ContextSegment>,
    /// The run's context window; absent when it cannot be stated without a lookup the core has
    /// not made (the model catalog not loaded yet, or a checkpoint that names no model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<ContextWindow>,
    pub compaction: ContextCompaction,
    /// Names the saved checkpoint this overview and its messages were read from: the digest of
    /// the checkpoint's time and of every message it holds, so it changes whenever a message
    /// the list shows would. A message body is asked for with it ([`GetContextMessage`]); the
    /// core answers `Conflict` when the run has a different checkpoint by then, never the text
    /// of another message.
    pub snapshot_ref: String,
}

/// The body of one saved message, as [`GetContextMessage`] answers: cut to the reply bound, with
/// the checkpoint and the message it is the body of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextMessageBody {
    /// The checkpoint asked for ([`RunContextOverview::snapshot_ref`]).
    pub snapshot_ref: String,
    pub index: u32,
    pub role: ContextMessageRole,
    /// What a person reads of the message: its text, a tool call as `→ name input`, an image as
    /// a note, never an image payload or state that is only replayed to the provider. Masked
    /// of secrets, then cut on a character boundary.
    pub text: BoundedText,
}

impl ContextMessageBody {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_snapshot_ref(&self.snapshot_ref)?;
        self.text.validate()
    }
}

fn check_snapshot_ref(value: &str) -> Result<(), ValidationError> {
    if value.len() != CONTEXT_SNAPSHOT_REF_LEN
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(ValidationError::InvalidChars {
            field: "snapshot_ref",
        });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunContext {
    pub overview: RunContextOverview,
    pub messages: Page<ContextMessage>,
}

impl RunContext {
    pub fn validate(&self) -> Result<(), ValidationError> {
        let overview = &self.overview;
        check_snapshot_ref(&overview.snapshot_ref)?;
        check_line("role", &overview.role, MAX_NAME_BYTES, true)?;
        check_line("phase", &overview.phase, MAX_NAME_BYTES, true)?;
        check_count("tools", overview.tools.len(), MAX_CONTEXT_TOOLS)?;
        check_count("segments", overview.segments.len(), MAX_CONTEXT_SEGMENTS)?;
        if overview.window.is_some_and(|window| window.tokens == 0) {
            return Err(ValidationError::OutOfRange {
                field: "window",
                reason: "a window of zero tokens is not a window",
            });
        }
        if !(1..=100).contains(&overview.compaction.threshold_percent) {
            return Err(ValidationError::OutOfRange {
                field: "threshold_percent",
                reason: "must be 1..=100",
            });
        }
        for tool in &overview.tools {
            check_line("tool", tool, MAX_NAME_BYTES, false)?;
        }
        self.messages.validate_with(|message| {
            check_bytes("summary", &message.summary, MAX_CONTEXT_SUMMARY_BYTES, true)
        })
    }
}

// ---- wire -------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetUsageSummary {
    pub operation_id: OperationId,
    pub range: UsageRange,
    #[serde(default, skip_serializing_if = "UsageFilter::is_empty")]
    pub filter: UsageFilter,
}

/// The body of one message of a run's saved context. Like every read of this namespace it is an
/// operation the client names; the core reads the run's checkpoint again and answers only when
/// it is still the one named by `snapshot_ref`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetContextMessage {
    pub operation_id: OperationId,
    pub run: RunId,
    /// [`RunContextOverview::snapshot_ref`] of the list the message was chosen from.
    pub snapshot_ref: String,
    /// [`ContextMessage::index`] in that list.
    pub index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetRunContext {
    pub operation_id: OperationId,
    pub run: RunId,
    /// Pages of the saved messages. Not part of the request's identity: the
    /// next page of the same operation names the same id with a cursor.
    #[serde(default)]
    pub page: PageRequest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum DiagnosticsQuery {
    ListSetupFailures(SetupFailureScope),
    GetSetupSummary(GetSetupSummary),
    GetUsageSummary(GetUsageSummary),
    GetRunContext(GetRunContext),
    GetContextMessage(GetContextMessage),
    GetContextPreview(GetContextPreview),
    GetContextSection(GetContextSection),
    GetDiagnosticsOperation(OperationTarget),
    GetThreadUsage(GetThreadUsage),
    GetRunUsage(GetRunUsage),
    GetLiveUsage(GetLiveUsage),
    ListUsageRequests(GetUsageRequests),
    GetUsageAnalysis(GetUsageAnalysis),
    GetProviderQuotas(GetProviderQuotas),
}

impl DiagnosticsQuery {
    pub fn required_capability(&self) -> Capability {
        Capability::Queries
    }

    pub fn validate(&self, _limits: &WireLimits) -> Result<(), ValidationError> {
        match self {
            Self::ListSetupFailures(_) | Self::GetSetupSummary(_) => Ok(()),
            Self::GetUsageSummary(query) => query.filter.validate(),
            Self::GetLiveUsage(query) => query.filter.validate(),
            Self::ListUsageRequests(query) => {
                query.filter.validate()?;
                query.page.validate()
            }
            Self::GetUsageAnalysis(query) => query.filter.validate(),
            Self::GetDiagnosticsOperation(_)
            | Self::GetThreadUsage(_)
            | Self::GetRunUsage(_)
            | Self::GetProviderQuotas(_) => Ok(()),
            Self::GetRunContext(query) => query.page.validate(),
            Self::GetContextMessage(query) => check_snapshot_ref(&query.snapshot_ref),
            Self::GetContextPreview(query) => query.spec.validate(),
            Self::GetContextSection(query) => {
                query.spec.validate()?;
                check_snapshot_ref(&query.snapshot_ref)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum DiagnosticsReply {
    SetupFailures(SetupFailureList),
    SetupSummary(SetupSummaryView),
    Usage(Box<ReadOutcome<UsageSummary>>),
    Context(Box<ReadOutcome<RunContext>>),
    ContextMessage(Box<ReadOutcome<ContextMessageBody>>),
    ContextPreview(Box<ReadOutcome<ContextPreview>>),
    ContextSection(Box<ReadOutcome<ContextSectionBody>>),
    Operation(OperationView),
    ThreadUsage(Box<ReadOutcome<ThreadUsage>>),
    RunUsage(Box<ReadOutcome<RunUsage>>),
    LiveUsage(Box<ReadOutcome<LiveUsage>>),
    UsageRequests(Box<ReadOutcome<UsageRequestPage>>),
    UsageAnalysis(Box<ReadOutcome<UsageAnalysis>>),
    ProviderQuotas(ProviderQuotas),
}

impl DiagnosticsReply {
    pub fn validate(&self, _limits: &WireLimits) -> Result<(), ValidationError> {
        match self {
            Self::SetupFailures(list) => list.validate(),
            Self::SetupSummary(summary) => summary.validate(),
            Self::Usage(outcome) => outcome.validate_with(UsageSummary::validate),
            Self::Context(outcome) => outcome.validate_with(RunContext::validate),
            Self::ContextMessage(outcome) => outcome.validate_with(ContextMessageBody::validate),
            Self::ContextPreview(outcome) => outcome.validate_with(ContextPreview::validate),
            Self::ContextSection(outcome) => outcome.validate_with(ContextSectionBody::validate),
            Self::Operation(view) => view.validate(),
            Self::ThreadUsage(outcome) => outcome.validate_with(|_| Ok(())),
            Self::RunUsage(outcome) => outcome.validate_with(RunUsage::validate),
            Self::LiveUsage(outcome) => outcome.validate_with(LiveUsage::validate),
            Self::UsageRequests(outcome) => outcome.validate_with(UsageRequestPage::validate),
            Self::UsageAnalysis(outcome) => outcome.validate_with(UsageAnalysis::validate),
            Self::ProviderQuotas(quotas) => quotas.validate(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum DiagnosticsEvent {
    /// A read operation reached a final state; ask again for its data.
    DiagnosticsOperationChanged { view: OperationView },
    /// Requests were committed to the usage ledger: ask again for the usage
    /// that matters to you. The event carries no value and no delta; it is
    /// sent at most once per interval, however many requests committed.
    UsageChanged { change: UsageChange },
    /// Snapshot changed, including removal: replace the list by querying again.
    ProviderQuotasChanged {},
    /// The core machine's load: one whole reading that replaces the last one.
    /// Only a subscription of scope `all_with_system_stats` receives it, and
    /// the core measures only while such a subscription exists.
    SystemStatsChanged { stats: SystemStats },
}

impl DiagnosticsEvent {
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::DiagnosticsOperationChanged { view } => view.validate(),
            Self::UsageChanged { change } => change.validate(),
            Self::ProviderQuotasChanged {} => Ok(()),
            Self::SystemStatsChanged { stats } => stats.validate(),
        }
    }
}
