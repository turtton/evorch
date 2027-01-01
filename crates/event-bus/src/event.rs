//! イベント型と serde スキーマを定義するモジュールです。
// allow: SIZE_OK - ワイヤスキーマ全体 (全 EventKind バリアントとその網羅的
// 往復テスト) を 1 つの表として保持するため分割不可能。生産コード単体では
// 約367純LOC (+AgentRunStarted + run_id correlation fields + Compaction)。

use serde::{Deserialize, Serialize};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

use crate::cursor_transport::CursorTransportObservation;
use crate::orchestrator::OrchestratorEvent;

/// イベントスキーマのバージョン。
pub const SCHEMA_VERSION: u32 = 1;

/// プロセス全体で共有する単調時計のアンカー。初回参照時に遅延初期化される。
static MONOTONIC_ANCHOR: OnceLock<Instant> = OnceLock::new();

/// イベント発生時刻に関するメタ情報。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventMeta {
    /// このイベントが従うスキーマバージョン。
    pub schema_version: u32,
    /// プロセス内アンカーからの経過時間。同一プロセス内での比較のみ意味を持つ。
    pub monotonic: Duration,
    /// 壁時計による発生時刻。
    pub wall_clock: SystemTime,
}

impl EventMeta {
    /// 両方の時計を現在時刻でスタンプする。
    ///
    /// `monotonic` はプロセス全体で共有される `OnceLock<Instant>` アンカーからの
    /// 経過時間（遅延初期化）であり、同一プロセス内でのみ意味を持つ。
    pub fn now() -> Self {
        let anchor = MONOTONIC_ANCHOR.get_or_init(Instant::now);
        Self {
            schema_version: SCHEMA_VERSION,
            monotonic: anchor.elapsed(),
            wall_clock: SystemTime::now(),
        }
    }
}

/// イベントバス上を流れるイベント。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// 発生時刻のメタ情報。
    pub meta: EventMeta,
    /// イベントの種別とペイロード。
    pub kind: EventKind,
}

impl Event {
    /// 現在時刻のメタ情報をスタンプしたイベントを生成する。
    pub fn new(kind: impl Into<EventKind>) -> Self {
        Self {
            meta: EventMeta::now(),
            kind: kind.into(),
        }
    }
}

impl Event {
    /// The run this event belongs to, for indexing and per-run replay.
    ///
    /// Follows how the transcript attributes an event to a run: the `run_id`
    /// of lifecycle, message, tool, provider, ledger, compaction and
    /// diagnostic events, the requesting run of a user question, the session
    /// of a fallback (which names the run), and the recipient of an agent
    /// message. Events with no single owning run — approvals and denials
    /// (attributed through their call ID), faults and usage events — have none. Task progress and checkpoints
    /// belong to the reporting run, and a thread goal to its root run.
    #[must_use]
    pub fn primary_run_id(&self) -> Option<&str> {
        self.kind.primary_run_id()
    }
}

impl EventKind {
    /// The inner `kind` tag of the category's own tagged enum, as written in the
    /// serialized payload, or `""` for categories without one (diagnostic events). Complements the category name stored as the event's
    /// `kind` column.
    #[must_use]
    pub const fn subkind_name(&self) -> &'static str {
        match self {
            Self::Lifecycle(event) => match event {
                LifecycleEvent::RunProgress { .. } => "RunProgress",
                LifecycleEvent::Started { .. } => "Started",
                LifecycleEvent::Delegated { .. } => "Delegated",
                LifecycleEvent::BackgroundTaskStarted { .. } => "BackgroundTaskStarted",
                LifecycleEvent::BackgroundTaskCompleted { .. } => "BackgroundTaskCompleted",
                LifecycleEvent::BackgroundTaskCancelled { .. } => "BackgroundTaskCancelled",
                LifecycleEvent::AgentRunStarted { .. } => "AgentRunStarted",
                LifecycleEvent::TaskPromptPublished { .. } => "TaskPromptPublished",
                LifecycleEvent::AgentRunStateChanged { .. } => "AgentRunStateChanged",
                LifecycleEvent::TurnCompleted { .. } => "TurnCompleted",
                LifecycleEvent::Completed { .. } => "Completed",
                LifecycleEvent::Failed { .. } => "Failed",
                LifecycleEvent::RoutingDecision { .. } => "RoutingDecision",
                LifecycleEvent::EscalationRequested { .. } => "EscalationRequested",
                LifecycleEvent::EscalationProposed { .. } => "EscalationProposed",
                LifecycleEvent::AgentRunRestored { .. } => "AgentRunRestored",
                LifecycleEvent::RootWakeRequested { .. } => "RootWakeRequested",
                LifecycleEvent::AutoContinuationPaused { .. } => "AutoContinuationPaused",
                LifecycleEvent::HostInputDelivered { .. } => "HostInputDelivered",
                LifecycleEvent::HostInputDropped { .. } => "HostInputDropped",
                LifecycleEvent::HostInputUnknown { .. } => "HostInputUnknown",
                LifecycleEvent::HarnessNoticeDelivered { .. } => "HarnessNoticeDelivered",
            },
            Self::Message(event) => match event {
                MessageEvent::InputPresented { .. } => "InputPresented",
                MessageEvent::MessageCompleted { .. } => "MessageCompleted",
                MessageEvent::ReasoningCompleted { .. } => "ReasoningCompleted",
                MessageEvent::MessagePart { .. } => "MessagePart",
                MessageEvent::FinalResultPublished { .. } => "FinalResultPublished",
                MessageEvent::MessageDelta { .. } => "MessageDelta",
                MessageEvent::ReasoningDelta { .. } => "ReasoningDelta",
                MessageEvent::ToolCallDelta { .. } => "ToolCallDelta",
                MessageEvent::StreamRetried { .. } => "StreamRetried",
            },
            Self::Tool(event) => match event {
                ToolEvent::UserQuestionUpdated { .. } => "UserQuestionUpdated",
                ToolEvent::ArtifactsPresented { .. } => "ArtifactsPresented",
                ToolEvent::ToolStarted { .. } => "ToolStarted",
                ToolEvent::ToolCompleted { .. } => "ToolCompleted",
                ToolEvent::ShellJobOutput { .. } => "ShellJobOutput",
                ToolEvent::ApprovalRequested { .. } => "ApprovalRequested",
                ToolEvent::ApprovalResolved { .. } => "ApprovalResolved",
                ToolEvent::ExecutionDenied { .. } => "ExecutionDenied",
            },
            Self::Usage(event) => match event {
                UsageEvent::Usage { .. } => "Usage",
                UsageEvent::CacheStats { .. } => "CacheStats",
            },
            Self::Provider(event) => match event {
                ProviderEvent::ProviderFallback { .. } => "ProviderFallback",
                ProviderEvent::RequestStarted { .. } => "RequestStarted",
                ProviderEvent::FirstTokenObserved { .. } => "FirstTokenObserved",
                ProviderEvent::RequestCompleted { .. } => "RequestCompleted",
                ProviderEvent::CacheReuseObserved { .. } => "CacheReuseObserved",
                ProviderEvent::RequestFailed { .. } => "RequestFailed",
                ProviderEvent::CooldownStarted { .. } => "CooldownStarted",
                ProviderEvent::FallbackTriggered { .. } => "FallbackTriggered",
            },
            Self::Fault(event) => match event {
                FaultEvent::SubscriberLagged { .. } => "SubscriberLagged",
                FaultEvent::SkillDiagnostic { .. } => "SkillDiagnostic",
            },
            Self::AgentMessage(event) => match event {
                AgentMessageEvent::Delivered { .. } => "Delivered",
            },
            Self::Compaction(event) => match event {
                CompactionEvent::Compacted { .. } => "Compacted",
                CompactionEvent::Progress { .. } => "Progress",
                CompactionEvent::Aborted { .. } => "Aborted",
            },
            Self::Orchestrator(event) => match event {
                OrchestratorEvent::ThreadGoalUpdated { .. } => "ThreadGoalUpdated",
                OrchestratorEvent::TaskProgressed { .. } => "TaskProgressed",
                OrchestratorEvent::TaskCheckpoint { .. } => "TaskCheckpoint",
            },
            Self::Ledger(event) => match event {
                LedgerEvent::RunLedgerAppended { .. } => "RunLedgerAppended",
                LedgerEvent::LaneCreated { .. } => "LaneCreated",
                LedgerEvent::LaneReportAppended { .. } => "LaneReportAppended",
                LedgerEvent::LaneManagementChanged { .. } => "LaneManagementChanged",
                LedgerEvent::LaneBriefRevised { .. } => "LaneBriefRevised",
            },
            Self::PullRequest(event) => event.subkind_name(),
            Self::ConversationPlan(event) => event.subkind_name(),
            Self::ReminderChanged { .. } => "ReminderChanged",
            Self::Diagnostic(_) => "",
        }
    }

    /// See [`Event::primary_run_id`].
    #[must_use]
    pub fn primary_run_id(&self) -> Option<&str> {
        match self {
            Self::Lifecycle(event) => match event {
                LifecycleEvent::RunProgress { run_id, .. }
                | LifecycleEvent::AgentRunStarted { run_id, .. }
                | LifecycleEvent::TaskPromptPublished { run_id, .. }
                | LifecycleEvent::AgentRunStateChanged { run_id, .. }
                | LifecycleEvent::TurnCompleted { run_id, .. }
                | LifecycleEvent::EscalationProposed { run_id, .. }
                | LifecycleEvent::AgentRunRestored { run_id, .. }
                | LifecycleEvent::RootWakeRequested { run_id }
                | LifecycleEvent::AutoContinuationPaused { run_id, .. }
                | LifecycleEvent::HostInputDelivered { run_id, .. }
                | LifecycleEvent::HostInputDropped { run_id, .. }
                | LifecycleEvent::HostInputUnknown { run_id, .. }
                | LifecycleEvent::HarnessNoticeDelivered { run_id, .. } => Some(run_id),
                LifecycleEvent::Started { .. }
                | LifecycleEvent::Delegated { .. }
                | LifecycleEvent::BackgroundTaskStarted { .. }
                | LifecycleEvent::BackgroundTaskCompleted { .. }
                | LifecycleEvent::BackgroundTaskCancelled { .. }
                | LifecycleEvent::Completed { .. }
                | LifecycleEvent::Failed { .. }
                | LifecycleEvent::RoutingDecision { .. }
                | LifecycleEvent::EscalationRequested { .. } => None,
            },
            Self::Message(event) => match event {
                MessageEvent::InputPresented { run_id, .. }
                | MessageEvent::MessageCompleted { run_id, .. }
                | MessageEvent::ReasoningCompleted { run_id, .. }
                | MessageEvent::MessagePart { run_id, .. }
                | MessageEvent::FinalResultPublished { run_id, .. } => Some(run_id),
                MessageEvent::MessageDelta { run_id, .. }
                | MessageEvent::ReasoningDelta { run_id, .. }
                | MessageEvent::ToolCallDelta { run_id, .. }
                | MessageEvent::StreamRetried { run_id } => run_id.as_deref(),
            },
            Self::Tool(event) => match event {
                ToolEvent::UserQuestionUpdated { question } => Some(&question.run_id),
                ToolEvent::ArtifactsPresented { run_id, .. } => Some(run_id),
                ToolEvent::ToolStarted { run_id, .. }
                | ToolEvent::ToolCompleted { run_id, .. }
                | ToolEvent::ShellJobOutput { run_id, .. } => run_id.as_deref(),
                ToolEvent::ApprovalRequested { .. }
                | ToolEvent::ApprovalResolved { .. }
                | ToolEvent::ExecutionDenied { .. } => None,
            },
            Self::Provider(event) => match event {
                ProviderEvent::RequestStarted { run_id, .. }
                | ProviderEvent::FirstTokenObserved { run_id, .. }
                | ProviderEvent::RequestCompleted { run_id, .. }
                | ProviderEvent::CacheReuseObserved { run_id, .. }
                | ProviderEvent::RequestFailed { run_id, .. }
                | ProviderEvent::CooldownStarted { run_id, .. } => run_id.as_deref(),
                // The fallback is recorded under the run that was routed.
                ProviderEvent::FallbackTriggered { session_id, .. } => Some(session_id),
                ProviderEvent::ProviderFallback { .. } => None,
            },
            Self::Compaction(
                CompactionEvent::Compacted { run_id, .. }
                | CompactionEvent::Progress { run_id, .. }
                | CompactionEvent::Aborted { run_id, .. },
            )
            | Self::Ledger(LedgerEvent::RunLedgerAppended { run_id, .. }) => Some(run_id),
            Self::Ledger(LedgerEvent::LaneCreated { origin_run_id, .. }) => Some(origin_run_id),
            Self::Ledger(
                LedgerEvent::LaneReportAppended { run_id, .. }
                | LedgerEvent::LaneManagementChanged { run_id, .. }
                | LedgerEvent::LaneBriefRevised { run_id, .. },
            ) => run_id.as_deref(),
            Self::Diagnostic(event) => event.run_id.as_deref(),
            Self::AgentMessage(AgentMessageEvent::Delivered { message, .. }) => {
                Some(&message.recipient_run_id)
            }
            // Task events name the run that reported them, and a goal snapshot
            // its conversation root.
            Self::Orchestrator(event) => match event {
                OrchestratorEvent::TaskProgressed { run_id, .. }
                | OrchestratorEvent::TaskCheckpoint { run_id, .. } => Some(run_id),
                OrchestratorEvent::ThreadGoalUpdated { snapshot } => Some(&snapshot.root_run_id),
            },
            Self::Usage(_)
            | Self::Fault(_)
            | Self::PullRequest(_)
            | Self::ConversationPlan(_)
            | Self::ReminderChanged { .. } => None,
        }
    }
}

/// イベントの大分類。隣接タグ形式（`kind` / `payload` キー）でシリアライズされる。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload")]
pub enum EventKind {
    /// ライフサイクル関連のイベント。
    Lifecycle(LifecycleEvent),
    /// メッセージストリーム関連のイベント。
    Message(MessageEvent),
    /// ツール実行関連のイベント。
    Tool(ToolEvent),
    /// トークン使用量関連のイベント。
    Usage(UsageEvent),
    /// プロバイダ切替関連のイベント。
    Provider(ProviderEvent),
    /// 障害関連のイベント。
    Fault(FaultEvent),
    /// エージェント間メッセージ関連のイベント。
    AgentMessage(AgentMessageEvent),
    /// コンテキスト圧縮関連のイベント。
    Compaction(CompactionEvent),
    /// オーケストレーションループ関連のイベント。
    Orchestrator(OrchestratorEvent),
    /// Structured diagnostics persisted in the event ledger.
    Diagnostic(DiagnosticEvent),
    /// run 台帳への追記イベント。
    Ledger(LedgerEvent),
    /// A change to the pull request a thread tracks (ADR 0043). Thread-scoped: it has no run.
    PullRequest(crate::PullRequestEvent),
    /// A revision of a conversation's plan. Thread-scoped: it has no run. Stored only by the
    /// transaction that changed the plan projection, never by the event recorder.
    ConversationPlan(crate::ConversationPlanEvent),
    /// Post-commit read invalidation; the reservation itself is the durable record.
    ReminderChanged {
        thread_id: String,
        reminder_id: String,
        revision: u64,
    },
}

/// run 台帳に関するイベント。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload")]
pub enum LedgerEvent {
    /// run 台帳に記録を追記した。
    RunLedgerAppended {
        /// 追記先の run ID。
        run_id: String,
        /// run 内の記録の連番。
        seq: u64,
        /// 追記した記録の本文。
        body: String,
    },
    /// A lane was created in the lane ledger (ADR 0044 §15). Published only after
    /// the creation committed; an idempotent replay of the same request publishes
    /// nothing.
    LaneCreated {
        lane_id: String,
        thread_id: String,
        /// The lead run that opened the lane; the event is fenced by it.
        origin_run_id: String,
        origin_thread_id: String,
        lead_thread_id: Option<String>,
        policy: crate::lane::LanePolicy,
        management_revision: u64,
    },
    /// A report was appended to a lane (ADR 0044 §6). The report itself is read
    /// from the ledger; the event only names it.
    LaneReportAppended {
        lane_id: String,
        thread_id: String,
        /// The run that produced the report, when a run did; the event is fenced
        /// by it. `None` for a harness report.
        run_id: Option<String>,
        report_seq: u64,
        status: crate::lane::LaneStatus,
        needs_human: bool,
    },
    /// The lead relation or the policy of a lane changed (ADR 0044 §15). Detach is
    /// a change to `policy = detached`; the origin never changes.
    LaneManagementChanged {
        lane_id: String,
        thread_id: String,
        /// The run that requested the change, when a run did; the event is fenced
        /// by it.
        run_id: Option<String>,
        lead_thread_id: Option<String>,
        policy: crate::lane::LanePolicy,
        management_revision: u64,
    },
    /// The brief of a lane was revised (ADR 0044 §5).
    LaneBriefRevised {
        lane_id: String,
        thread_id: String,
        /// The run that requested the revision, when a run did; the event is
        /// fenced by it.
        run_id: Option<String>,
        brief_revision: u64,
    },
}

impl From<LedgerEvent> for EventKind {
    fn from(event: LedgerEvent) -> Self {
        Self::Ledger(event)
    }
}

/// Severity shared by diagnostic producers and transcript consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Info,
    Warning,
    Error,
}

impl DiagnosticSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// A diagnostic occurrence; correlation identifiers may be unavailable at startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticEvent {
    pub source: String,
    pub severity: DiagnosticSeverity,
    pub code: String,
    pub detail: String,
    pub run_id: Option<String>,
    pub thread_id: Option<String>,
    #[serde(default)]
    pub call_id: Option<String>,
}

impl DiagnosticEvent {
    /// Whether this is a sandbox escalation review audit record: a decision or
    /// the manifest of what the review was given. Audit records are always
    /// persisted, and are kept longer than ordinary diagnostics (90 days).
    #[must_use]
    pub fn is_escalation_audit(&self) -> bool {
        self.source == "sandbox"
            && (self.code == diagnostic_codes::ESCALATION_REVIEW
                || self.code == diagnostic_codes::ESCALATION_REVIEW_MANIFEST)
    }

    /// Whether this is the delivery record of a user input's images (see
    /// [`diagnostic_codes::PROVIDER_USER_IMAGE_DELIVERY`]). The record is the only durable trace
    /// of what the backend did to an image the user sent, so the default `warnings` policy
    /// keeps it even when nothing was changed (its severity stays `Info`). An explicit `off`
    /// still drops it.
    #[must_use]
    pub fn is_user_image_delivery(&self) -> bool {
        self.code == diagnostic_codes::PROVIDER_USER_IMAGE_DELIVERY
    }
}

/// A `DiagnosticEvent::detail` line starting with this names the fault site (for
/// example a panic location). Consumers that group occurrences keep sites apart.
pub const DIAGNOSTIC_SITE_PREFIX: &str = "site=";

/// `ESCALATION_REVIEW` verdict recorded when `sandbox.escalation_approval = "yolo"`
/// approved a request with neither automatic review nor a user prompt. It is
/// distinct from the plain `approved` verdict of a reviewed approval.
pub const ESCALATION_VERDICT_YOLO: &str = "approved without review (yolo mode)";
/// Diagnostic of a shell start that asked for no escalation but runs unsandboxed.
pub const ESCALATION_VERDICT_YOLO_UNSANDBOXED: &str =
    "allowed to start without sandbox or review (yolo mode)";

/// `ESCALATION_REVIEW` verdict recorded when the `auto` gate let a `gh` write to a
/// repository the account owns run without asking the reviewing model (ADR 0033).
pub const ESCALATION_VERDICT_OWNED_REPO: &str = "approved without model review (owned repository)";

/// Stable diagnostic codes shared by execution producers and consumers.
///
/// Every `DiagnosticEvent` producer names its code through these constants, and
/// [`ALL`](diagnostic_codes::ALL) lists them so consumers that classify codes
/// (self-improvement) must make an explicit decision for each new one.
pub mod diagnostic_codes {
    pub const BUDGET_WARNING: &str = "BudgetWarning";
    /// Execution stopped because its budget was exhausted.
    pub const BUDGET_EXHAUSTED: &str = "BudgetExhausted";
    /// Execution stopped making progress.
    pub const NO_PROGRESS: &str = "NoProgress";
    pub const IDENTICAL_TOOL_CALLS: &str = "IdenticalToolCalls";
    /// A parent repeatedly cancelled background children in the turn right after
    /// delegating them, i.e. it retracted its own delegation target choice.
    pub const DELEGATION_RETRACTED: &str = "DelegationRetracted";
    /// No verified provider is available for execution.
    pub const PROVIDER_UNAVAILABLE: &str = "ProviderUnavailable";
    /// The Claude Agent SDK backend continued a run's session across a boundary (a restart that
    /// changed the tool catalog): which boundary, and what changed. Record-only; the run goes on.
    pub const PROVIDER_SESSION_BOUNDARY: &str = "ProviderSessionBoundary";
    /// The Claude Agent SDK backend cannot confirm that the old session of a run stopped (no record
    /// of its last launch, or its processes still run or cannot be observed), so no new session is
    /// started for it.
    pub const PROVIDER_STOP_UNCONFIRMED: &str = "ProviderStopUnconfirmed";
    /// A provider sent a model on wire settings other than requested: the role's
    /// reasoning effort was not applied, or the model's route was guessed because
    /// the account catalog did not provide it.
    pub const PROVIDER_MODEL_ROUTE: &str = "ProviderModelRoute";
    /// Record-only observation of a Cursor tool-call anomaly (an MCP name evorch did not
    /// advertise, a native exec that was refused, a tool-call notice without an exec request,
    /// or a serialized call in the text). Nothing is run, retried or changed because of it.
    pub const CURSOR_TOOL_OBSERVATION: &str = "CursorToolObservation";
    /// Catalog lookup evidence. Failures are warnings; successful fetches are info (not persisted under the default warnings policy).
    pub const PROVIDER_CATALOG_FETCH: &str = "ProviderCatalogFetch";
    /// A provider profile field is read but has no effect. The profile still works.
    pub const PROVIDER_CONFIG_IGNORED: &str = "ProviderConfigIgnored";
    /// A provider completed a response without reporting token usage. No usage was
    /// recorded for it; context size falls back to the serialized estimate.
    pub const PROVIDER_USAGE_MISSING: &str = "ProviderUsageMissing";
    /// What became of the images of a user input a provider handed to its backend: per image,
    /// the MIME type and bytes the host sent and the ones the backend recorded. Warning when
    /// the backend changed an image (re-encoded it) or the two sides did not agree, info when
    /// every image arrived as sent. The detail names positions, MIME types and sizes, never
    /// image data or paths.
    pub const PROVIDER_USER_IMAGE_DELIVERY: &str = "ProviderUserImageDelivery";
    /// The Claude Agent SDK backend held (Warning, `outcome=held`) or ended the run on
    /// (`outcome=refused`) a tool batch entirely outside the host catalog that the CLI itself
    /// rejected. Record-only: the detail carries a closed vocabulary (outcome, reason codes,
    /// origin, position, call classes) and sanitised tool names, never inputs, call IDs or
    /// conversation text, and it is never put into model input.
    pub const PROVIDER_TOOL_OUTSIDE_CATALOG: &str = "ProviderToolOutsideCatalog";
    /// The user's guidance for the `auto` review (`sandbox.auto_review_prompt`) was not put in
    /// effect. Warning; the detail names the reason and the paths, never the guidance text.
    pub const AUTO_REVIEW_PROMPT_NOT_APPLIED: &str = "AutoReviewPromptNotApplied";
    /// Unchanged wire prefix but reduced provider cache retention.
    pub const CACHE_REGRESSION: &str = "CacheRegression";
    /// A streamed tool call's arguments were not valid JSON; the call was not run.
    pub const TOOL_ARGUMENTS_MALFORMED: &str = "ToolArgumentsMalformed";
    /// An attempted context compaction failed (provider call, summary, or limits).
    pub const COMPACTION_FAILED: &str = "CompactionFailed";
    /// A compaction found no safe message range to replace, so nothing was cut. It
    /// consumes no attempt budget; automatic occurrences are reported once until a
    /// compaction commits.
    pub const COMPACTION_NOTHING_TO_COMPACT: &str = "CompactionNothingToCompact";
    /// A request could not be brought below the model window, so the run stopped
    /// before sending it. The detail carries the same text as the run's terminal reason.
    pub const CONTEXT_PREFLIGHT_EXHAUSTED: &str = "ContextPreflightExhausted";
    /// Post-run lesson extraction or review failed.
    pub const LEARNING_PIPELINE_FAILED: &str = "LearningPipelineFailed";
    /// A restoration checkpoint was persisted.
    pub const CONTEXT_CHECKPOINT_SAVED: &str = "ContextCheckpointSaved";
    /// A restoration checkpoint could not be persisted.
    pub const CONTEXT_SNAPSHOT_FAILED: &str = "ContextSnapshotFailed";
    /// Host input delivery receipts could not be settled; they stay accepted
    /// and the host shows them as of unknown delivery.
    pub const HOST_INPUT_RECEIPT_FAILED: &str = "HostInputReceiptFailed";
    /// A deferred user Continue was revoked or could not be scheduled.
    pub const CHAT_RESUME_FAILED: &str = "chat_resume_failed";
    /// Direct -> orchestrator ownership or question transfer failed.
    pub const ESCALATION_HANDOFF_FAILED: &str = "EscalationHandoffFailed";
    /// The orchestrator run for an escalation handoff was not admitted.
    pub const ESCALATION_ADMISSION_FAILED: &str = "EscalationAdmissionFailed";
    /// A panic recorded by the crash spool, surfaced on the next start.
    pub const CRASH_RECOVERED: &str = "CrashRecovered";
    /// An agent run's task panicked; the runtime moved the run to Error.
    pub const AGENT_RUN_PANICKED: &str = "AgentRunPanicked";
    /// Storage stopped accepting events (writer gone or a hard size limit hit).
    /// Spooled rather than emitted, since storage cannot record it.
    pub const STORAGE_WRITER_HALTED: &str = "StorageWriterHalted";
    /// Sandbox escalation review decisions.
    pub const ESCALATION_REVIEW: &str = "escalation_review";
    /// What one sandbox escalation review was given: hashes and IDs of its inputs,
    /// never their text. Retained like the decisions themselves (90 days).
    pub const ESCALATION_REVIEW_MANIFEST: &str = "escalation_review_manifest";
    /// Tool call access decisions.
    pub const TOOL_CALL_ACCESS: &str = "tool_call_access";
    /// MCP scope policy denials.
    pub const SCOPE_DENIED: &str = "scope_denied";
    /// LSP diagnostics about user code.
    pub const PUBLISH_DIAGNOSTICS: &str = "publish_diagnostics";
    /// MCP tool result errors.
    pub const TOOL_RESULT: &str = "tool_result";
    pub const BROWSER_SESSION: &str = "browser.session";
    pub const BROWSER_STOPPED: &str = "browser.stopped";
    pub const BROWSER_ERROR: &str = "browser.error";
    pub const BROWSER_CLOSE_ERROR: &str = "browser.close_error";
    pub const BROWSER_ACTION: &str = "browser.action";
    pub const BROWSER_ACTION_ERROR: &str = "browser.action_error";
    pub const BROWSER_DOM_DIFF: &str = "browser.dom_diff";
    pub const BROWSER_SCREENSHOT: &str = "browser.screenshot";
    /// A background evaluation an Evaluator started has ended (ADR 0036).
    pub const EVALUATION_FINISHED: &str = "EvaluationFinished";

    /// A saved child Orchestrator run was refused at restore (ADR 0044 §2/§17).
    /// The original snapshot is kept untouched as evidence.
    pub const NESTED_ORCHESTRATOR_REJECTED: &str = "NestedOrchestratorRejected";

    /// Restore skips an override whose fixed builtin disappeared, keeping the snapshot intact.
    pub const SAVED_TOOL_DESCRIPTION_TARGET_REMOVED: &str = "SAVED_TOOL_DESCRIPTION_TARGET_REMOVED";

    /// Plan interruption reconciliation could not be confirmed; the run outcome is unchanged.
    pub const CONVERSATION_PLAN_RECONCILE_FAILED: &str = "conversation_plan_reconcile_failed";

    /// A delegated run could not be linked to a plan leaf, or its leaf could not follow it; the
    /// run itself is unaffected and the leaf (if any) is left as it was.
    pub const CONVERSATION_PLAN_LINK_FAILED: &str = "conversation_plan_link_failed";

    /// Cold startup left one or more graphs or runs for operator review.
    pub const RESTART_COLD_NEEDS_ATTENTION: &str = "restart.cold_needs_attention";

    /// The saved reasoning settings of a restored run (its pinned effort and thinking controls)
    /// cannot be read: the run keeps going, but an explicit effort is refused until it is
    /// changed. The detail names the run and the kind of damage, never a value.
    pub const REASONING_PIN_UNREADABLE: &str = "ReasoningPinUnreadable";

    /// A restored run's marker of a delegation target it is not offered holds a value that no
    /// build writes: the run keeps going and the target stays not offered.
    pub const SAVED_IMAGE_TARGET_MARKER_UNREADABLE: &str = "SAVED_IMAGE_TARGET_MARKER_UNREADABLE";

    /// A restore of a run with interrupted cloud tool calls found recovery state it cannot
    /// vouch for (ADR 0056 §10): a person should check it. The restore goes on. The detail is
    /// fixed vocabulary naming the findings, never model text.
    pub const CLOUD_RECOVERY_ATTENTION: &str = "CloudRecoveryAttention";

    /// A committed lane stall observation changed; re-query the ledger.
    pub const LANE_STALL_CHANGED: &str = "lane_stall_changed";
    /// A nudge input receipt committed; re-query the lane state.
    pub const LANE_NUDGE_ACCEPTED: &str = "lane_nudge_accepted";
    /// A real user input reached a lane (or an answer or intervention was delivered to
    /// it): its current close may have been cleared; re-query the lane.
    pub const LANE_INPUT_ACCEPTED: &str = "lane_input_accepted";
    /// A lane's close was newly recorded (by its lead or by a person); re-query the lane.
    /// A close appends no ledger event, so this is the signal a lane view reads again on.
    pub const LANE_CLOSED: &str = "lane_closed";

    /// A lead's `lane_open` was refused because its uncollected-lane cohort reached
    /// the creation threshold. Only further model-authored lane creation is
    /// suppressed: existing lanes, collection and answers keep working, and no
    /// run is stopped. Emitted once per cohort, with the lead's thread and run.
    pub const LANE_UNCOLLECTED_CREATION_SUPPRESSED: &str = "LaneUncollectedCreationSuppressed";
    /// The same stored restore target failed to restore the configured number of
    /// times, so automatic restore retries for that recovery episode stopped.
    /// Emitted once when the episode becomes suppressed; an explicit resume or a
    /// repaired target starts a new evaluation.
    pub const LANE_RESTORE_RETRY_SUPPRESSED: &str = "LaneRestoreRetrySuppressed";
    /// Emitted once when a delivery wake of a lane root is refused because an activated
    /// recovery claim names its current execution: only a human's Resume of the lane chat
    /// continues it. The detail names the run, the reason and the operation.
    pub const LANE_ACTIVATED_CLAIM_NEEDS_RESUME: &str = "LaneActivatedClaimRequiresChatResume";
    /// A delivery attempt to one destination thread ended in a NACK that comes from a
    /// storage or descriptor-decode failure. The detail names the destination and a fixed
    /// cause (`storage_failed` or `descriptor_decode`); nothing else.
    pub const LANE_DELIVERY_ATTEMPT_FAILED: &str = "LaneDeliveryAttemptFailed";
    /// The destination thread's delivery attempts failed three times in a row, so the
    /// thread is now reported as stalled. Emitted once per stall, when the count is reached.
    pub const LANE_DELIVERY_STALLED: &str = "LaneDeliveryStalled";
    /// A stalled destination recovered or has nothing left to deliver; the stall report ends.
    pub const LANE_DELIVERY_STALL_CLEARED: &str = "LaneDeliveryStallCleared";

    /// A final Reviewer was resolved from `review_models` whose route is also in the
    /// delegated Worker's effective chain. The configuration is used as written; this is
    /// only a record that the review may not be independent.
    pub const REVIEW_ROUTE_OVERLAP: &str = "ReviewRouteOverlap";

    /// The workbench projection left stored rows out of the GUI models because their values
    /// did not decode; everything it could read is shown. The detail names only the kind of
    /// row and how many (`kind=<kind> count=<n>`): never a value, an identifier or an error.
    /// Emitted when a kind first appears, grows or moves to another thread, not on every
    /// refresh that meets the same rows again.
    pub const WORKBENCH_MODEL_ROW_SKIPPED: &str = "WorkbenchModelRowSkipped";

    /// Every code above.
    pub const ALL: &[&str] = &[
        WORKBENCH_MODEL_ROW_SKIPPED,
        REVIEW_ROUTE_OVERLAP,
        LANE_STALL_CHANGED,
        LANE_NUDGE_ACCEPTED,
        LANE_INPUT_ACCEPTED,
        LANE_CLOSED,
        LANE_UNCOLLECTED_CREATION_SUPPRESSED,
        LANE_RESTORE_RETRY_SUPPRESSED,
        LANE_ACTIVATED_CLAIM_NEEDS_RESUME,
        LANE_DELIVERY_ATTEMPT_FAILED,
        LANE_DELIVERY_STALLED,
        LANE_DELIVERY_STALL_CLEARED,
        BUDGET_WARNING,
        BUDGET_EXHAUSTED,
        NO_PROGRESS,
        IDENTICAL_TOOL_CALLS,
        DELEGATION_RETRACTED,
        PROVIDER_UNAVAILABLE,
        PROVIDER_SESSION_BOUNDARY,
        PROVIDER_STOP_UNCONFIRMED,
        PROVIDER_MODEL_ROUTE,
        CURSOR_TOOL_OBSERVATION,
        PROVIDER_CATALOG_FETCH,
        PROVIDER_CONFIG_IGNORED,
        PROVIDER_USAGE_MISSING,
        PROVIDER_USER_IMAGE_DELIVERY,
        PROVIDER_TOOL_OUTSIDE_CATALOG,
        AUTO_REVIEW_PROMPT_NOT_APPLIED,
        CACHE_REGRESSION,
        TOOL_ARGUMENTS_MALFORMED,
        COMPACTION_FAILED,
        COMPACTION_NOTHING_TO_COMPACT,
        CONTEXT_PREFLIGHT_EXHAUSTED,
        LEARNING_PIPELINE_FAILED,
        CONTEXT_CHECKPOINT_SAVED,
        CONTEXT_SNAPSHOT_FAILED,
        HOST_INPUT_RECEIPT_FAILED,
        CHAT_RESUME_FAILED,
        ESCALATION_HANDOFF_FAILED,
        ESCALATION_ADMISSION_FAILED,
        CRASH_RECOVERED,
        AGENT_RUN_PANICKED,
        STORAGE_WRITER_HALTED,
        ESCALATION_REVIEW,
        ESCALATION_REVIEW_MANIFEST,
        TOOL_CALL_ACCESS,
        SCOPE_DENIED,
        PUBLISH_DIAGNOSTICS,
        TOOL_RESULT,
        BROWSER_SESSION,
        BROWSER_STOPPED,
        BROWSER_ERROR,
        BROWSER_CLOSE_ERROR,
        BROWSER_ACTION,
        BROWSER_ACTION_ERROR,
        BROWSER_DOM_DIFF,
        BROWSER_SCREENSHOT,
        EVALUATION_FINISHED,
        NESTED_ORCHESTRATOR_REJECTED,
        SAVED_TOOL_DESCRIPTION_TARGET_REMOVED,
        CONVERSATION_PLAN_RECONCILE_FAILED,
        CONVERSATION_PLAN_LINK_FAILED,
        RESTART_COLD_NEEDS_ATTENTION,
        REASONING_PIN_UNREADABLE,
        SAVED_IMAGE_TARGET_MARKER_UNREADABLE,
        CLOUD_RECOVERY_ATTENTION,
    ];
}

impl From<DiagnosticEvent> for EventKind {
    fn from(event: DiagnosticEvent) -> Self {
        Self::Diagnostic(event)
    }
}

impl From<LifecycleEvent> for EventKind {
    fn from(event: LifecycleEvent) -> Self {
        Self::Lifecycle(event)
    }
}

impl From<MessageEvent> for EventKind {
    fn from(event: MessageEvent) -> Self {
        Self::Message(event)
    }
}

impl From<ToolEvent> for EventKind {
    fn from(event: ToolEvent) -> Self {
        Self::Tool(event)
    }
}

impl From<UsageEvent> for EventKind {
    fn from(event: UsageEvent) -> Self {
        Self::Usage(event)
    }
}

impl From<ProviderEvent> for EventKind {
    fn from(event: ProviderEvent) -> Self {
        Self::Provider(event)
    }
}

impl From<FaultEvent> for EventKind {
    fn from(event: FaultEvent) -> Self {
        Self::Fault(event)
    }
}

impl From<AgentMessageEvent> for EventKind {
    fn from(event: AgentMessageEvent) -> Self {
        Self::AgentMessage(event)
    }
}

impl From<CompactionEvent> for EventKind {
    fn from(event: CompactionEvent) -> Self {
        Self::Compaction(event)
    }
}

impl From<OrchestratorEvent> for EventKind {
    fn from(event: OrchestratorEvent) -> Self {
        Self::Orchestrator(event)
    }
}

/// エージェント実行のライフサイクル位相。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentRunPhase {
    /// 実行開始を待機中です。
    Pending,
    /// 実行中です。
    Running,
    /// 外部要因（ツール結果や入力）の到着を待機中です。
    Waiting,
    /// オペレーターにより停止しました。終端位相ですが、復元により再開できます。
    Stopped,
    /// 正常終了しました。
    Done,
    /// 異常終了しました。
    Error,
}

/// `wait` の完了条件。ツール入力の `mode` の写し。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingMode {
    /// いずれかの対象が条件を満たしたら戻る。
    Any,
    /// 全対象が条件を満たしたら戻る。
    All,
}

/// `wait` の開始時点で待ち相手候補だった run と、待機する run から見た関係。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingRelation {
    /// 待機する run を委譲した親 run。
    Parent,
    /// 待機する run が委譲した子 run (承認待ちの委譲を含む)。
    Child,
}

/// `wait` の開始時点で記録した run 1 件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingRun {
    /// 対象 run の ID。
    pub run_id: String,
    /// 待機する run から見た関係。
    pub relation: WaitingRelation,
}

/// 同期 delegate の呼び出しと、その結果を待つ子 run の対応。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingDelegate {
    /// `delegate` ツール呼び出しの ID。
    pub call_id: String,
    /// その呼び出しが起動した子 run の ID。
    pub run_id: String,
}

/// run が [`AgentRunPhase::Waiting`] に入った型付き理由。
///
/// `AgentRunStateChanged::waiting` に入った時点の値だけを保持し、待機中は更新しない。
/// 開始時刻は、この値を運ぶイベントの `meta.wall_clock` である。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WaitingCause {
    /// モデルが呼んだ `wait` ツール (再開した `wait` を含む)。
    WaitTool {
        /// `wait` ツール呼び出しの ID。ツール経由では常にあり、直接呼び出しだけ `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        /// 待ち相手を `run_id` / `run_ids` で明示したか。`false` は自動探索。
        explicit: bool,
        /// 完了条件。
        mode: WaitingMode,
        /// 開始時点で見えた run。run 以外 (質問・lane・shell) の待機元は含まない。
        /// 空は「待ち相手が一切ない」ではなく、開始時点で run 対象がなかったことを表す。
        runs: Vec<WaitingRun>,
    },
    /// 同期 `delegate` が子 run の結果を待っている。
    Delegates {
        /// 呼び出し ID と子 run の対応。
        delegates: Vec<WaitingDelegate>,
    },
    /// 回答必須の質問への回答待ち。
    BlockingQuestions,
    /// interactive ターンを終え、次の入力を待っている。
    TurnCompleted,
    /// ターン完了の通知を伴わないその他の入力境界。
    InputBoundary,
}

/// `AgentRunStateChanged::reason` of a run its owner cancelled; the run ends in `Error`.
pub const CANCELLED_REASON: &str = "cancelled";

impl AgentRunPhase {
    /// Whether a transition to `self` with `reason` ended the run by cancellation
    /// rather than by a failure, so displays can tell the two apart.
    pub fn is_cancellation(self, reason: Option<&str>) -> bool {
        self == Self::Error && reason == Some(CANCELLED_REASON)
    }
}

/// entry pre-routing 判定の出所 (使用ルール or 再分類モデル)。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload")]
pub enum RoutingSource {
    /// ローカルキーワードルールで判定した。
    LocalRule {
        /// 適用したルールの識別子 (例: "direct-keyword:direct", "no-direct-keyword")。
        rule: String,
    },
    /// Orchestrator と同じモデルによる再分類で判定した。
    Model {
        /// 再分類に使用したモデル識別子。
        model: String,
    },
}

/// Direct run から Orchestrator へ引き継ぐメモの要約。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscalationMemoSummary {
    /// 元の依頼内容。
    pub original_request: String,
    /// 昇格が必要になった理由。
    pub escalation_reason: String,
    /// Direct run が変更したファイル。
    pub files_touched: Vec<String>,
    /// Direct run を妨げた阻害要因。
    pub blockers: Vec<String>,
    /// 次に推奨する対応。
    pub suggested_next: String,
}

/// runtime の停滞検知が観測した昇格提案のトリガー。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationTrigger {
    /// 編集失敗が連続してしきい値を超えた。
    ConsecutiveEditFailures {
        /// 連続した編集失敗の回数。
        count: u32,
    },
    /// 同じファイルの書き換えが繰り返された。
    RepeatedFileRewrite {
        /// 繰り返し書き換えられたファイルのパス。
        path: String,
        /// 書き換え回数。
        count: u32,
    },
    /// ツール呼び出し回数がしきい値を超えた。
    ToolCallThreshold {
        /// ツール呼び出し回数。
        count: u32,
    },
}

/// Current work at a run boundary. These labels never authorize or schedule actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunActivity {
    Model,
    Tools,
    Children,
    User,
    Compaction,
    Idle,
}

/// Estimated request composition in serialized UTF-8 bytes / 4 (not billed tokens).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextComposition {
    pub instructions: u64,
    pub tool_definitions: u64,
    pub conversation: u64,
    pub tool_outputs: u64,
    pub projected_tokens: u64,
    pub window_tokens: u64,
}

/// セッションおよびタスクのライフサイクルに関するイベント。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload")]
pub enum LifecycleEvent {
    /// Observational activity and request composition; does not transition run phase.
    RunProgress {
        run_id: String,
        activity: RunActivity,
        /// Live compaction correlation; absent for other activities.
        compaction_operation_id: Option<String>,
        context: Option<ContextComposition>,
    },
    /// セッションが開始した。
    Started {
        /// 開始したセッションの ID。
        session_id: String,
    },
    /// 処理を別セッションへ委譲した。
    Delegated {
        /// 委譲元のセッション ID。
        session_id: String,
        /// 委譲先の識別子。
        target: String,
    },
    /// バックグラウンドタスクを開始した。
    BackgroundTaskStarted {
        /// 開始したタスクの ID。
        task_id: String,
    },
    /// バックグラウンドタスクが完了した。
    BackgroundTaskCompleted {
        /// 完了したタスクの ID。
        task_id: String,
    },
    /// バックグラウンドタスクがキャンセルされた。
    BackgroundTaskCancelled {
        /// キャンセルされたタスクの ID。
        task_id: String,
    },
    /// run の登録時に発火する canonical run 開始イベント。
    ///
    /// run の lifetime はこの登録で開始する。`role` は委譲 role 語彙
    /// (`orchestrator` / `explorer` / `worker` / `reviewer`) を想定する。
    AgentRunStarted {
        /// 登録された run の ID。
        run_id: String,
        /// 委譲元 run の ID。ルート run では `None`。
        parent_run_id: Option<String>,
        /// run を実行する agent の名前。
        agent_name: String,
        /// 委譲 role 語彙における実行 role。
        role: String,
    },
    /// run に渡した最終タスクプロンプトを観測用に公開した。
    TaskPromptPublished {
        /// プロンプトを受け取った run の ID。
        run_id: String,
        /// 委譲元 run の ID。ルート run では `None`。
        parent_run_id: Option<String>,
        /// run を実行する agent の名前。
        agent_name: String,
        /// 委譲 role 語彙における実行 role。
        role: String,
        /// メモリやチームタスク情報を付加し、実際に run へ渡した最終プロンプト。
        prompt: String,
        /// `@skill` の展開を含むとき、ユーザーが入力した本文だけ。無ければ `prompt` が入力そのもの。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_text: Option<String>,
        /// ユーザーが添付した skill 名。本文は `prompt` にだけ含まれる。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skills: Vec<String>,
    },
    /// エージェント実行の位相が遷移した。
    AgentRunStateChanged {
        /// 状態が変化した実行の ID。
        run_id: String,
        /// 遷移前の位相。
        from: AgentRunPhase,
        /// 遷移後の位相。
        to: AgentRunPhase,
        /// 遷移理由。異常終了やオペレーターによる停止などの理由を保持します。
        /// `Waiting` への遷移では常に `None` で、型付き理由は `waiting` が持つ。
        reason: Option<String>,
        /// `Waiting` に入った型付き理由。runtime が発行する `to == Waiting` では常に `Some`、
        /// それ以外では `None`。欠落している旧イベントは `None` (理由未記録) として読む。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        waiting: Option<WaitingCause>,
    },
    /// 対話 run が 1 ターンを終えて入力待ちになった。fork / rewind の境界になる。
    ///
    /// 発火前に、このターン末尾までの context が永続化されている。
    TurnCompleted {
        /// ターンを終えた run の ID。
        run_id: String,
        /// ターン末尾時点の非 System メッセージ数。run 内で一意かつ単調に増える。
        context_len: u64,
    },
    /// セッションが完了した。
    Completed {
        /// 完了したセッションの ID。
        session_id: String,
    },
    /// セッションが失敗した。
    Failed {
        /// 失敗したセッションの ID。
        session_id: String,
        /// 失敗理由。
        reason: String,
    },
    /// entry pre-routing が ExecutionShape を判定した (issue #71)。
    ///
    /// `shape` は typed policy モジュールの ExecutionShape 名 ("Direct" / "Coordinated")、
    /// `reason` は判定理由 (ユーザーメッセージ本文は含めない)、`source` は使用した
    /// ルールまたは再分類モデルの識別子。
    RoutingDecision {
        /// 判定された ExecutionShape 名。
        shape: String,
        /// 判定理由。
        reason: String,
        /// 判定の出所。
        source: RoutingSource,
    },
    /// Direct run 昇格時に source run、memo 概要、新 run を通知する。
    EscalationRequested {
        /// 昇格元の Direct run ID。
        source_run_id: String,
        /// 昇格先として作成された run ID。
        new_run_id: String,
        /// 昇格時に引き継ぐメモの要約。
        summary: EscalationMemoSummary,
    },
    /// runtime 停滞検知による観測専用の昇格提案。自動昇格は行わない。
    EscalationProposed {
        /// 昇格を提案された run ID。
        run_id: String,
        /// 昇格提案を発火した観測トリガー。
        trigger: EscalationTrigger,
    },
    /// 保存されたエージェント実行を復元した。
    AgentRunRestored {
        /// 復元された run ID。
        run_id: String,
        /// 復元を要求した送信者。
        restored_by: String,
        /// 復元の契機となったメッセージ ID。
        message_id: String,
    },
    /// A finished or stopped root holds messages from its subagents. The host
    /// delivers them by resuming the conversation under its current authority.
    RootWakeRequested {
        /// Root run ID to resume.
        run_id: String,
    },
    /// Automatic continuations without user input reached their limit. Held
    /// messages wait until the user next continues the conversation.
    AutoContinuationPaused {
        /// Root run ID of the conversation.
        run_id: String,
        /// Automatic continuations allowed between user inputs.
        limit: u32,
    },
    /// A committed run context snapshot now contains this host submission.
    /// Notification only: the stored receipt is authoritative, and the text
    /// is never part of the event.
    HostInputDelivered {
        run_id: String,
        /// The GUI submission ID.
        prompt_id: String,
    },
    /// The run ended before reading this accepted host submission.
    HostInputDropped {
        run_id: String,
        prompt_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The runtime cannot tell whether the agent received this submission.
    HostInputUnknown {
        run_id: String,
        prompt_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// A harness notice (not the user's words) was committed into this run's context at this
    /// point of the conversation. Notification only: the stored notice is authoritative and
    /// its text is never part of the event. One event per durable notice ID.
    HarnessNoticeDelivered {
        run_id: String,
        /// The durable notice identity that the receipt and the provenance carry.
        notification_id: String,
    },
}

/// Where a [`MessageEvent::InputPresented`] text came from. Display metadata only: nothing
/// reads it back into a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresentedInput {
    pub kind: PresentedInputKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// One line built by the writer from structured data, never from delivery JSON or headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    /// Set only when the stored display copy was shortened: the full text's size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated_from_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresentedInputKind {
    TaskPrompt,
    LaneBrief,
    Handoff,
    Send,
    Reply,
    Steering,
    CompletionNotice,
    QuestionNotice,
    ParentAnswer,
    LaneAnswer,
    LaneNotification,
    WorkspaceUpdate,
    HarnessNotice,
    /// A kind written by a newer build.
    #[serde(other)]
    Other,
}

/// メッセージストリームに関するイベント。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload")]
pub enum MessageEvent {
    /// A copy of text the runtime added to a run's context that the run's user did not type,
    /// published for the transcript. Observational only: it is never part of the conversation
    /// sent to the provider.
    InputPresented {
        run_id: String,
        source: PresentedInput,
        text: String,
    },
    /// Canonical text of one accepted model response, replacing its streamed deltas.
    /// This is observational only and does not mark the run as finished.
    MessageCompleted { run_id: String, text: String },
    /// Displayable reasoning text of one accepted model response, published just
    /// before that response's `MessageCompleted`. Observational only: it is a copy,
    /// never part of the conversation sent to the provider, and failed or retried
    /// attempts never produce it. Opaque or encrypted reasoning is not carried.
    ReasoningCompleted { run_id: String, text: String },
    /// One slice of an accepted response, written only by the storage bridge
    /// when the response is too large for a single `MessageCompleted` row.
    ///
    /// Never emitted on the bus. Readers require every indexed slice of one
    /// response before rebuilding it with [`crate::MessagePartAssembler`].
    MessagePart {
        run_id: String,
        /// Unique for this response, including when another response has gaps.
        response_id: String,
        text: String,
        /// Zero-based position. Readers reject missing or out-of-order slices.
        index: usize,
        total: usize,
    },
    /// 受理された finish 操作の最終結果を観測用に公開した。
    FinalResultPublished {
        /// 結果を返した run の ID。
        run_id: String,
        /// 最終結果の全文。
        text: String,
    },
    /// 応答テキストの差分。
    MessageDelta {
        /// 追加されたテキスト。
        delta: String,
        /// 観測相関用の実行 ID。
        ///
        /// イベント発生元 agent run の ID。v0.1 で保存された旧形式ペイロード
        /// はこのフィールドを持たないため、欠落時は `None` として読む。
        #[serde(default)]
        run_id: Option<String>,
    },
    /// 推論テキストの差分。
    ReasoningDelta {
        /// 追加された推論テキスト。
        delta: String,
        /// 観測相関用の実行 ID。
        ///
        /// イベント発生元 agent run の ID。v0.1 で保存された旧形式ペイロード
        /// はこのフィールドを持たないため、欠落時は `None` として読む。
        #[serde(default)]
        run_id: Option<String>,
    },
    /// Live display of a tool call the model is still composing.
    ///
    /// Observational only and never persisted: the accepted response
    /// (`MessageCompleted` / `ToolStarted`) stays the single source of truth and
    /// these fragments are neither replayed to the model nor part of any prompt.
    ToolCallDelta {
        /// Agent run that is streaming the call. Deltas without a run cannot be
        /// attributed to a transcript and are dropped by display consumers.
        run_id: Option<String>,
        /// Position of the call within the streamed response.
        index: usize,
        /// Provider call ID; only the first fragment of a call carries it.
        call_id: Option<String>,
        /// Tool name; only the first fragment of a call carries it.
        tool_name: Option<String>,
        /// Raw argument text appended by this fragment.
        arguments_delta: String,
    },
    /// The provider is retrying a response whose stream failed. The retry replays
    /// the response from its start, so display consumers discard what the failed
    /// attempt left behind, whether or not the retry carries any tool call.
    StreamRetried {
        /// Agent run that is streaming, when attributable.
        run_id: Option<String>,
    },
}

/// A persisted clarification, independent of tool approval and run phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserQuestion {
    pub id: String,
    /// Immutable original requester provenance, including after continuation.
    pub run_id: String,
    pub root_run_id: String,
    pub root_name: String,
    /// Consumer routing projected from durable continuation links, in link order.
    /// Requester provenance above is immutable; these IDs are not UI ownership permits.
    #[serde(default)]
    pub recipient_run_ids: Vec<String>,
    /// The `ask_user` call this question was created by. Every question of one call
    /// shares it; it is the unit a person answers, forwards and routes. A record that
    /// lacks it was written before groups existed and does not decode.
    pub group_id: String,
    /// What the whole group is for, written by the agent once per `ask_user` call.
    pub group_title: String,
    /// Zero-based position within the group, and the group's size. Together they let a
    /// reader prove a group is complete instead of guessing it from timestamps.
    pub group_index: u32,
    pub group_size: u32,
    /// Creation time of the group (Unix nanoseconds); identical for every member.
    pub created_at_ns: i64,
    /// Short label of this question.
    pub heading: String,
    /// The full question, readable without the other questions of its group.
    pub body: String,
    pub options: Vec<String>,
    pub blocking: bool,
    pub answer: Option<String>,
    /// Who supplied `answer`. `None` while pending, and for answers stored before
    /// the origin was recorded (their source is unknown, not assumed to be a user).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_origin: Option<AnswerOrigin>,
    /// The question was closed by offline maintenance without an answer. A
    /// cancellation is not an answer and not an approval: `answer` and
    /// `answer_origin` stay `None`. Absent in everything stored earlier, which
    /// reads as "no cancellation recorded".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
    /// Routing projection, not continuation inheritance. Missing means legacy routing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responder: Option<crate::lane::QuestionResponder>,
    #[serde(default)]
    pub routing_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub management_revision: Option<u64>,
}

/// One question of an `ask_user` call as the agent wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionPrompt {
    pub heading: String,
    pub body: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default = "question_blocking_default")]
    pub blocking: bool,
}

fn question_blocking_default() -> bool {
    true
}

/// Complete groups of a question listing, and the questions left over because their
/// group cannot be shown whole.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuestionGroups {
    /// Each group's members in slot order; groups in the order their first member
    /// appeared in the input.
    pub complete: Vec<Vec<UserQuestion>>,
    /// IDs of members whose group is missing a member, has a duplicate slot or
    /// disagrees about its own identity. They are never shown as a smaller group.
    pub incomplete: Vec<String>,
}

impl QuestionGroups {
    /// Groups `questions` by [`UserQuestion::group_id`] and keeps only the groups that
    /// are provably whole: `group_size` members holding slots `0..group_size` once each,
    /// with one title, requester and creation time.
    pub fn assemble(questions: impl IntoIterator<Item = UserQuestion>) -> Self {
        let mut order: Vec<String> = Vec::new();
        let mut by_group: std::collections::HashMap<String, Vec<UserQuestion>> =
            std::collections::HashMap::new();
        for question in questions {
            if !by_group.contains_key(&question.group_id) {
                order.push(question.group_id.clone());
            }
            by_group
                .entry(question.group_id.clone())
                .or_default()
                .push(question);
        }
        let mut groups = Self::default();
        for group_id in order {
            let mut members = by_group.remove(&group_id).unwrap_or_default();
            members.sort_by_key(|question| question.group_index);
            let size = members.first().map_or(0, |question| question.group_size);
            let whole = size > 0
                && members.len() == size as usize
                && members.iter().enumerate().all(|(slot, question)| {
                    question.group_index as usize == slot
                        && question.group_size == size
                        && question.group_title == members[0].group_title
                        && question.run_id == members[0].run_id
                        && question.created_at_ns == members[0].created_at_ns
                });
            if whole {
                groups.complete.push(members);
            } else {
                groups
                    .incomplete
                    .extend(members.into_iter().map(|question| question.id));
            }
        }
        groups
    }
}

/// Where a question stands. `Cancelled` is terminal like `Answered`, but nobody
/// answered it: it never counts as an answer, an approval or review evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionStatus {
    Pending,
    Answered,
    Cancelled,
}

impl QuestionStatus {
    /// Answered or cancelled: nothing more can be done with the question.
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Answered => "answered",
            Self::Cancelled => "cancelled",
        }
    }
}

/// The source of a question's answer. Only `Host` is a person's answer; a
/// agent answer must never be mistaken for the user's approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AnswerOrigin {
    /// Submitted through an authenticated host-facing user answer API.
    Host {
        #[serde(default)]
        channel: HumanChannel,
    },
    /// An authenticated lane lead, never a user approval.
    LaneLead { run_id: String, thread_id: String },
    /// Given by the requester's Orchestrator parent via `answer_subagent_question`.
    ParentAgent { answered_by_run_id: String },
}

/// Extensible human-facing answer channel. Legacy `host` answers default to Host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HumanChannel {
    #[default]
    Host,
}

impl UserQuestion {
    /// Pending, answered or cancelled. Storage never holds an answer and a
    /// cancellation together; an answer wins in this projection regardless.
    pub fn status(&self) -> QuestionStatus {
        if self.answer.is_some() {
            QuestionStatus::Answered
        } else if self.cancelled {
            QuestionStatus::Cancelled
        } else {
            QuestionStatus::Pending
        }
    }

    /// Neither answered nor cancelled: the one state that blocks, waits and counts
    /// against the quota.
    pub fn is_pending(&self) -> bool {
        self.status() == QuestionStatus::Pending
    }

    /// An answer was supplied (never true for a cancelled question).
    pub fn is_answered(&self) -> bool {
        self.status() == QuestionStatus::Answered
    }

    /// Answered or cancelled.
    pub fn is_terminal(&self) -> bool {
        self.status().is_terminal()
    }

    /// The user-role message that delivers the stored answer to a recipient run.
    ///
    /// Injection and the history check that stops re-injection after a restore
    /// both use this, so they cannot drift apart. Agent origins have distinct
    /// tags; host and legacy (unknown-origin) answers keep the
    /// original `user-answer` form so histories saved earlier still match.
    ///
    /// Only an answered question has such a message; a pending or cancelled one
    /// yields `None`, so a cancellation can never be injected as an answer.
    pub fn answer_message(&self) -> Option<String> {
        let answer = self.answer.as_deref().filter(|_| !self.cancelled)?;
        let tag = match &self.answer_origin {
            Some(AnswerOrigin::ParentAgent { answered_by_run_id }) => {
                format!("parent-answer id={} from={answered_by_run_id}", self.id)
            }
            Some(AnswerOrigin::LaneLead { run_id, .. }) => {
                format!("lane-answer id={} from={run_id}", self.id)
            }
            Some(AnswerOrigin::Host { .. }) | None => format!("user-answer id={}", self.id),
        };
        Some(format!(
            "[{tag}]\nQuestions: {}\nQuestion {}/{} ({}): {}\nAnswer: {answer}",
            self.group_title,
            self.group_index + 1,
            self.group_size,
            self.heading,
            self.body
        ))
    }

    /// The group ID created for one `ask_user` call from its random nonce.
    pub fn group_id_for(nonce: &str) -> String {
        format!("qgroup-{nonce}")
    }

    /// The question ID of slot `index` in the group made from `nonce`. Every ID of a
    /// group shares the prefix [`Self::group_id_prefix`] returns, so storage resolves a
    /// group's members by primary key range and proves them with the stored group ID.
    pub fn id_for(nonce: &str, index: u32) -> String {
        format!("question-{nonce}-{index}")
    }

    /// The ID prefix every member of `group_id` carries, or `None` for an ID that no
    /// group was ever created with.
    pub fn group_id_prefix(group_id: &str) -> Option<String> {
        let nonce = group_id.strip_prefix("qgroup-")?;
        (!nonce.is_empty() && nonce.len() <= 64 && nonce.bytes().all(|b| b.is_ascii_alphanumeric()))
            .then(|| format!("question-{nonce}-"))
    }

    /// Builds the questions of one `ask_user` call, in order, all pending.
    #[allow(clippy::too_many_arguments)]
    pub fn new_group(
        nonce: &str,
        run_id: &str,
        root_run_id: &str,
        root_name: &str,
        group_title: &str,
        created_at_ns: i64,
        prompts: Vec<QuestionPrompt>,
    ) -> Vec<UserQuestion> {
        let group_size = prompts.len() as u32;
        prompts
            .into_iter()
            .enumerate()
            .map(|(index, prompt)| UserQuestion {
                responder: None,
                routing_revision: 0,
                management_revision: None,
                id: Self::id_for(nonce, index as u32),
                run_id: run_id.into(),
                root_run_id: root_run_id.into(),
                root_name: root_name.into(),
                recipient_run_ids: Vec::new(),
                group_id: Self::group_id_for(nonce),
                group_title: group_title.into(),
                group_index: index as u32,
                group_size,
                created_at_ns,
                heading: prompt.heading,
                body: prompt.body,
                options: prompt.options,
                blocking: prompt.blocking,
                answer: None,
                answer_origin: None,
                cancelled: false,
            })
            .collect()
    }

    /// A one-question group, for the callers and fixtures that ask a single thing.
    pub fn new_single(
        nonce: &str,
        run_id: &str,
        root_run_id: &str,
        root_name: &str,
        text: &str,
        options: Vec<String>,
        blocking: bool,
    ) -> UserQuestion {
        Self::new_group(
            nonce,
            run_id,
            root_run_id,
            root_name,
            text,
            0,
            vec![QuestionPrompt {
                heading: text.into(),
                body: text.into(),
                options,
                blocking,
            }],
        )
        .remove(0)
    }

    /// The question as one line of context for a reader that sees only this question:
    /// review evidence, notifications and reports.
    pub fn prompt_text(&self) -> String {
        format!("{}: {}", self.heading, self.body)
    }

    /// Legacy child questions stay private unless explicitly routed to the user.
    pub fn is_user_visible(&self) -> bool {
        match &self.responder {
            Some(crate::lane::QuestionResponder::User) => true,
            Some(crate::lane::QuestionResponder::Lead { .. }) => false,
            // Legacy child-to-parent questions remain private to the parent.
            None => self.run_id == self.root_run_id,
        }
    }

    /// Shared GUI projection/answer scope, not an execution ownership permit.
    /// Callers supply registered thread runs and separately validate ownership.
    /// Exact chat identity also supports recovery without a run-start event.
    pub fn belongs_to_thread(&self, thread_id: &str, bound_runs: &[String]) -> bool {
        self.is_user_visible()
            && (bound_runs.contains(&self.root_run_id)
                || ["Worker", "Orchestrator"]
                    .into_iter()
                    .any(|role| self.root_name == format!("chat:{role}:{thread_id}"))
                || self
                    .recipient_run_ids
                    .iter()
                    .any(|run| bound_runs.contains(run)))
    }
}

/// Full original tool-call identity, separate from the opaque approval token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalCorrelation {
    pub run_id: String,
    pub call_id: String,
    pub attempt: u64,
}

/// ツール実行に関するイベント。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload")]
// `UserQuestionUpdated` carries a whole question (group title, heading and body) by value,
// as the wire and the stored record do; boxing it would only move the copy.
#[allow(clippy::large_enum_variant)]
pub enum ToolEvent {
    /// A durable user question changed. Answers always allow free text.
    UserQuestionUpdated { question: UserQuestion },
    /// The conversation owner showed stored artifacts to the user.
    ArtifactsPresented {
        /// The presenting conversation root.
        run_id: String,
        presentation: crate::ArtifactPresentation,
    },
    /// ツール呼び出しが開始した。
    ToolStarted {
        /// 呼び出されたツール名。
        tool_name: String,
        /// ツール呼び出しの ID。
        call_id: String,
        /// ツール呼び出しに渡した引数。旧イベントでは欠落する。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<serde_json::Value>,
        /// 観測相関用の実行 ID。
        ///
        /// イベント発生元 agent run の ID。v0.1 で保存された旧形式ペイロード
        /// はこのフィールドを持たないため、欠落時は `None` として読む。
        #[serde(default)]
        run_id: Option<String>,
        /// このツール呼び出しを起こした親ツール呼び出し (例: `run_js`) の ID。
        ///
        /// 親を持たない通常の呼び出しと旧形式ペイロードでは欠落し、`None` として読む。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_call_id: Option<String>,
    },
    /// ツール呼び出しが完了した。
    ToolCompleted {
        /// 呼び出されたツール名。
        tool_name: String,
        /// ツール呼び出しの ID。
        call_id: String,
        /// ツールがエラーで終了したかどうか。
        is_error: bool,
        /// ツールの返却本文。本文のない失敗と旧イベントでは欠落する。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        /// ツールが添えたメタデータ (request_id や取得 URL 等の補助情報)。
        ///
        /// v0.1 で保存された旧形式ペイロードはこのフィールドを持たないため、
        /// 欠落時は `None` として読む。
        #[serde(default)]
        detail: Option<serde_json::Value>,
        /// 観測相関用の実行 ID。
        ///
        /// イベント発生元 agent run の ID。v0.1 で保存された旧形式ペイロード
        /// はこのフィールドを持たないため、欠落時は `None` として読む。
        #[serde(default)]
        run_id: Option<String>,
        /// このツール呼び出しを起こした親ツール呼び出し (例: `run_js`) の ID。
        ///
        /// 親を持たない通常の呼び出しと旧形式ペイロードでは欠落し、`None` として読む。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_call_id: Option<String>,
    },
    /// Redacted live output of an asynchronous shell job, batched for display.
    /// Live progress only: the output artifact remains the durable record.
    ShellJobOutput {
        /// GUI-only identity; never used to control a job or sent to the model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job_uid: Option<String>,
        /// Model-facing shell handle (for example, job-0), not the internal UUID.
        job_id: String,
        /// The call that started the job.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(default)]
        run_id: Option<String>,
        /// Byte offset of `chunk` in the job's live output stream. A value past
        /// the previous chunk's end means the omitted bytes expired.
        offset: u64,
        chunk: String,
        /// `running`, `completed`, `failed`, `timed_out` or `cancelled`.
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// When the job finished, on the same clock as `EventMeta::monotonic`.
        /// Set only on terminal events: the forwarding task may emit them
        /// after the process ended, so `meta` alone cannot place the end.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ended_at: Option<Duration>,
    },
    /// ツール実行の承認が要求された。
    ApprovalRequested {
        tool_name: String,
        /// Opaque approval token issued by the registry, not the provider call ID.
        call_id: String,
        /// Display/transcript correlation only; never an authorization token.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        correlation: Option<ApprovalCorrelation>,
        #[serde(default)]
        input: Option<serde_json::Value>,
    },
    /// Registry の終端通知。emit 自体は実行許可ではない。
    ApprovalResolved {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        correlation: Option<ApprovalCorrelation>,
        approved: bool,
    },
    /// ポリシーまたは承認結果によりツール実行が拒否された。
    ExecutionDenied {
        tool_name: String,
        call_id: String,
        reason: String,
    },
}

/// トークン使用量に関するイベント。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload")]
pub enum UsageEvent {
    /// プロバイダ・モデル別のトークン使用量。
    Usage {
        /// プロバイダ識別子。
        provider: String,
        /// モデル識別子。
        model: String,
        /// 入力トークン数。
        input_tokens: u64,
        /// 出力トークン数。
        output_tokens: u64,
        /// キャッシュ読み取りトークン数。
        cache_read_tokens: u64,
        /// キャッシュ書き込みトークン数。
        cache_write_tokens: u64,
    },
    /// プロバイダ・モデル別のキャッシュヒット統計。
    CacheStats {
        /// プロバイダ識別子。
        provider: String,
        /// モデル識別子。
        model: String,
        /// キャッシュヒット回数。
        cache_hits: u64,
        /// キャッシュミス回数。
        cache_misses: u64,
    },
}

/// プロバイダリクエスト attempt の失敗を型付きで分類する。
///
/// 観測イベント用の分類であり、エラーレスポンス本文・詳細メッセージ・
/// credential は含めない (イベントは bus と storage に流れるため)。
/// `#[serde(tag = "kind")]` の内部タグ形式で、unit バリアントは
/// `{"kind": "Timeout"}`、データ付きバリアントは
/// `{"kind": "Http", "status": 500}` と一貫した形状になる。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum ProviderFailureKind {
    /// HTTP 429 (レート制限)。
    RateLimited,
    /// 429 以外の HTTP エラーステータスをプロバイダから観測した。
    Http {
        /// HTTP ステータスコード。
        status: u16,
    },
    /// リクエストのタイムアウト。
    Timeout,
    /// レスポンス形式が不正 (不正な JSON / SSE / canonical 変換の失敗)。
    InvalidResponse,
    /// トランスポート層の失敗 (接続エラー / ストリームの中途 EOF 等)。
    Transport,
    /// プロバイダ側サーバーエラー (routing の FailureKind::Server 分類由来)。
    Server,
    /// 支払いまたはクォータ上限 (routing の FailureKind::Quota 分類由来)。
    Quota,
    /// 認証または認可の失敗 (routing の FailureKind::Auth 分類由来)。
    Auth,
    /// 上記に分類できない失敗。
    Other,
}

/// プロバイダ呼び出しの目的。usage 集計で本処理と付随コストを区別する。
///
/// 観測イベントへ載せる分類であり、v0.1 で保存された旧形式ペイロードは
/// このフィールドを持たない (欠落時は `None`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestPurpose {
    /// agent run の通常の応答生成。
    #[default]
    Agent,
    /// 会話履歴の compaction (要約・公式 compaction)。
    Compaction,
    /// スレッドタイトルの自動生成。
    Title,
    /// entry routing の再分類。
    Routing,
    /// sandbox escalation のレビュー。
    EscalationReview,
    /// Provider-hosted web search invoked by a tool.
    WebSearch,
    /// Provider image generation/editing invoked by a tool.
    ImageGeneration,
    /// The model playing the user while an evaluation replays a thread.
    UserSimulation,
    /// The model grading or comparing evaluation results.
    Judging,
    /// A one-shot `/btw` side question answered from a run's frozen context.
    /// It shares the run's cache affinity but never joins its history.
    Btw,
}

impl RequestPurpose {
    /// 永続化・表示に使う snake_case のラベル。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Compaction => "compaction",
            Self::Title => "title",
            Self::Routing => "routing",
            Self::EscalationReview => "escalation_review",
            Self::WebSearch => "web_search",
            Self::ImageGeneration => "image_generation",
            Self::UserSimulation => "user_simulation",
            Self::Judging => "judging",
            Self::Btw => "btw",
        }
    }
}

/// Codex fast mode / OpenAI priority tier。クォータ消費は標準の約2〜2.5倍。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceTier {
    /// 優先処理を要求する。
    Priority,
    /// Codex の ultrafast tier を要求する。
    Ultrafast,
}

impl ServiceTier {
    /// 永続化・表示に使うラベル。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Priority => "priority",
            Self::Ultrafast => "ultrafast",
        }
    }

    /// [`Self::as_str`] のラベルを読み戻す。未知のラベルは `None`。
    pub fn parse(label: &str) -> Option<Self> {
        [Self::Priority, Self::Ultrafast]
            .into_iter()
            .find(|tier| tier.as_str() == label)
    }
}

/// `cache_retention_ratio` がこの値を下回ると、prompt cache の再利用が
/// 壊れたとみなす (`CacheRegression` 診断と GUI の警告表示で共有する)。
pub const CACHE_RETENTION_WARNING_THRESHOLD: f64 = 0.5;

const fn usage_reported_default() -> bool {
    true
}

// serde の `skip_serializing_if` は参照を受け取る。
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_usage_reported(reported: &bool) -> bool {
    *reported
}

/// [`ProviderEvent::RequestFailed`] の `detail` に載せる最大バイト数。
pub const REQUEST_FAILED_DETAIL_MAX_BYTES: usize = 1024;

/// 完了した attempt を直近の比較対象 attempt と照合した結果。
///
/// 比較対象は同じ run / provider / profile / protocol / model の直近完了
/// attempt で、その wire 入力全体が今回の先頭に残っている場合に限る。
/// 再利用可能なトークン数は推定せず、比較対象の実測 cache read+write を使う。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum CacheComparison {
    /// 比較対象があり、`cache_read_tokens / previous_cache_tokens` を算出できる。
    Compared {
        /// 比較対象 attempt の request ID。
        previous_request_id: String,
        /// 比較対象 attempt の実測 cache read+write トークン数 (常に 1 以上)。
        previous_cache_tokens: u64,
    },
    /// 比較対象がないため retention を算出しない。
    NoBaseline {
        /// 比較できない理由。
        reason: CacheBaselineMissing,
    },
}

/// [`CacheComparison::NoBaseline`] の理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheBaselineMissing {
    /// 同じ scope で完了した attempt がまだない (初回・モデル切替直後など)。
    NoPreviousRequest,
    /// 直近 attempt の開始から比較窓 (5 分) 以上経過した。
    Expired,
    /// 直近 attempt の wire 入力が今回の先頭に残っていない
    /// (compaction・履歴の書き換えなど)。
    PrefixChanged,
    /// 直近 attempt の実測 cache read+write が 0 だった。
    PreviousUncached,
    /// 今回の usage が不正 (cache 小計が総入力を超えるなど)。
    InvalidUsage,
}

/// The first streamed generation output of an attempt and whether its span is usable
/// for a generation-rate estimate.
///
/// Carried by [`ProviderEvent::RequestCompleted`] only, and only for a streaming
/// attempt whose wire stream produced an observed generation delta. It is an
/// observation of the client's own receive side (the same monotonic clock as
/// `FirstTokenObserved`), not a provider-reported figure: `first_ms` is the time from
/// the attempt start to the first observed generation delta (a nonempty reasoning or
/// text delta, or a tool-call delta with a nonempty name or argument fragment), and
/// `usable_span` says that at least one further nonempty generation delta was observed
/// in a later receive unit, after `first_ms`, so the time after the first output can be
/// told apart from a single burst. Only timings and a flag are carried: no delta text,
/// token list, tool id or other body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationObservation {
    /// Milliseconds from the attempt start to the first observed generation delta.
    pub first_ms: u64,
    /// Whether a later receive unit carried a further nonempty generation delta after
    /// `first_ms`. `false` when the whole output arrived as one unit or only one delta
    /// was observed: the generation rate is then not measured for this attempt.
    pub usable_span: bool,
}

/// プロバイダ切替とリクエスト attempt 観測に関するイベント。
///
/// attempt 観測イベント (`RequestStarted` / `FirstTokenObserved` /
/// `RequestCompleted` / `RequestFailed`) は attempt ごとに一意な
/// `request_id` を共有し、これで相互に相関する。`request_id` は
/// `req-{プロセス起動時刻ミリ秒}-{プロセス内単調カウンタ}` 形式で、
/// 同一プロセス内での一意性を保証し、プロセス再起動をまたいだ衝突も
/// 起動時刻成分で実用上避ける。attempt 開始イベントは HTTP request を
/// 送信する直前に、終端イベントは成功・失敗を問わず attempt 終了時に
/// ちょうど 1 回発行される (start ⇒ terminal の対応が常に取れる)。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload")]
pub enum ProviderEvent {
    /// プロバイダがフォールバックした。
    ProviderFallback {
        /// 切替元のプロバイダ識別子。
        from_provider: String,
        /// 切替先のプロバイダ識別子。
        to_provider: String,
        /// 切替理由。
        reason: String,
    },
    /// プロバイダへのリクエスト attempt を開始した。
    RequestStarted {
        /// attempt 相関用の request ID (同一 attempt の全イベントで同一)。
        request_id: String,
        /// プロバイダ識別子 (usage イベントと同じラベル)。
        provider: String,
        /// routing の provider profile 名。profile に紐付けられていない
        /// 構築経路では `None`。
        profile: Option<String>,
        /// wire プロトコル識別子 (例: `openai-chat-completions` /
        /// `anthropic-messages`)。
        protocol: String,
        /// モデル識別子。
        model: String,
        /// ストリーミング attempt かどうか。
        streaming: bool,
        /// 観測相関用の実行 ID。
        ///
        /// イベント発生元 agent run の ID。v0.1 で保存された旧形式ペイロード
        /// はこのフィールドを持たないため、欠落時は `None` として読む。
        #[serde(default)]
        run_id: Option<String>,
        /// wire に載せた reasoning effort。送らなかった attempt と旧形式ペイロードでは `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<String>,
        /// 呼び出しの目的。observation context を持たない呼び出しと旧形式
        /// ペイロードでは `None`。
        #[serde(default)]
        purpose: Option<RequestPurpose>,
        /// Agent 要求だけ: 直前に送信を開始した Agent attempt との入力比較。
        /// 観測 handle を持たない要求と旧形式ペイロードでは `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_input: Option<crate::cache_diagnosis::CacheInputDiagnosis>,
    },
    /// ストリーミング attempt で最初の user-visible delta を観測した (TTFT)。
    ///
    /// TTFT 測定契約:
    /// - 開始点: HTTP request attempt を**送信する直前**。
    /// - 終了点: provider wire stream から**最初の user-visible content
    ///   delta (空でないテキスト差分) または tool-call delta を正常に解釈
    ///   した瞬間**。
    /// - **first token に数えないもの**: HTTP headers 到着、usage-only
    ///   frame、keepalive、空 delta、reasoning-only delta。
    /// - 1 回の streaming attempt で**高々 1 回**だけ発行される。
    /// - 非ストリーミング (`send`) attempt では発行されない。
    FirstTokenObserved {
        /// attempt 相関用の request ID。
        request_id: String,
        /// プロバイダ識別子。
        provider: String,
        /// routing の provider profile 名 (不明なら `None`)。
        profile: Option<String>,
        /// wire プロトコル識別子。
        protocol: String,
        /// モデル識別子。
        model: String,
        /// time-to-first-token (ミリ秒)。
        ttft_ms: u64,
        /// 観測相関用の実行 ID。
        ///
        /// イベント発生元 agent run の ID。v0.1 で保存された旧形式ペイロード
        /// はこのフィールドを持たないため、欠落時は `None` として読む。
        #[serde(default)]
        run_id: Option<String>,
    },
    /// リクエスト attempt が成功して完了した。
    ///
    /// token accounting 契約: 本イベントの token counts は、**同じ
    /// attempt について発行される [`UsageEvent::Usage`] の値をそのまま
    /// 写した観測用の複製**である。トークン消費の集計は常に
    /// [`UsageEvent::Usage`] だけを canonical な集計入力とし、本イベントの
    /// counts と合算してはならない (二重計上になる)。wire 上の相関は
    /// 「同一 provider / model で、同一 request の bus 順序が
    /// `RequestStarted` → [`UsageEvent::Usage`] → (`CacheReuseObserved`) →
    /// `RequestCompleted` となる」ことで担保される ([`UsageEvent`] に request ID は持たせない:
    /// wire format 不変制約のため)。
    RequestCompleted {
        /// attempt 相関用の request ID。
        request_id: String,
        /// プロバイダ識別子。
        provider: String,
        /// routing の provider profile 名 (不明なら `None`)。
        profile: Option<String>,
        /// wire プロトコル識別子。
        protocol: String,
        /// モデル識別子。
        model: String,
        /// ストリーミング attempt かどうか。
        streaming: bool,
        /// attempt 開始 (送信直前) からの経過時間 (ミリ秒)。
        duration_ms: u64,
        /// 入力トークン数 ([`UsageEvent::Usage`] と同値)。
        input_tokens: u64,
        /// 出力トークン数 ([`UsageEvent::Usage`] と同値)。
        output_tokens: u64,
        /// キャッシュ読み取りトークン数 ([`UsageEvent::Usage`] と同値)。
        cache_read_tokens: u64,
        /// キャッシュ書き込みトークン数 ([`UsageEvent::Usage`] と同値)。
        cache_write_tokens: u64,
        /// canonical finish reason (snake_case: `stop` / `length` /
        /// `tool_use` / `content_filter` / `other`)。
        finish_reason: String,
        /// 観測相関用の実行 ID。
        ///
        /// イベント発生元 agent run の ID。v0.1 で保存された旧形式ペイロード
        /// はこのフィールドを持たないため、欠落時は `None` として読む。
        #[serde(default)]
        run_id: Option<String>,
        /// 出力トークンのうち reasoning に使われた数。provider が報告しない
        /// 場合と旧形式ペイロードでは `None` (0 と区別する)。
        #[serde(default)]
        reasoning_tokens: Option<u64>,
        /// 呼び出しの目的。observation context を持たない呼び出しと旧形式
        /// ペイロードでは `None`。
        #[serde(default)]
        purpose: Option<RequestPurpose>,
        /// wire 上で要求したサービス階層。標準処理と旧形式ペイロードでは `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        service_tier: Option<ServiceTier>,
        /// wire 上で要求した Daybreak (`access_programs.cyber` の値)。送っていないと旧形式ペイロードでは `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        access_program: Option<String>,
        /// provider が終端で usage を報告したか。`false` のとき上の token counts は
        /// 未報告を表す代替のゼロで、実測ゼロではない。課金・文脈量の確定に使ってはならない。
        /// 旧形式ペイロードでは報告済みとして読む。
        #[serde(
            default = "usage_reported_default",
            skip_serializing_if = "is_usage_reported"
        )]
        usage_reported: bool,
        /// Cursor の開始済み attempt の通信計測。他 provider と旧形式ペイロードでは `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor_transport: Option<CursorTransportObservation>,
        /// The streamed generation observation of this attempt, when one was made.
        /// Non-streaming attempts and old payloads have `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<GenerationObservation>,
    },
    /// 完了した attempt の prompt cache 再利用を直近 attempt と比較した。
    ///
    /// cache 観測が有効な attempt について、同じ attempt の
    /// `RequestCompleted` の直前に 1 回だけ発行される。`cache_read_tokens`
    /// は `RequestCompleted` と同値の観測用複製であり、集計に合算しない。
    CacheReuseObserved {
        /// attempt 相関用の request ID。
        request_id: String,
        /// キャッシュ読み取りトークン数。
        cache_read_tokens: u64,
        /// 比較対象との照合結果。
        comparison: CacheComparison,
        /// 観測相関用の実行 ID。
        #[serde(default)]
        run_id: Option<String>,
        /// 呼び出しの目的。新しい診断は Agent 要求だけに付く。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        purpose: Option<RequestPurpose>,
        /// 送信時の入力診断と実測 retention を合わせた最終診断。Agent 要求だけ。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diagnosis: Option<crate::cache_diagnosis::CacheMissDiagnosis>,
    },
    /// リクエスト attempt が失敗して終了した。
    ///
    /// 失敗の種類は型付き分類で表す。エラーレスポンス本文などの詳細は
    /// `detail` に秘匿化・切り詰め済みの文字列としてのみ載せ、credential は
    /// **含めない** (ADR 0030)。
    RequestFailed {
        /// attempt 相関用の request ID。
        request_id: String,
        /// プロバイダ識別子。
        provider: String,
        /// routing の provider profile 名 (不明なら `None`)。
        profile: Option<String>,
        /// wire プロトコル識別子。
        protocol: String,
        /// モデル識別子。
        model: String,
        /// ストリーミング attempt かどうか。
        streaming: bool,
        /// attempt 開始 (送信直前) から失敗までの経過時間 (ミリ秒)。
        duration_ms: u64,
        /// 型付き失敗分類。
        failure: ProviderFailureKind,
        /// 観測相関用の実行 ID。
        ///
        /// イベント発生元 agent run の ID。v0.1 で保存された旧形式ペイロード
        /// はこのフィールドを持たないため、欠落時は `None` として読む。
        #[serde(default)]
        run_id: Option<String>,
        /// 呼び出しの目的。observation context を持たない呼び出しと旧形式
        /// ペイロードでは `None`。
        #[serde(default)]
        purpose: Option<RequestPurpose>,
        /// 秘匿化済みで [`REQUEST_FAILED_DETAIL_MAX_BYTES`] 以下に切り詰めた
        /// 失敗の詳細 (HTTP エラー本文など)。詳細を持たない失敗と旧形式
        /// ペイロードでは `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        /// Cursor の開始済み attempt の、失敗時点までの通信計測。他 provider と旧形式ペイロードでは `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor_transport: Option<CursorTransportObservation>,
    },
    /// 失敗によりプロバイダプロファイル (またはその 1 モデル) が一定期間
    /// routing の候補から外された。
    CooldownStarted {
        /// 止めたプロバイダプロファイル名。
        profile: String,
        /// 止めた実モデル ID。プロファイル全体を止めた場合は `None`。
        model: Option<String>,
        /// 止めた範囲を速度・Daybreak まで絞った場合の属性 (`fast`、`blue`、`fast+blue` など)。
        /// profile・モデル単位で止めた場合と旧形式ペイロードでは `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attributes: Option<String>,
        /// クールダウンの原因となった失敗分類。
        failure: ProviderFailureKind,
        /// クールダウンの長さ (ミリ秒)。runtime の再構成まで続く場合は `None`。
        cooldown_ms: Option<u64>,
        /// 失敗が起きた実行 ID (把握している場合のみ)。
        run_id: Option<String>,
    },
    /// routing の fallback 選択境界)でフォールバック先が選択された。
    ///
    /// 候補順序や retry/fallback policy 自体は変化させず、選択の観測のみを
    /// 行う。失敗した元 attempt との相関は `request_id` (attempt の request
    /// ID を呼び出し側が把握している場合) と `session_id` / `logical_model`
    /// で保持する。
    FallbackTriggered {
        /// 失敗したプロバイダプロファイル名。
        from_provider: String,
        /// 失敗した attempt の実モデル ID。
        ///
        /// v0.1 で保存された旧形式ペイロードはこのフィールドを持たないため、
        /// 欠落時は `None` として読む。
        #[serde(default)]
        from_model: Option<String>,
        /// 失敗した attempt の速度・Daybreak (標準・Off と旧形式ペイロードでは `None`)。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_attributes: Option<String>,
        /// 選択されたフォールバック先プロバイダプロファイル名。
        to_provider: String,
        /// フォールバック先の実モデル ID。
        to_model: String,
        /// フォールバック先の速度・Daybreak (標準・Off と旧形式ペイロードでは `None`)。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_attributes: Option<String>,
        /// 元の論理モデル名。
        logical_model: String,
        /// 障害が発生したセッションの ID。
        session_id: String,
        /// 元 attempt の失敗分類。
        failure: ProviderFailureKind,
        /// 失敗した元 attempt の request ID (把握している場合のみ)。
        request_id: Option<String>,
        /// 送信前に設定を拒否した member を飛ばしたときの、利用者に見せる理由
        /// (`unsupported: ...`、秘匿情報除去済み)。それ以外と旧形式ペイロードでは `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
}

/// フォールバック前後での変化軸の分類。
///
/// [`ProviderEvent::FallbackTriggered`] の診断用であり、失敗前後の
/// (プロファイル, 実モデル) 組を比較してどの軸で切替が起きたかを表す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackAxis {
    /// プロファイルのみが変わった (同一実モデルのまま別プロファイルへ切替)。
    Provider,
    /// 実モデルのみが変わった (同一プロファイル内で別モデルへ切替)。
    Model,
    /// プロファイルと実モデルの両方が変わった。
    Both,
}

impl FallbackAxis {
    /// フォールバック前後の (プロファイル, 実モデル) 組から変化軸を分類する。
    ///
    /// プロファイルが同一ならモデル軸の変化として分類する。同一プロファイルで
    /// 同一実モデルへの再選択はフォールバックとして発生しないため、その退化
    /// ケースもモデル軸に含まれる。
    pub fn classify(
        from_profile: &str,
        from_model: &str,
        to_profile: &str,
        to_model: &str,
    ) -> Self {
        if from_profile == to_profile {
            Self::Model
        } else if from_model == to_model {
            Self::Provider
        } else {
            Self::Both
        }
    }
}

/// 障害に関するイベント。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload")]
pub enum FaultEvent {
    /// 購読者が取りこぼした。
    SubscriberLagged {
        /// 取りこぼした購読者の ID。
        subscriber_id: u64,
        /// 取りこぼしたイベント数。
        skipped: u64,
    },
    /// ADR 0010（失敗は静かにしない）に基づくスキル診断。
    ///
    /// `detail` には識別子と理由だけを含め、スキルプロンプト本文は含めない。
    SkillDiagnostic {
        /// 診断の種別。
        kind: SkillDiagnosticKind,
        /// 診断対象のスキル名。
        skill: String,
        /// スキルの適用スコープ。
        scope: String,
        /// 診断の詳細（識別子と理由のみ）。
        detail: String,
    },
}

/// スキル診断の種別。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillDiagnosticKind {
    /// スキルの発見に失敗した。
    DiscoveryError,
    /// スキルの検証に失敗した。
    ValidationError,
    /// スキルが別スコープのスキルに隠された。
    Shadowed,
}

/// エージェント間で配送されるメッセージ封筒です。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentMessage {
    /// メッセージ識別子。
    pub message_id: String,
    /// 送信側エージェント実行の識別子。
    pub sender_run_id: String,
    /// 受信側エージェント実行の識別子。
    pub recipient_run_id: String,
    /// メッセージ種別。`Reply` は `reply_to` による相関を意味します。
    pub kind: AgentMessageKind,
    /// メッセージ本文。
    pub content: String,
    /// `kind` が [`AgentMessageKind::Reply`] のときの相関元メッセージ識別子。
    pub reply_to: Option<String>,
}

/// エージェント間メッセージの種別です。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMessageKind {
    /// 相関しない一方向の送信です。
    Send,
    /// [`AgentMessage::reply_to`] で先行メッセージと相関する返信です。
    Reply,
    /// 実行中の受信者へ割り込む指示です。
    Steering,
}

/// 配信時点で確定する受信側での扱いです。
///
/// 受信者の位相と送受信者の関係から配信時に決定されます。`Wake` は受信者が
/// 待機中（[`AgentRunPhase::Waiting`]）のため実行を再開させる扱い、`Steering`
/// は送信者が受信者の親であり受信者がターン中のため次回 loop-top で注入する
/// 扱い、`Aside` は受信者のステップ境界まで保留する扱いを意味します。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryDisposition {
    /// 受信者がターン中のため次回 loop-top で注入します。
    Steering,
    /// 受信者のステップ境界まで保留します。
    Aside,
    /// 受信者が待機中のため実行を再開させます。
    Wake,
    /// 保存された受信者の実行を復元して配送します。
    Restored,
    /// Held for a finished or stopped recipient until it is resumed.
    Held,
}

/// エージェント間メッセージの配送に関するイベントです。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload")]
pub enum AgentMessageEvent {
    /// メッセージが受信者へ配送された。
    Delivered {
        /// 配送されたメッセージ封筒。
        message: AgentMessage,
        /// 配信時に決定された受信側での扱い。
        disposition: DeliveryDisposition,
    },
}

/// コンテキスト圧縮の発火理由です。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionReason {
    /// しきい値超過による自動発火です。
    Automatic,
    /// 利用者による明示発火です。
    Manual,
    /// エージェント判断による発火です。
    Agent,
    /// 別のモデルへの切り替えに合わせた要約し直しまたは圧縮です (ADR 0030)。
    ModelSwitch,
    /// 入力待ちの間に prompt cache が切れる前に先回りした圧縮です。
    /// `delay_minutes` は発火に使った有効時間 (設定値) で、実測の待機時間ではありません。
    /// `threshold_percent` は発火に使ったコンテキスト使用率の閾値です。
    Idle {
        /// 発火に使った有効時間 (分、設定値)。
        delay_minutes: u32,
        /// 発火に使った使用率の閾値 (%)。
        threshold_percent: u32,
    },
}

/// Provenance of the context window used for compaction.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowSource {
    Override,
    Catalog,
    #[default]
    Default,
}

/// The actual compaction path, not a model-name heuristic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompactionMode {
    Official,
    ModelSummary,
    Structural,
}

/// Maximum UTF-8 bytes in one live summary delta.
pub const COMPACTION_DELTA_MAX_BYTES: usize = 4096;

/// コンテキスト圧縮に関するイベントです。
///
/// 圧縮はトランスクリプトの語彙を差し替えるため、リプレイ時には
/// `compacted_range` で示した範囲を `summary` で置き換えて読む。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload")]
pub enum CompactionEvent {
    /// Live-only summary text. Deltas are at most 4096 UTF-8 bytes.
    /// Revisions start at 1 per attempt; a new attempt discards prior text.
    Progress {
        run_id: String,
        operation_id: String,
        mode: CompactionMode,
        attempt: u64,
        revision: u64,
        delta: String,
    },
    /// Live-only failure/cancellation, including dropped preparation futures.
    Aborted {
        run_id: String,
        operation_id: String,
    },
    /// コンテキスト圧縮が完了した。
    Compacted {
        /// Empty only in rows stored before operations had ids (#2142): such a row names no
        /// operation. New events always carry one.
        #[serde(default)]
        operation_id: String,
        /// 圧縮を実行した agent run の ID。
        run_id: String,
        /// 圧縮の発火理由。
        reason: CompactionReason,
        /// 発火しきい値 (0.0..=1.0 のトークン使用率)。
        threshold: f64,
        /// コンテキストウィンドウのトークン数。
        context_window_tokens: u64,
        #[serde(default)]
        window_source: WindowSource,
        /// 圧縮前の推定トークン数。
        estimated_tokens_before: u64,
        /// 圧縮後の推定トークン数。
        estimated_tokens_after: u64,
        /// 圧縮対象範囲の開始位置 (包含)。
        compacted_range_start: usize,
        /// 圧縮対象範囲の終了位置 (排他)。
        compacted_range_end: usize,
        /// 圧縮前状態を復元できる checkpoint の ID。
        checkpoint_id: String,
        /// 圧縮で生成された要約。
        summary: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answered_question(origin: Option<AnswerOrigin>) -> UserQuestion {
        UserQuestion {
            responder: None,
            routing_revision: 0,
            management_revision: None,
            id: "question-1".into(),
            run_id: "run-child".into(),
            root_run_id: "run-root".into(),
            root_name: "orchestrator".into(),
            recipient_run_ids: Vec::new(),
            group_id: "qgroup-g".into(),
            group_title: "API choice".into(),
            group_index: 0,
            group_size: 1,
            created_at_ns: 0,
            heading: "API".into(),
            body: "Which API?".into(),
            options: Vec::new(),
            blocking: true,
            answer: Some("Use A".into()),
            answer_origin: origin,
            cancelled: false,
        }
    }

    #[test]
    fn answer_message_tells_a_parent_agent_answer_from_a_host_answer() {
        let host = answered_question(Some(AnswerOrigin::Host {
            channel: Default::default(),
        }))
        .answer_message()
        .unwrap();
        let parent = answered_question(Some(AnswerOrigin::ParentAgent {
            answered_by_run_id: "run-parent".into(),
        }))
        .answer_message()
        .unwrap();
        assert_eq!(
            host,
            "[user-answer id=question-1]\nQuestions: API choice\nQuestion 1/1 (API): Which API?\nAnswer: Use A"
        );
        assert_eq!(
            parent,
            "[parent-answer id=question-1 from=run-parent]\nQuestions: API choice\nQuestion 1/1 (API): Which API?\nAnswer: Use A"
        );
    }

    #[test]
    fn answers_without_a_recorded_origin_use_the_user_message_form() {
        let unknown = answered_question(None);
        assert_eq!(unknown.answer_origin, None);
        assert_eq!(
            unknown.answer_message(),
            answered_question(Some(AnswerOrigin::Host {
                channel: Default::default()
            }))
            .answer_message()
        );
    }

    #[test]
    fn a_record_written_before_groups_does_not_decode() {
        let before_groups = serde_json::json!({
            "id":"question-1", "run_id":"run-child", "root_run_id":"run-root",
            "root_name":"orchestrator", "title":"Which API?", "options":[],
            "blocking":true, "answer":"Use A"
        });
        assert!(serde_json::from_value::<UserQuestion>(before_groups).is_err());
    }

    fn prompt(heading: &str) -> QuestionPrompt {
        QuestionPrompt {
            heading: heading.into(),
            body: format!("{heading}?"),
            options: Vec::new(),
            blocking: true,
        }
    }

    #[test]
    fn new_group_numbers_slots_and_shares_group_identity() {
        let questions = UserQuestion::new_group(
            "abc123",
            "run-1",
            "run-1",
            "chat:Worker:t",
            "Plan the release",
            7,
            vec![prompt("env"), prompt("notice")],
        );
        assert_eq!(
            questions.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(),
            ["question-abc123-0", "question-abc123-1"]
        );
        assert!(questions.iter().all(|q| q.group_id == "qgroup-abc123"
            && q.group_size == 2
            && q.created_at_ns == 7
            && q.group_title == "Plan the release"));
        assert_eq!(
            UserQuestion::group_id_prefix(&questions[0].group_id).as_deref(),
            Some("question-abc123-")
        );
        assert_eq!(UserQuestion::group_id_prefix("question-abc123-"), None);
        assert_eq!(UserQuestion::group_id_prefix("qgroup-a%"), None);
    }

    #[test]
    fn only_whole_groups_are_assembled_and_the_rest_is_reported() {
        let whole =
            UserQuestion::new_group("aaa", "r", "r", "n", "A", 1, vec![prompt("1"), prompt("2")]);
        let mut torn =
            UserQuestion::new_group("bbb", "r", "r", "n", "B", 2, vec![prompt("1"), prompt("2")]);
        let missing = torn.remove(1);
        let single = UserQuestion::new_single("ccc", "r", "r", "n", "C", vec![], true);
        let groups = QuestionGroups::assemble([
            whole[1].clone(),
            torn[0].clone(),
            whole[0].clone(),
            single.clone(),
        ]);
        assert_eq!(groups.complete.len(), 2);
        assert_eq!(groups.complete[0][0].id, whole[0].id);
        assert_eq!(groups.complete[0][1].id, whole[1].id);
        assert_eq!(groups.complete[1][0].id, single.id);
        assert_eq!(groups.incomplete, vec![torn[0].id.clone()]);
        assert_ne!(missing.id, torn[0].id);
    }

    #[test]
    fn serde_round_trip_preserves_every_variant() {
        let cases: Vec<(&'static str, EventKind)> = vec![
            (
                "Lifecycle",
                LifecycleEvent::HostInputDelivered {
                    run_id: "run-1".into(),
                    prompt_id: "prompt-1".into(),
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::HostInputDropped {
                    run_id: "run-1".into(),
                    prompt_id: "prompt-2".into(),
                    reason: Some("run_ended".into()),
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::HostInputUnknown {
                    run_id: "run-1".into(),
                    prompt_id: "prompt-3".into(),
                    reason: None,
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::HarnessNoticeDelivered {
                    run_id: "run-1".into(),
                    notification_id: "pr-notice-1".into(),
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::Started {
                    session_id: "session-1".into(),
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::Delegated {
                    session_id: "session-1".into(),
                    target: "worker-1".into(),
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::BackgroundTaskStarted {
                    task_id: "task-1".into(),
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::BackgroundTaskCompleted {
                    task_id: "task-1".into(),
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::BackgroundTaskCancelled {
                    task_id: "task-1".into(),
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::AgentRunStateChanged {
                    run_id: "run-1".into(),
                    from: AgentRunPhase::Running,
                    to: AgentRunPhase::Error,
                    reason: Some("boom".into()),
                    waiting: None,
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::Completed {
                    session_id: "session-1".into(),
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::Failed {
                    session_id: "session-1".into(),
                    reason: "boom".into(),
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::RoutingDecision {
                    shape: "Direct".into(),
                    reason: "direct-keyword".into(),
                    source: RoutingSource::LocalRule {
                        rule: "direct-keyword:direct".into(),
                    },
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::RoutingDecision {
                    shape: "Coordinated".into(),
                    reason: "model reclassified".into(),
                    source: RoutingSource::Model {
                        model: "kimi-k3".into(),
                    },
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::EscalationRequested {
                    source_run_id: "direct-run-1".into(),
                    new_run_id: "orchestrator-run-1".into(),
                    summary: EscalationMemoSummary {
                        original_request: "Implement feature".into(),
                        escalation_reason: "Direct run needs orchestration".into(),
                        files_touched: vec!["src/main.rs".into()],
                        blockers: vec!["Repeated edit failure".into()],
                        suggested_next: "Review the implementation plan".into(),
                    },
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::EscalationProposed {
                    run_id: "direct-run-1".into(),
                    trigger: EscalationTrigger::ConsecutiveEditFailures { count: 3 },
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::EscalationProposed {
                    run_id: "direct-run-1".into(),
                    trigger: EscalationTrigger::RepeatedFileRewrite {
                        path: "src/main.rs".into(),
                        count: 4,
                    },
                }
                .into(),
            ),
            (
                "Lifecycle",
                LifecycleEvent::EscalationProposed {
                    run_id: "direct-run-1".into(),
                    trigger: EscalationTrigger::ToolCallThreshold { count: 20 },
                }
                .into(),
            ),
            (
                "Message",
                MessageEvent::MessageDelta {
                    delta: "he".into(),
                    run_id: Some("run-1".into()),
                }
                .into(),
            ),
            (
                "Message",
                MessageEvent::ReasoningDelta {
                    delta: "thinking".into(),
                    run_id: None,
                }
                .into(),
            ),
            (
                "Tool",
                ToolEvent::ToolStarted {
                    input: None,
                    tool_name: "read".into(),
                    call_id: "call-1".into(),
                    run_id: None,
                    parent_call_id: None,
                }
                .into(),
            ),
            (
                "Tool",
                ToolEvent::ToolCompleted {
                    output: None,
                    tool_name: "read".into(),
                    call_id: "call-1".into(),
                    is_error: true,
                    detail: None,
                    run_id: None,
                    parent_call_id: None,
                }
                .into(),
            ),
            (
                "Usage",
                UsageEvent::Usage {
                    provider: "anthropic".into(),
                    model: "kimi-k3".into(),
                    input_tokens: 10,
                    output_tokens: 20,
                    cache_read_tokens: 30,
                    cache_write_tokens: 40,
                }
                .into(),
            ),
            (
                "Usage",
                UsageEvent::CacheStats {
                    provider: "anthropic".into(),
                    model: "kimi-k3".into(),
                    cache_hits: 3,
                    cache_misses: 4,
                }
                .into(),
            ),
            (
                "Provider",
                ProviderEvent::ProviderFallback {
                    from_provider: "anthropic".into(),
                    to_provider: "openai".into(),
                    reason: "timeout".into(),
                }
                .into(),
            ),
            (
                "Fault",
                FaultEvent::SubscriberLagged {
                    subscriber_id: 7,
                    skipped: 12,
                }
                .into(),
            ),
            (
                "Fault",
                FaultEvent::SkillDiagnostic {
                    kind: SkillDiagnosticKind::Shadowed,
                    skill: "demo".to_owned(),
                    scope: "repo".to_owned(),
                    detail: "repo overrides user".to_owned(),
                }
                .into(),
            ),
        ];

        for (category, kind) in cases {
            let event = Event::new(kind);
            let json = serde_json::to_string(&event).expect("serialize Event");
            let restored: Event = serde_json::from_str(&json).expect("deserialize Event");
            assert_eq!(event, restored, "round-trip mismatch: category={category}");

            let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
            // Event の kind フィールドの中に EventKind の隣接タグ
            // オブジェクト（{"kind", "payload"}）がネストするため、
            // 外側タグは value["kind"]["kind"] となる。
            assert_eq!(
                value["kind"]["kind"], category,
                "outer tag mismatch: category={category}"
            );
            assert_eq!(
                event.kind.subkind_name(),
                value["kind"]["payload"]["kind"].as_str().unwrap_or(""),
                "subkind must be the serialized inner tag: category={category}"
            );
            // 内側 enum レベルの隣接タグ（{"kind", "payload"}）
            assert!(
                value["kind"]["payload"]["kind"].is_string(),
                "inner tag missing: category={category}"
            );
            assert!(
                value["kind"]["payload"]["payload"].is_object(),
                "inner payload missing: category={category}"
            );
        }
    }

    // Given: a skill diagnostic describing a shadowed skill.
    // When: the event is serialized to JSON.
    // Then: the diagnostic kind is serialized as the snake_case value "shadowed".
    #[test]
    fn skill_diagnostic_serializes_kind_as_snake_case() {
        let event = Event::new(FaultEvent::SkillDiagnostic {
            kind: SkillDiagnosticKind::Shadowed,
            skill: "demo".to_owned(),
            scope: "repo".to_owned(),
            detail: "repo overrides user".to_owned(),
        });

        let json = serde_json::to_string(&event).expect("serialize Event");
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");

        assert_eq!(value["kind"]["payload"]["payload"]["kind"], "shadowed");
    }

    // Given: Running から Error へ遷移し理由を持つエージェント実行状態変化イベント。
    // When: Event を JSON 文字列へシリアライズして復元する。
    // Then: 元のイベントと等しく、隣接タグ "AgentRunStateChanged" を保つ。
    #[test]
    fn agent_run_state_changed_round_trips_with_error_reason() {
        let event = Event::new(LifecycleEvent::AgentRunStateChanged {
            run_id: "run-1".to_string(),
            from: AgentRunPhase::Running,
            to: AgentRunPhase::Error,
            reason: Some("boom".to_string()),
            waiting: None,
        });

        let json = serde_json::to_string(&event).expect("serialize Event");
        let restored: Event = serde_json::from_str(&json).expect("deserialize Event");
        assert_eq!(event, restored);

        let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(
            value["kind"]["payload"]["kind"], "AgentRunStateChanged",
            "inner tag mismatch"
        );
    }

    // Given: 5 種の待機理由を持つ Waiting 遷移イベント。
    // When: Event を JSON にして復元する。
    // Then: 理由ごとに元と等しく、`reason` は空のまま型付き理由だけが運ばれる。
    #[test]
    fn waiting_transition_round_trips_every_cause() {
        let causes = [
            WaitingCause::WaitTool {
                call_id: Some("call-1".into()),
                explicit: true,
                mode: WaitingMode::All,
                runs: vec![
                    WaitingRun {
                        run_id: "run-1".into(),
                        relation: WaitingRelation::Parent,
                    },
                    WaitingRun {
                        run_id: "run-3".into(),
                        relation: WaitingRelation::Child,
                    },
                ],
            },
            WaitingCause::WaitTool {
                call_id: None,
                explicit: false,
                mode: WaitingMode::Any,
                runs: Vec::new(),
            },
            WaitingCause::Delegates {
                delegates: vec![WaitingDelegate {
                    call_id: "call-2".into(),
                    run_id: "run-4".into(),
                }],
            },
            WaitingCause::BlockingQuestions,
            WaitingCause::TurnCompleted,
            WaitingCause::InputBoundary,
        ];
        for cause in causes {
            let event = Event::new(LifecycleEvent::AgentRunStateChanged {
                run_id: "run-2".into(),
                from: AgentRunPhase::Running,
                to: AgentRunPhase::Waiting,
                reason: None,
                waiting: Some(cause.clone()),
            });

            let json = serde_json::to_string(&event).expect("serialize Event");
            let restored: Event = serde_json::from_str(&json).expect("deserialize Event");

            assert_eq!(event, restored, "{cause:?}");
            let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
            let payload = &value["kind"]["payload"]["payload"];
            assert!(payload["reason"].is_null());
            assert!(payload["waiting"]["kind"].is_string());
        }
    }

    // Given: 型付き理由を持たない遷移 (Waiting 以外) と、理由導入前に保存された Waiting。
    // When: シリアライズ/デシリアライズする。
    // Then: `waiting` は出力に現れず、欠落した旧イベントは `None` (未記録) として読める。
    #[test]
    fn missing_waiting_field_reads_as_unrecorded_and_none_is_not_written() {
        let event = Event::new(LifecycleEvent::AgentRunStateChanged {
            run_id: "run-1".into(),
            from: AgentRunPhase::Waiting,
            to: AgentRunPhase::Running,
            reason: None,
            waiting: None,
        });
        let json = serde_json::to_string(&event).expect("serialize Event");
        let mut value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert!(
            value["kind"]["payload"]["payload"]
                .as_object()
                .expect("fields")
                .get("waiting")
                .is_none()
        );

        value["kind"]["payload"]["payload"]["to"] = serde_json::json!("Waiting");
        let restored: Event = serde_json::from_value(value).expect("old Waiting event");
        match restored.kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                to: AgentRunPhase::Waiting,
                waiting: None,
                ..
            }) => {}
            other => panic!("unexpected {other:?}"),
        }
    }

    // Given: 理由を持たないバックグラウンドタスクのキャンセルイベント。
    // When: Event を JSON 文字列へシリアライズして復元する。
    // Then: 元のイベントと等しく、隣接タグ "BackgroundTaskCancelled" を保つ。
    #[test]
    fn background_task_cancelled_round_trips() {
        let event = Event::new(LifecycleEvent::BackgroundTaskCancelled {
            task_id: "task-1".to_string(),
        });

        let json = serde_json::to_string(&event).expect("serialize Event");
        let restored: Event = serde_json::from_str(&json).expect("deserialize Event");
        assert_eq!(event, restored);

        let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(
            value["kind"]["payload"]["kind"], "BackgroundTaskCancelled",
            "inner tag mismatch"
        );
    }

    // Given: LocalRule を source に持つ RoutingDecision ライフサイクルイベント。
    // When: EventKind として JSON 値へシリアライズして復元する。
    // Then: Lifecycle / RoutingDecision / RoutingSource の隣接タグが二重に
    //       ネストした wire 形状を保ち、往復前後で等しい。
    #[test]
    fn routing_decision_round_trips_with_nested_adjacent_tags() {
        let kind = EventKind::Lifecycle(LifecycleEvent::RoutingDecision {
            shape: "Direct".into(),
            reason: "direct-keyword".into(),
            source: RoutingSource::LocalRule {
                rule: "direct-keyword:direct".into(),
            },
        });

        let value = serde_json::to_value(&kind).expect("serialize EventKind");
        assert_eq!(
            value,
            serde_json::json!({
                "kind": "Lifecycle",
                "payload": {
                    "kind": "RoutingDecision",
                    "payload": {
                        "shape": "Direct",
                        "reason": "direct-keyword",
                        "source": {
                            "kind": "LocalRule",
                            "payload": {"rule": "direct-keyword:direct"}
                        }
                    }
                }
            })
        );

        let restored: EventKind = serde_json::from_value(value).expect("deserialize EventKind");
        assert_eq!(kind, restored);
    }

    // Given: AgentRunPhase の全 6 位相。
    // When: 各位相を JSON 文字列へシリアライズして復元する。
    // Then: いずれの位相も往復前後で等しい。
    #[test]
    fn agent_run_phase_round_trips_every_variant() {
        let phases = [
            AgentRunPhase::Pending,
            AgentRunPhase::Running,
            AgentRunPhase::Waiting,
            AgentRunPhase::Stopped,
            AgentRunPhase::Done,
            AgentRunPhase::Error,
        ];

        for phase in phases {
            let json = serde_json::to_string(&phase).expect("serialize AgentRunPhase");
            let restored: AgentRunPhase =
                serde_json::from_str(&json).expect("deserialize AgentRunPhase");
            assert_eq!(phase, restored, "round-trip mismatch: {json}");
        }
    }

    #[test]
    fn approval_requested_uses_nested_adjacent_tags() {
        let event = Event::new(ToolEvent::ApprovalRequested {
            correlation: None,
            tool_name: "shell".into(),
            call_id: "c1".into(),
            input: None,
        });
        let json = serde_json::to_string(&event).expect("JSONへ変換できる");
        let restored: Event = serde_json::from_str(&json).expect("JSONから復元できる");
        assert_eq!(event, restored);
        let value: serde_json::Value = serde_json::from_str(&json).expect("JSONを読み取れる");

        assert_eq!(
            value["kind"],
            serde_json::json!({
                "kind": "Tool",
                "payload": {
                    "kind": "ApprovalRequested",
                    "payload": {"tool_name": "shell", "call_id": "c1", "input": null}
                }
            })
        );
    }

    #[test]
    fn approval_resolved_round_trips_with_nested_adjacent_tags() {
        let event = Event::new(ToolEvent::ApprovalResolved {
            correlation: None,
            call_id: "c1".into(),
            approved: true,
        });
        let json = serde_json::to_string(&event).expect("JSONへ変換できる");

        let restored: Event = serde_json::from_str(&json).expect("JSONから復元できる");

        assert_eq!(event, restored);
        let value: serde_json::Value = serde_json::from_str(&json).expect("JSONを読み取れる");
        assert_eq!(
            value["kind"]["payload"],
            serde_json::json!({
                "kind": "ApprovalResolved",
                "payload": {"call_id": "c1", "approved": true}
            })
        );
    }

    #[test]
    fn execution_denied_uses_nested_adjacent_tags() {
        let event = Event::new(ToolEvent::ExecutionDenied {
            tool_name: "shell".into(),
            call_id: "c1".into(),
            reason: "policy".into(),
        });
        let json = serde_json::to_string(&event).expect("JSONへ変換できる");
        let restored: Event = serde_json::from_str(&json).expect("JSONから復元できる");
        assert_eq!(event, restored);
        let value: serde_json::Value = serde_json::from_str(&json).expect("JSONを読み取れる");

        assert_eq!(
            value["kind"]["payload"],
            serde_json::json!({
                "kind": "ExecutionDenied",
                "payload": {
                    "tool_name": "shell",
                    "call_id": "c1",
                    "reason": "policy"
                }
            })
        );
    }

    // Given: detail メタデータ付きと detail なしの ToolCompleted イベント。
    // When: Event を JSON 文字列へシリアライズして復元する。
    // Then: いずれも往復前後で等しく、detail の有無が保存される。
    #[test]
    fn tool_completed_round_trips_with_and_without_detail() {
        let cases = [
            Event::new(ToolEvent::ToolCompleted {
                output: None,
                tool_name: "read".into(),
                call_id: "call-1".into(),
                is_error: false,
                detail: Some(serde_json::json!({ "request_id": "req-1" })),
                run_id: None,
                parent_call_id: None,
            }),
            Event::new(ToolEvent::ToolCompleted {
                output: None,
                tool_name: "read".into(),
                call_id: "call-1".into(),
                is_error: true,
                detail: None,
                run_id: None,
                parent_call_id: None,
            }),
        ];

        for event in cases {
            let json = serde_json::to_string(&event).expect("JSONへ変換できる");
            let restored: Event = serde_json::from_str(&json).expect("JSONから復元できる");
            assert_eq!(event, restored, "round-trip mismatch: {json}");
        }
    }

    #[test]
    fn tool_payload_round_trip_preserves_input_and_output() {
        // Given: persisted tool payloads containing input or output.
        let cases = [
            serde_json::json!({"kind": "ToolStarted", "payload": {
                "tool_name": "read", "call_id": "c1", "run_id": "r1",
                "input": {"path": "sample.txt"}
            }}),
            serde_json::json!({"kind": "ToolCompleted", "payload": {
                "tool_name": "read", "call_id": "c1", "run_id": "r1",
                "is_error": false, "output": "本文\n", "detail": {"bytes": 7}
            }}),
        ];
        for expected in cases {
            // When: the persisted payload is decoded and encoded again.
            let event: ToolEvent = serde_json::from_value(expected.clone()).unwrap();
            let restored = serde_json::to_value(event).unwrap();
            // Then: input/output and existing metadata survive unchanged.
            assert_eq!(restored, expected);
        }
    }

    #[test]
    fn legacy_tool_payload_defaults_and_omits_input_and_output() {
        // Given: old payloads with run attribution but no input/output.
        let cases = [
            serde_json::json!({"kind": "ToolStarted", "payload": {
                "tool_name": "read", "call_id": "c1", "run_id": "r1"
            }}),
            serde_json::json!({"kind": "ToolCompleted", "payload": {
                "tool_name": "read", "call_id": "c1", "run_id": "r1",
                "is_error": false, "detail": {"bytes": 7}
            }}),
        ];
        for legacy in cases {
            // When: decoding the persisted payload.
            let restored: ToolEvent = serde_json::from_value(legacy.clone()).unwrap();
            // Then: missing content defaults to None and is omitted on write.
            match &restored {
                ToolEvent::ToolStarted { input, .. } => assert_eq!(input, &None),
                ToolEvent::ToolCompleted { output, .. } => assert_eq!(output, &None),
                other => panic!("unexpected tool event: {other:?}"),
            }
            assert_eq!(serde_json::to_value(restored).unwrap(), legacy);
        }
    }

    #[test]
    fn parent_call_id_is_optional_in_tool_payloads() {
        // Given: parent_call_id を持たない旧形式のペイロードと、持つペイロード。
        let legacy = [
            serde_json::json!({"kind": "ToolStarted", "payload": {
                "tool_name": "read", "call_id": "c1/0", "run_id": "r1"
            }}),
            serde_json::json!({"kind": "ToolCompleted", "payload": {
                "tool_name": "read", "call_id": "c1/0", "run_id": "r1", "is_error": false
            }}),
        ];
        // When/Then: 旧形式は None として読め、書き戻しでも項目を出さない。
        for payload in legacy {
            let event: ToolEvent = serde_json::from_value(payload).unwrap();
            match &event {
                ToolEvent::ToolStarted { parent_call_id, .. }
                | ToolEvent::ToolCompleted { parent_call_id, .. } => {
                    assert_eq!(parent_call_id, &None)
                }
                other => panic!("unexpected tool event: {other:?}"),
            }
            assert!(
                serde_json::to_value(event).unwrap()["payload"]
                    .get("parent_call_id")
                    .is_none()
            );
        }
        // When/Then: 値を持つペイロードは往復で保持される。
        let child = serde_json::json!({"kind": "ToolStarted", "payload": {
            "tool_name": "read", "call_id": "c1/0", "run_id": "r1", "parent_call_id": "c1"
        }});
        let event: ToolEvent = serde_json::from_value(child.clone()).unwrap();
        assert_eq!(serde_json::to_value(event).unwrap(), child);
    }

    // Given: detail フィールドを含まない旧形式の ToolCompleted ペイロード (v0.1 で保存された JSON)。
    // When: 旧形式 JSON をデシリアライズする。
    // Then: detail が None として復元され、SCHEMA_VERSION 1 のまま読み続けられる。
    #[test]
    fn tool_completed_legacy_payload_without_detail_deserializes() {
        let legacy = r#"{
            "meta": {
                "schema_version": 1,
                "monotonic": {"secs": 0, "nanos": 0},
                "wall_clock": {"secs_since_epoch": 0, "nanos_since_epoch": 0}
            },
            "kind": {
                "kind": "Tool",
                "payload": {
                    "kind": "ToolCompleted",
                    "payload": {
                        "tool_name": "read",
                        "call_id": "call-1",
                        "is_error": false
                    }
                }
            }
        }"#;

        let restored: Event = serde_json::from_str(legacy).expect("旧形式 JSON から復元できる");

        assert_eq!(
            restored.kind,
            EventKind::Tool(ToolEvent::ToolCompleted {
                output: None,
                tool_name: "read".into(),
                call_id: "call-1".into(),
                is_error: false,
                detail: None,
                run_id: None,
                parent_call_id: None,
            })
        );
    }

    #[test]
    fn message_delta_legacy_payload_without_run_id_deserializes() {
        // Given: a v0.1 payload without attribution.
        let legacy = r#"{
            "meta": {
                "schema_version": 1,
                "monotonic": {"secs": 0, "nanos": 0},
                "wall_clock": {"secs_since_epoch": 0, "nanos_since_epoch": 0}
            },
            "kind": {"kind":"Message","payload":{"kind":"MessageDelta","payload":{"delta":"hi"}}}
        }"#;

        // When: the legacy event is decoded.
        let restored: Event = serde_json::from_str(legacy).expect("legacy event decodes");

        // Then: attribution defaults to None.
        assert_eq!(restored.meta.schema_version, SCHEMA_VERSION);
        assert_eq!(
            restored.kind,
            EventKind::Message(MessageEvent::MessageDelta {
                delta: "hi".into(),
                run_id: None,
            })
        );
    }

    #[test]
    fn reasoning_delta_legacy_payload_without_run_id_deserializes() {
        // Given: a v0.1 payload without attribution.
        let legacy = r#"{
            "meta": {
                "schema_version": 1,
                "monotonic": {"secs": 0, "nanos": 0},
                "wall_clock": {"secs_since_epoch": 0, "nanos_since_epoch": 0}
            },
            "kind": {"kind":"Message","payload":{"kind":"ReasoningDelta","payload":{"delta":"hi"}}}
        }"#;

        // When: the legacy event is decoded.
        let restored: Event = serde_json::from_str(legacy).expect("legacy event decodes");

        // Then: attribution defaults to None.
        assert_eq!(restored.meta.schema_version, SCHEMA_VERSION);
        assert_eq!(
            restored.kind,
            EventKind::Message(MessageEvent::ReasoningDelta {
                delta: "hi".into(),
                run_id: None,
            })
        );
    }

    #[test]
    fn message_and_reasoning_delta_round_trip_with_run_id() {
        // Given: both delta variants with explicit attribution.
        for delta in [
            MessageEvent::MessageDelta {
                delta: "hi".into(),
                run_id: Some("run-7".into()),
            },
            MessageEvent::ReasoningDelta {
                delta: "thinking".into(),
                run_id: Some("run-7".into()),
            },
        ] {
            let event = Event::new(delta);

            // When: the event is serialized and decoded.
            let json = serde_json::to_string(&event).expect("event serializes");
            let restored: Event = serde_json::from_str(&json).expect("event decodes");

            // Then: the wire payload and restored event preserve attribution.
            assert!(json.contains(r#""run_id":"run-7""#));
            assert_eq!(restored, event);
        }
    }

    #[test]
    fn task_prompt_published_round_trips_with_and_without_parent() {
        for parent_run_id in [None, Some("run-parent".to_string())] {
            let prompt = "指示全文\nPrior validated lessons: \"verified\"";
            let event = Event::new(LifecycleEvent::TaskPromptPublished {
                run_id: "run-7".into(),
                parent_run_id: parent_run_id.clone(),
                agent_name: "worker-alpha".into(),
                role: "worker".into(),
                prompt: prompt.into(),
                user_text: None,
                skills: Vec::new(),
            });

            let json = serde_json::to_string(&event).expect("JSONへ変換できる");
            let restored: Event = serde_json::from_str(&json).expect("JSONから復元できる");
            assert_eq!(restored, event);
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(
                value["kind"],
                serde_json::json!({
                    "kind": "Lifecycle",
                    "payload": {
                        "kind": "TaskPromptPublished",
                        "payload": {
                            "run_id": "run-7",
                            "parent_run_id": parent_run_id,
                            "agent_name": "worker-alpha",
                            "role": "worker",
                            "prompt": prompt
                        }
                    }
                })
            );
        }
    }

    #[test]
    fn task_prompt_published_keeps_the_typed_words_and_skill_names_apart_from_the_prompt() {
        let event = Event::new(LifecycleEvent::TaskPromptPublished {
            run_id: "run-1".into(),
            parent_run_id: None,
            agent_name: "worker".into(),
            role: "worker".into(),
            prompt: "go @review\n\n<skill name=\"review\">\nbody\n</skill>".into(),
            user_text: Some("go @review".into()),
            skills: vec!["review".into()],
        });
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), event);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let payload = &value["kind"]["payload"]["payload"];
        assert_eq!(payload["user_text"], "go @review");
        assert_eq!(payload["skills"], serde_json::json!(["review"]));
        // Events saved before the fields existed still load.
        let mut old = value.clone();
        let fields = old["kind"]["payload"]["payload"].as_object_mut().unwrap();
        fields.remove("user_text");
        fields.remove("skills");
        let restored: Event = serde_json::from_value(old).unwrap();
        assert!(matches!(
            restored.kind,
            EventKind::Lifecycle(LifecycleEvent::TaskPromptPublished {
                user_text: None,
                skills,
                ..
            }) if skills.is_empty()
        ));
    }

    #[test]
    fn final_result_published_round_trips_with_full_text() {
        let text = "完了しました。\n\n```rust\nlet result = \"full text\";\n```\n";
        let event = Event::new(MessageEvent::FinalResultPublished {
            run_id: "run-7".into(),
            text: text.into(),
        });

        let json = serde_json::to_string(&event).expect("JSONへ変換できる");
        let restored: Event = serde_json::from_str(&json).expect("JSONから復元できる");
        assert_eq!(restored, event);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value["kind"],
            serde_json::json!({
                "kind": "Message",
                "payload": {
                    "kind": "FinalResultPublished",
                    "payload": { "run_id": "run-7", "text": text }
                }
            })
        );
    }

    #[test]
    fn event_meta_now_stamps_both_clocks_when_called_successively() {
        let first = EventMeta::now();
        let second = EventMeta::now();

        assert_eq!(first.schema_version, SCHEMA_VERSION);
        assert_eq!(second.schema_version, SCHEMA_VERSION);
        assert!(
            second.monotonic >= first.monotonic,
            "monotonic must be non-decreasing"
        );
        assert!(
            first.wall_clock >= std::time::UNIX_EPOCH,
            "wall_clock must be at or after UNIX_EPOCH"
        );
        assert!(
            second.wall_clock >= std::time::UNIX_EPOCH,
            "wall_clock must be at or after UNIX_EPOCH"
        );
    }

    #[test]
    fn event_new_stamps_meta_when_created() {
        let event = Event::new(LifecycleEvent::Started {
            session_id: "session-1".to_string(),
        });

        assert_eq!(event.meta.schema_version, SCHEMA_VERSION);
        assert!(
            event.meta.wall_clock >= std::time::UNIX_EPOCH,
            "wall_clock must be at or after UNIX_EPOCH"
        );
        assert!(matches!(
            event.kind,
            EventKind::Lifecycle(LifecycleEvent::Started { .. })
        ));
    }

    // Given: 観測系として追加する全 ProviderEvent バリアント。
    // When: それぞれ Event として JSON 往復する。
    // Then: 値が保存され、内側タグ名が期待どおりになる (request ID 相関の土台)。
    #[test]
    fn provider_observation_variants_round_trip() {
        let cases: Vec<(&'static str, ProviderEvent)> = vec![
            (
                "RequestStarted",
                ProviderEvent::RequestStarted {
                    request_id: "req-1700000000000-1".into(),
                    provider: "openai".into(),
                    profile: Some("primary".into()),
                    protocol: "openai-chat-completions".into(),
                    model: "gpt-contract".into(),
                    streaming: false,
                    run_id: None,
                    reasoning_effort: None,
                    purpose: None,
                    cache_input: None,
                },
            ),
            (
                "FirstTokenObserved",
                ProviderEvent::FirstTokenObserved {
                    request_id: "req-1700000000000-2".into(),
                    provider: "anthropic".into(),
                    profile: None,
                    protocol: "anthropic-messages".into(),
                    model: "claude-contract".into(),
                    ttft_ms: 42,
                    run_id: None,
                },
            ),
            (
                "RequestCompleted",
                ProviderEvent::RequestCompleted {
                    generation: None,
                    cursor_transport: None,
                    usage_reported: true,
                    request_id: "req-1700000000000-3".into(),
                    provider: "openai-compatible".into(),
                    profile: Some("secondary".into()),
                    protocol: "openai-chat-completions".into(),
                    model: "local-model".into(),
                    streaming: true,
                    duration_ms: 500,
                    input_tokens: 10,
                    output_tokens: 20,
                    cache_read_tokens: 3,
                    cache_write_tokens: 1,
                    finish_reason: "stop".into(),
                    service_tier: None,
                    run_id: None,
                    purpose: None,
                    reasoning_tokens: None,
                    access_program: None,
                },
            ),
            (
                "RequestFailed",
                ProviderEvent::RequestFailed {
                    cursor_transport: None,
                    detail: None,
                    request_id: "req-1700000000000-4".into(),
                    provider: "anthropic".into(),
                    profile: None,
                    protocol: "anthropic-messages".into(),
                    model: "claude-contract".into(),
                    streaming: true,
                    duration_ms: 120,
                    failure: ProviderFailureKind::Http { status: 500 },
                    run_id: None,
                    purpose: None,
                },
            ),
            (
                "FallbackTriggered",
                ProviderEvent::FallbackTriggered {
                    from_provider: "primary".into(),
                    from_model: Some("model-a".into()),
                    to_provider: "secondary".into(),
                    to_model: "model-b".into(),
                    logical_model: "summary".into(),
                    session_id: "session-1".into(),
                    failure: ProviderFailureKind::Timeout,
                    request_id: Some("req-1700000000000-5".into()),
                    from_attributes: None,
                    to_attributes: None,
                    detail: None,
                },
            ),
            (
                "RequestFailed",
                ProviderEvent::RequestFailed {
                    cursor_transport: None,
                    detail: Some("http error (status 403): usage limit reached".into()),
                    request_id: "req-1700000000000-6".into(),
                    provider: "kimi-subscription".into(),
                    profile: Some("kimi".into()),
                    protocol: "openai-chat-completions".into(),
                    model: "k3".into(),
                    streaming: true,
                    duration_ms: 80,
                    failure: ProviderFailureKind::Http { status: 403 },
                    run_id: Some("run-1".into()),
                    purpose: None,
                },
            ),
            (
                "CooldownStarted",
                ProviderEvent::CooldownStarted {
                    profile: "kimi".into(),
                    model: None,
                    failure: ProviderFailureKind::Quota,
                    cooldown_ms: Some(1_800_000),
                    run_id: Some("run-1".into()),
                    attributes: None,
                },
            ),
        ];

        for (inner_tag, event) in cases {
            let outer = Event::new(event);
            let json = serde_json::to_string(&outer).expect("serialize Event");
            let restored: Event = serde_json::from_str(&json).expect("deserialize Event");
            assert_eq!(outer, restored, "round-trip mismatch: {inner_tag}");

            let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
            assert_eq!(value["kind"]["kind"], "Provider", "outer tag mismatch");
            assert_eq!(
                value["kind"]["payload"]["kind"], inner_tag,
                "inner tag mismatch"
            );
        }
    }

    // Given: usage 未報告の RequestCompleted と、usage_reported を持たない旧形式ペイロード。
    // When: JSON 往復する / Then: 未報告は保存され、旧形式は報告済みとして読まれる。
    #[test]
    fn request_completed_round_trips_unreported_usage_and_defaults_old_payloads_to_reported() {
        let completed = |usage_reported| ProviderEvent::RequestCompleted {
            generation: None,
            cursor_transport: None,
            usage_reported,
            request_id: "req-1".into(),
            provider: "openai-codex".into(),
            profile: None,
            protocol: "openai-codex-responses".into(),
            model: "gpt-test".into(),
            streaming: true,
            duration_ms: 5,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            finish_reason: "stop".into(),
            service_tier: None,
            run_id: None,
            purpose: None,
            reasoning_tokens: None,
            access_program: None,
        };
        let gap = Event::new(completed(false));
        let json = serde_json::to_value(&gap).expect("serialize");
        assert_eq!(json["kind"]["payload"]["payload"]["usage_reported"], false);
        assert_eq!(
            serde_json::from_value::<Event>(json).expect("deserialize"),
            gap
        );

        let mut old = serde_json::to_value(Event::new(completed(true))).expect("serialize");
        let payload = old["kind"]["payload"]["payload"].as_object_mut().unwrap();
        assert!(
            !payload.contains_key("usage_reported"),
            "reported is the default shape"
        );
        let restored: Event = serde_json::from_value(old).expect("legacy payload");
        assert_eq!(restored.kind, EventKind::Provider(completed(true)));
    }

    // Given: a completed attempt with a generation observation, one without it, and a payload
    //        written before the observation existed.
    // When: they round-trip through JSON / Then: the observation survives only when it was set,
    //       is omitted from the wire when absent, and an old payload reads as `None`.
    #[test]
    fn request_completed_round_trips_the_generation_observation_and_defaults_old_payloads_to_none()
    {
        let completed = |generation| ProviderEvent::RequestCompleted {
            cursor_transport: None,
            usage_reported: true,
            generation,
            request_id: "req-1".into(),
            provider: "openai".into(),
            profile: None,
            protocol: "openai-chat-completions".into(),
            model: "gpt-test".into(),
            streaming: true,
            duration_ms: 1_200,
            input_tokens: 10,
            output_tokens: 20,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            finish_reason: "stop".into(),
            service_tier: None,
            run_id: None,
            purpose: None,
            reasoning_tokens: None,
            access_program: None,
        };
        let observed = Event::new(completed(Some(crate::GenerationObservation {
            first_ms: 250,
            usable_span: true,
        })));
        let json = serde_json::to_value(&observed).expect("serialize");
        assert_eq!(
            json["kind"]["payload"]["payload"]["generation"],
            serde_json::json!({"first_ms": 250, "usable_span": true})
        );
        assert_eq!(
            serde_json::from_value::<Event>(json).expect("deserialize"),
            observed
        );

        let absent = serde_json::to_value(Event::new(completed(None))).expect("serialize");
        assert!(
            !absent["kind"]["payload"]["payload"]
                .as_object()
                .unwrap()
                .contains_key("generation"),
            "an absent observation is omitted"
        );
        assert_eq!(
            serde_json::from_value::<Event>(absent)
                .expect("deserialize")
                .kind,
            Event::new(completed(None)).kind
        );

        let legacy = r#"{
            "meta": {
                "schema_version": 1,
                "monotonic": {"secs": 0, "nanos": 0},
                "wall_clock": {"secs_since_epoch": 0, "nanos_since_epoch": 0}
            },
            "kind": {
                "kind": "Provider",
                "payload": {
                    "kind": "RequestCompleted",
                    "payload": {
                        "request_id": "req-old",
                        "provider": "openai",
                        "profile": null,
                        "protocol": "openai-chat-completions",
                        "model": "gpt-test",
                        "streaming": true,
                        "duration_ms": 500,
                        "input_tokens": 10,
                        "output_tokens": 20,
                        "cache_read_tokens": 0,
                        "cache_write_tokens": 0,
                        "finish_reason": "stop"
                    }
                }
            }
        }"#;
        let restored: Event = serde_json::from_str(legacy).expect("legacy payload");
        assert!(matches!(
            restored.kind,
            EventKind::Provider(ProviderEvent::RequestCompleted {
                generation: None,
                ..
            })
        ));
    }

    // Given: 失敗分類の全 ProviderFailureKind バリアント。
    // When: それぞれ JSON 往復する。
    // Then: 内部タグ形式の一貫した形状が保たれる (Http は status を保持する)。
    #[test]
    fn provider_failure_kind_round_trips_with_pinned_shapes() {
        let http = ProviderFailureKind::Http { status: 429 };
        let value = serde_json::to_value(http).expect("serialize Http failure");
        assert_eq!(value, serde_json::json!({"kind": "Http", "status": 429}));
        let restored: ProviderFailureKind =
            serde_json::from_value(value).expect("deserialize Http failure");
        assert_eq!(restored, http);

        let unit_variants = [
            (ProviderFailureKind::RateLimited, "RateLimited"),
            (ProviderFailureKind::Timeout, "Timeout"),
            (ProviderFailureKind::InvalidResponse, "InvalidResponse"),
            (ProviderFailureKind::Transport, "Transport"),
            (ProviderFailureKind::Server, "Server"),
            (ProviderFailureKind::Quota, "Quota"),
            (ProviderFailureKind::Auth, "Auth"),
            (ProviderFailureKind::Other, "Other"),
        ];
        for (failure, tag) in unit_variants {
            let value = serde_json::to_value(failure).expect("serialize unit failure");
            assert_eq!(value, serde_json::json!({"kind": tag}), "shape: {tag}");
            let restored: ProviderFailureKind =
                serde_json::from_value(value).expect("deserialize unit failure");
            assert_eq!(restored, failure, "round-trip: {tag}");
        }
    }

    // Given: 既存 ProviderFallback の schema_version 1 wire スナップショット。
    // When: 現在の Event として deserialize する。
    // Then: 既存 variant の wire format は不変で復元でき、バージョンは 1 のまま。
    #[test]
    fn legacy_provider_fallback_snapshot_still_deserializes_and_schema_version_is_one() {
        let snapshot = r#"{"meta":{"schema_version":1,"monotonic":{"secs":1,"nanos":0},"wall_clock":{"secs_since_epoch":1700000000,"nanos_since_epoch":0}},"kind":{"kind":"Provider","payload":{"kind":"ProviderFallback","payload":{"from_provider":"anthropic","to_provider":"openai","reason":"timeout"}}}}"#;

        let event: Event = serde_json::from_str(snapshot).expect("legacy snapshot を復元できる");

        assert_eq!(event.meta.schema_version, 1);
        assert!(matches!(
            event.kind,
            EventKind::Provider(ProviderEvent::ProviderFallback { .. })
        ));
        assert_eq!(
            SCHEMA_VERSION, 1,
            "schema_version は追加のみで 1 を維持する"
        );
    }

    // Given: FallbackAxis の 3 分類ケース。同一プロファイルで別モデル /
    //        別プロファイルで同一モデル / プロファイルとモデルの両方が異なる。
    // When: FallbackAxis::classify で変化軸を分類する。
    // Then: それぞれ Model / Provider / Both に分類される。
    #[test]
    fn fallback_axis_classifies_provider_model_and_both_axes() {
        let cases = [
            (
                FallbackAxis::classify("primary", "model-a", "primary", "model-b"),
                FallbackAxis::Model,
                "同一プロファイルで別モデル",
            ),
            (
                FallbackAxis::classify("primary", "model-a", "secondary", "model-a"),
                FallbackAxis::Provider,
                "別プロファイルで同一モデル",
            ),
            (
                FallbackAxis::classify("primary", "model-a", "secondary", "model-b"),
                FallbackAxis::Both,
                "プロファイルとモデルの両方が異なる",
            ),
        ];

        for (axis, expected, label) in cases {
            assert_eq!(axis, expected, "分類ミスマッチ: {label}");
        }
    }

    // Given: from_model フィールドを含まない旧形式の FallbackTriggered ペイロード
    //        (v0.1 で保存された JSON)。
    // When: 旧形式 JSON をデシリアライズする。
    // Then: from_model が None として復元され、schema_version 1 のまま読める。
    #[test]
    fn fallback_triggered_legacy_payload_without_from_model_deserializes() {
        let legacy = r#"{
            "meta": {
                "schema_version": 1,
                "monotonic": {"secs": 0, "nanos": 0},
                "wall_clock": {"secs_since_epoch": 0, "nanos_since_epoch": 0}
            },
            "kind": {
                "kind": "Provider",
                "payload": {
                    "kind": "FallbackTriggered",
                    "payload": {
                        "from_provider": "primary",
                        "to_provider": "secondary",
                        "to_model": "model-b",
                        "logical_model": "summary",
                        "session_id": "session-1",
                        "failure": {"kind": "Timeout"},
                        "request_id": "req-1700000000000-5"
                    }
                }
            }
        }"#;

        let restored: Event = serde_json::from_str(legacy).expect("旧形式 JSON から復元できる");

        assert_eq!(restored.meta.schema_version, 1);
        assert_eq!(
            restored.kind,
            EventKind::Provider(ProviderEvent::FallbackTriggered {
                from_provider: "primary".into(),
                from_model: None,
                to_provider: "secondary".into(),
                to_model: "model-b".into(),
                logical_model: "summary".into(),
                session_id: "session-1".into(),
                failure: ProviderFailureKind::Timeout,
                request_id: Some("req-1700000000000-5".into()),
                from_attributes: None,
                to_attributes: None,
                detail: None,
            })
        );
    }

    // Given: `detail` を持たない旧形式の FallbackTriggered ペイロード (from_model の有無で 2 種類)。
    // When: 現在の型で復元する。
    // Then: どちらも読め、detail は None になる。
    #[test]
    fn fallback_triggered_payloads_without_detail_read_as_none() {
        for extra in ["", r#""from_model": "model-a","#] {
            let legacy = format!(
                r#"{{"from_provider": "primary", {extra}
                    "to_provider": "secondary", "to_model": "model-b",
                    "logical_model": "summary", "session_id": "session-1",
                    "failure": {{"kind": "Timeout"}}, "request_id": null}}"#
            );
            let wrapped = format!(r#"{{"kind": "FallbackTriggered", "payload": {legacy}}}"#);
            let restored: ProviderEvent =
                serde_json::from_str(&wrapped).expect("a payload without detail is read");
            let ProviderEvent::FallbackTriggered { detail, .. } = restored else {
                panic!("not a FallbackTriggered event");
            };
            assert_eq!(detail, None, "{extra}");
        }
    }

    // Given: detail ありの FallbackTriggered と detail なしの FallbackTriggered。
    // When: それぞれ JSON へシリアライズして復元する。
    // Then: 往復で一致し、None のときは JSON に `detail` キーが出ない。
    #[test]
    fn fallback_triggered_roundtrips_with_detail() {
        let event = |detail: Option<&str>| {
            Event::new(ProviderEvent::FallbackTriggered {
                from_provider: "primary".into(),
                from_model: Some("model-a".into()),
                to_provider: "secondary".into(),
                to_model: "model-b".into(),
                logical_model: "summary".into(),
                session_id: "session-1".into(),
                failure: ProviderFailureKind::Other,
                request_id: None,
                from_attributes: None,
                to_attributes: None,
                detail: detail.map(str::to_owned),
            })
        };
        for (detail, keyed) in [(Some("unsupported: no temperature"), true), (None, false)] {
            let event = event(detail);
            let json = serde_json::to_string(&event).expect("JSONへ変換できる");
            assert_eq!(json.contains("\"detail\""), keyed, "{json}");
            let restored: Event = serde_json::from_str(&json).expect("JSONから復元できる");
            assert_eq!(event, restored);
        }
    }

    // Given: from_model を持つ FallbackTriggered イベントと持たない FallbackTriggered イベント。
    // When: それぞれ Event を JSON 文字列へシリアライズして復元する。
    // Then: いずれも往復前後で等しく、from_model の有無が保存される。
    #[test]
    fn fallback_triggered_roundtrips_with_from_model() {
        let cases = [
            (
                "from_model あり",
                Event::new(ProviderEvent::FallbackTriggered {
                    from_provider: "primary".into(),
                    from_model: Some("model-a".into()),
                    to_provider: "secondary".into(),
                    to_model: "model-b".into(),
                    logical_model: "summary".into(),
                    session_id: "session-1".into(),
                    failure: ProviderFailureKind::Timeout,
                    request_id: Some("req-1700000000000-5".into()),
                    from_attributes: None,
                    to_attributes: None,
                    detail: None,
                }),
            ),
            (
                "from_model なし",
                Event::new(ProviderEvent::FallbackTriggered {
                    from_provider: "primary".into(),
                    from_model: None,
                    to_provider: "secondary".into(),
                    to_model: "model-b".into(),
                    logical_model: "summary".into(),
                    session_id: "session-1".into(),
                    failure: ProviderFailureKind::Timeout,
                    request_id: None,
                    from_attributes: None,
                    to_attributes: None,
                    detail: None,
                }),
            ),
        ];

        for (label, event) in cases {
            let json = serde_json::to_string(&event).expect("JSONへ変換できる");
            let restored: Event = serde_json::from_str(&json).expect("JSONから復元できる");
            assert_eq!(event, restored, "round-trip mismatch: {label}");
        }
    }

    // Given: reply_to と disposition を持つ完全な AgentMessage 封筒。
    // When: EventKind::AgentMessage として JSON 文字列へシリアライズして復元する。
    // Then: EventKind 全体が等しく、封筒の全フィールドと disposition が保存される。
    #[test]
    fn agent_message_envelope_round_trips_through_event_kind() {
        let kind = EventKind::AgentMessage(AgentMessageEvent::Delivered {
            message: AgentMessage {
                message_id: "msg-2".into(),
                sender_run_id: "run-1".into(),
                recipient_run_id: "run-2".into(),
                kind: AgentMessageKind::Reply,
                content: "result".into(),
                reply_to: Some("msg-1".into()),
            },
            disposition: DeliveryDisposition::Steering,
        });

        let json = serde_json::to_string(&kind).expect("serialize EventKind::AgentMessage");
        let restored: EventKind = serde_json::from_str(&json).expect("deserialize EventKind");
        assert_eq!(kind, restored);

        let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(value["kind"], "AgentMessage", "outer tag mismatch");
        // AgentMessageKind / DeliveryDisposition は snake_case で送出される。
        assert_eq!(
            value["payload"]["payload"]["message"]["kind"], "reply",
            "message kind tag mismatch"
        );
        assert_eq!(
            value["payload"]["payload"]["disposition"], "steering",
            "disposition tag mismatch"
        );
    }

    // Given: AgentMessage イベントと Lifecycle イベント。
    // When: それぞれ JSON 文字列へシリアライズして復元する。
    // Then: AgentMessage の大分類タグは Lifecycle と異なり、Lifecycle 側は
    //       従来どおり不変で往復する。
    #[test]
    fn agent_message_event_kind_tag_is_distinct_from_lifecycle() {
        let agent = EventKind::AgentMessage(AgentMessageEvent::Delivered {
            message: AgentMessage {
                message_id: "msg-1".into(),
                sender_run_id: "run-1".into(),
                recipient_run_id: "run-2".into(),
                kind: AgentMessageKind::Send,
                content: "ping".into(),
                reply_to: None,
            },
            disposition: DeliveryDisposition::Wake,
        });
        let lifecycle = EventKind::Lifecycle(LifecycleEvent::Started {
            session_id: "session-1".into(),
        });

        let agent_json = serde_json::to_string(&agent).expect("serialize AgentMessage kind");
        let agent_value: serde_json::Value = serde_json::from_str(&agent_json).expect("valid JSON");
        assert_eq!(agent_value["kind"], "AgentMessage");
        assert_ne!(agent_value["kind"], "Lifecycle");

        let lifecycle_json = serde_json::to_string(&lifecycle).expect("serialize Lifecycle kind");
        let restored: EventKind =
            serde_json::from_str(&lifecycle_json).expect("deserialize Lifecycle kind");
        assert_eq!(
            lifecycle, restored,
            "lifecycle round-trip must be unchanged"
        );
    }

    // Given: run_id フィールドを含まない旧形式の RequestStarted ペイロード
    //        (v0.1 で保存された JSON)。
    // When: 旧形式 JSON をデシリアライズする。
    // Then: run_id が None として復元され、schema_version 1 のまま読める。
    #[test]
    fn request_started_legacy_payload_without_run_id_deserializes() {
        let legacy = r#"{
            "meta": {
                "schema_version": 1,
                "monotonic": {"secs": 0, "nanos": 0},
                "wall_clock": {"secs_since_epoch": 0, "nanos_since_epoch": 0}
            },
            "kind": {
                "kind": "Provider",
                "payload": {
                    "kind": "RequestStarted",
                    "payload": {
                        "request_id": "req-1700000000000-1",
                        "provider": "openai",
                        "profile": "primary",
                        "protocol": "openai-chat-completions",
                        "model": "gpt-contract",
                        "streaming": false
                    }
                }
            }
        }"#;

        let restored: Event = serde_json::from_str(legacy).expect("旧形式 JSON から復元できる");

        assert_eq!(restored.meta.schema_version, 1);
        assert_eq!(
            restored.kind,
            EventKind::Provider(ProviderEvent::RequestStarted {
                request_id: "req-1700000000000-1".into(),
                provider: "openai".into(),
                profile: Some("primary".into()),
                protocol: "openai-chat-completions".into(),
                model: "gpt-contract".into(),
                streaming: false,
                run_id: None,
                reasoning_effort: None,
                purpose: None,
                cache_input: None,
            })
        );
    }

    // Given: run_id フィールドを含まない旧形式の FirstTokenObserved ペイロード
    //        (v0.1 で保存された JSON)。
    // When: 旧形式 JSON をデシリアライズする。
    // Then: run_id が None として復元され、schema_version 1 のまま読める。
    #[test]
    fn first_token_observed_legacy_payload_without_run_id_deserializes() {
        let legacy = r#"{
            "meta": {
                "schema_version": 1,
                "monotonic": {"secs": 0, "nanos": 0},
                "wall_clock": {"secs_since_epoch": 0, "nanos_since_epoch": 0}
            },
            "kind": {
                "kind": "Provider",
                "payload": {
                    "kind": "FirstTokenObserved",
                    "payload": {
                        "request_id": "req-1700000000000-2",
                        "provider": "anthropic",
                        "profile": null,
                        "protocol": "anthropic-messages",
                        "model": "claude-contract",
                        "ttft_ms": 42
                    }
                }
            }
        }"#;

        let restored: Event = serde_json::from_str(legacy).expect("旧形式 JSON から復元できる");

        assert_eq!(restored.meta.schema_version, 1);
        assert_eq!(
            restored.kind,
            EventKind::Provider(ProviderEvent::FirstTokenObserved {
                request_id: "req-1700000000000-2".into(),
                provider: "anthropic".into(),
                profile: None,
                protocol: "anthropic-messages".into(),
                model: "claude-contract".into(),
                ttft_ms: 42,
                run_id: None,
            })
        );
    }

    // Given: run_id フィールドを含まない旧形式の RequestCompleted ペイロード
    //        (v0.1 で保存された JSON)。
    // When: 旧形式 JSON をデシリアライズする。
    // Then: run_id が None として復元され、schema_version 1 のまま読める。
    #[test]
    fn request_completed_legacy_payload_without_run_id_deserializes() {
        let legacy = r#"{
            "meta": {
                "schema_version": 1,
                "monotonic": {"secs": 0, "nanos": 0},
                "wall_clock": {"secs_since_epoch": 0, "nanos_since_epoch": 0}
            },
            "kind": {
                "kind": "Provider",
                "payload": {
                    "kind": "RequestCompleted",
                    "payload": {
                        "request_id": "req-1700000000000-3",
                        "provider": "openai-compatible",
                        "profile": "secondary",
                        "protocol": "openai-chat-completions",
                        "model": "local-model",
                        "streaming": true,
                        "duration_ms": 500,
                        "input_tokens": 10,
                        "output_tokens": 20,
                        "cache_read_tokens": 3,
                        "cache_write_tokens": 1,
                        "finish_reason": "stop"
                    }
                }
            }
        }"#;

        let restored: Event = serde_json::from_str(legacy).expect("旧形式 JSON から復元できる");

        assert_eq!(restored.meta.schema_version, 1);
        assert_eq!(
            restored.kind,
            EventKind::Provider(ProviderEvent::RequestCompleted {
                generation: None,
                cursor_transport: None,
                usage_reported: true,
                request_id: "req-1700000000000-3".into(),
                provider: "openai-compatible".into(),
                profile: Some("secondary".into()),
                protocol: "openai-chat-completions".into(),
                model: "local-model".into(),
                streaming: true,
                duration_ms: 500,
                input_tokens: 10,
                output_tokens: 20,
                cache_read_tokens: 3,
                cache_write_tokens: 1,
                finish_reason: "stop".into(),
                service_tier: None,
                run_id: None,
                purpose: None,
                reasoning_tokens: None,
                access_program: None,
            })
        );
    }

    // Given: run_id フィールドを含まない旧形式の RequestFailed ペイロード
    //        (v0.1 で保存された JSON)。
    // When: 旧形式 JSON をデシリアライズする。
    // Then: run_id が None として復元され、schema_version 1 のまま読める。
    #[test]
    fn request_failed_legacy_payload_without_run_id_deserializes() {
        let legacy = r#"{
            "meta": {
                "schema_version": 1,
                "monotonic": {"secs": 0, "nanos": 0},
                "wall_clock": {"secs_since_epoch": 0, "nanos_since_epoch": 0}
            },
            "kind": {
                "kind": "Provider",
                "payload": {
                    "kind": "RequestFailed",
                    "payload": {
                        "request_id": "req-1700000000000-4",
                        "provider": "anthropic",
                        "profile": null,
                        "protocol": "anthropic-messages",
                        "model": "claude-contract",
                        "streaming": true,
                        "duration_ms": 120,
                        "failure": {"kind": "Timeout"}
                    }
                }
            }
        }"#;

        let restored: Event = serde_json::from_str(legacy).expect("旧形式 JSON から復元できる");

        assert_eq!(restored.meta.schema_version, 1);
        assert_eq!(
            restored.kind,
            EventKind::Provider(ProviderEvent::RequestFailed {
                cursor_transport: None,
                detail: None,
                request_id: "req-1700000000000-4".into(),
                provider: "anthropic".into(),
                profile: None,
                protocol: "anthropic-messages".into(),
                model: "claude-contract".into(),
                streaming: true,
                duration_ms: 120,
                failure: ProviderFailureKind::Timeout,
                run_id: None,
                purpose: None,
            })
        );
    }

    // Given: run_id フィールドを含まない旧形式の ToolStarted ペイロード
    //        (v0.1 で保存された JSON)。
    // When: 旧形式 JSON をデシリアライズする。
    // Then: run_id が None として復元され、schema_version 1 のまま読める。
    #[test]
    fn tool_started_legacy_payload_without_run_id_deserializes() {
        let legacy = r#"{
            "meta": {
                "schema_version": 1,
                "monotonic": {"secs": 0, "nanos": 0},
                "wall_clock": {"secs_since_epoch": 0, "nanos_since_epoch": 0}
            },
            "kind": {
                "kind": "Tool",
                "payload": {
                    "kind": "ToolStarted",
                    "payload": {
                        "tool_name": "read",
                        "call_id": "call-1"
                    }
                }
            }
        }"#;

        let restored: Event = serde_json::from_str(legacy).expect("旧形式 JSON から復元できる");

        assert_eq!(restored.meta.schema_version, 1);
        assert_eq!(
            restored.kind,
            EventKind::Tool(ToolEvent::ToolStarted {
                input: None,
                tool_name: "read".into(),
                call_id: "call-1".into(),
                run_id: None,
                parent_call_id: None,
            })
        );
    }

    // Given: run_id フィールドを含まない旧形式の ToolCompleted ペイロード
    //        (v0.1 で保存された JSON、detail は保持)。
    // When: 旧形式 JSON をデシリアライズする。
    // Then: run_id が None として復元され、detail は保存され、
    //       schema_version 1 のまま読める。
    #[test]
    fn tool_completed_legacy_payload_without_run_id_deserializes() {
        let legacy = r#"{
            "meta": {
                "schema_version": 1,
                "monotonic": {"secs": 0, "nanos": 0},
                "wall_clock": {"secs_since_epoch": 0, "nanos_since_epoch": 0}
            },
            "kind": {
                "kind": "Tool",
                "payload": {
                    "kind": "ToolCompleted",
                    "payload": {
                        "tool_name": "read",
                        "call_id": "call-1",
                        "is_error": false,
                        "detail": {"request_id": "req-1"}
                    }
                }
            }
        }"#;

        let restored: Event = serde_json::from_str(legacy).expect("旧形式 JSON から復元できる");

        assert_eq!(restored.meta.schema_version, 1);
        assert_eq!(
            restored.kind,
            EventKind::Tool(ToolEvent::ToolCompleted {
                output: None,
                tool_name: "read".into(),
                call_id: "call-1".into(),
                is_error: false,
                detail: Some(serde_json::json!({ "request_id": "req-1" })),
                run_id: None,
                parent_call_id: None,
            })
        );
    }

    // Given: parent_run_id を持つ AgentRunStarted と持たない AgentRunStarted。
    // When: それぞれ Event を JSON 文字列へシリアライズして復元する。
    // Then: いずれも往復前後で等しく、内側タグ "AgentRunStarted" を保つ。
    #[test]
    fn agent_run_started_round_trips_with_parent_and_role() {
        let cases = [
            (
                "parent_run_id あり",
                Event::new(LifecycleEvent::AgentRunStarted {
                    run_id: "run-1".into(),
                    parent_run_id: Some("run-0".into()),
                    agent_name: "worker-alpha".into(),
                    role: "worker".into(),
                }),
            ),
            (
                "parent_run_id なし",
                Event::new(LifecycleEvent::AgentRunStarted {
                    run_id: "run-2".into(),
                    parent_run_id: None,
                    agent_name: "orchestrator-main".into(),
                    role: "orchestrator".into(),
                }),
            ),
        ];

        for (label, event) in cases {
            let json = serde_json::to_string(&event).expect("JSONへ変換できる");
            let restored: Event = serde_json::from_str(&json).expect("JSONから復元できる");
            assert_eq!(event, restored, "round-trip mismatch: {label}");

            let value: serde_json::Value = serde_json::from_str(&json).expect("JSONを読み取れる");
            assert_eq!(
                value["kind"]["payload"]["kind"], "AgentRunStarted",
                "inner tag mismatch: {label}"
            );
        }
    }

    // Given: trigger 理由・しきい値・トークン推計・圧縮範囲・checkpoint を
    //        持つ Compaction イベント。
    // When: Event を JSON 文字列へシリアライズして復元する。
    // Then: 元のイベントと等しく、外側タグ "Compaction" と内側タグ
    //       "Compacted" が保たれ、schema_version は 1 のままである。
    #[test]
    fn compaction_round_trips_with_nested_adjacent_tags() {
        let event = Event::new(CompactionEvent::Compacted {
            operation_id: "fixture-compaction".into(),
            run_id: "run-1".into(),
            reason: CompactionReason::Automatic,
            threshold: 0.8,
            context_window_tokens: 200_000,
            window_source: WindowSource::Default,
            estimated_tokens_before: 180_000,
            estimated_tokens_after: 60_000,
            compacted_range_start: 0,
            compacted_range_end: 42,
            checkpoint_id: "checkpoint-1".into(),
            summary: "要約済み".into(),
        });

        assert_eq!(event.meta.schema_version, SCHEMA_VERSION);

        let json = serde_json::to_string(&event).expect("JSONへ変換できる");
        let restored: Event = serde_json::from_str(&json).expect("JSONから復元できる");
        assert_eq!(event, restored);

        let value: serde_json::Value = serde_json::from_str(&json).expect("JSONを読み取れる");
        assert_eq!(value["kind"]["kind"], "Compaction", "outer tag mismatch");
        assert_eq!(
            value["kind"]["payload"]["kind"], "Compacted",
            "inner tag mismatch"
        );
        assert_eq!(
            value["kind"]["payload"]["payload"],
            serde_json::json!({
                "operation_id": "fixture-compaction",
                "run_id": "run-1",
                "reason": "automatic",
                "threshold": 0.8,
                "context_window_tokens": 200_000,
                "window_source": "default",
                "estimated_tokens_before": 180_000,
                "estimated_tokens_after": 60_000,
                "compacted_range_start": 0,
                "compacted_range_end": 42,
                "checkpoint_id": "checkpoint-1",
                "summary": "要約済み"
            })
        );
    }

    // Given: CompactionReason の全 4 バリアント。
    // When: それぞれ JSON 文字列へシリアライズして復元する。
    // Then: いずれも snake_case タグで往復前後で等しい。
    #[test]
    fn compaction_reason_round_trips_every_variant_as_snake_case() {
        let cases = [
            (CompactionReason::Automatic, "automatic"),
            (CompactionReason::Manual, "manual"),
            (CompactionReason::Agent, "agent"),
            (CompactionReason::ModelSwitch, "model_switch"),
        ];

        for (reason, tag) in cases {
            let json = serde_json::to_string(&reason).expect("serialize CompactionReason");
            assert_eq!(json, format!("\"{tag}\""), "tag mismatch: {tag}");

            let restored: CompactionReason =
                serde_json::from_str(&json).expect("deserialize CompactionReason");
            assert_eq!(reason, restored, "round-trip mismatch: {tag}");
        }
    }

    // Given: an idle compaction reason carrying the configured delay and threshold.
    // When: it is serialized and restored.
    // Then: both numbers survive and the other reasons stay plain strings.
    #[test]
    fn idle_compaction_reason_carries_configured_delay_and_threshold() {
        let reason = CompactionReason::Idle {
            delay_minutes: 55,
            threshold_percent: 40,
        };

        let json = serde_json::to_string(&reason).expect("serialize idle reason");

        assert_eq!(
            json,
            r#"{"idle":{"delay_minutes":55,"threshold_percent":40}}"#
        );
        assert_eq!(
            serde_json::from_str::<CompactionReason>(&json).expect("restore idle reason"),
            reason
        );
    }

    // Given: every request purpose, including the evaluation ones
    // When: each is labelled and serialized
    // Then: the stored label matches its serde form and the eval labels stay stable
    #[test]
    fn request_purpose_labels_match_serde_names() {
        let purposes = [
            RequestPurpose::Agent,
            RequestPurpose::Compaction,
            RequestPurpose::Title,
            RequestPurpose::Routing,
            RequestPurpose::EscalationReview,
            RequestPurpose::WebSearch,
            RequestPurpose::ImageGeneration,
            RequestPurpose::UserSimulation,
            RequestPurpose::Judging,
            RequestPurpose::Btw,
        ];

        for purpose in purposes {
            let json = serde_json::to_string(&purpose).expect("serialize RequestPurpose");
            assert_eq!(json, format!("\"{}\"", purpose.as_str()));
            let restored: RequestPurpose =
                serde_json::from_str(&json).expect("deserialize RequestPurpose");
            assert_eq!(restored, purpose);
        }
        assert_eq!(RequestPurpose::ImageGeneration.as_str(), "image_generation");
        assert_eq!(RequestPurpose::UserSimulation.as_str(), "user_simulation");
        assert_eq!(RequestPurpose::Judging.as_str(), "judging");
        assert_eq!(RequestPurpose::Btw.as_str(), "btw");
    }
}
