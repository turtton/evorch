//! 型付きイベントストリームの内部配信基盤であり、tokio broadcast ベースで ADR 0012 の計測収集層の土台となります。

pub mod artifact;
pub use artifact::{ArtifactPresentation, PresentedArtifact};
pub mod bus;
pub mod cache_diagnosis;
pub use cache_diagnosis::{
    CacheBoundary, CacheIncomparableReason, CacheInputComponent, CacheInputDiagnosis,
    CacheInputOutcome, CacheMissDiagnosis, CacheMissNotice, CacheMissReason,
};
mod persistence;
pub use persistence::{PersistenceNotifications, PersistenceObserver, PersistenceStage};
mod message_parts;
pub use message_parts::MessagePartAssembler;
pub mod conversation_plan;
pub use conversation_plan::{
    ConversationPlanEvent, PLAN_PPM_SCALE, PLAN_WEIGHT_DEFAULT, PLAN_WEIGHT_MAX, PLAN_WEIGHT_MIN,
    PlanChange, PlanChangeCause, PlanProgress, PlanStatusValues, PlanTaskStatus, PlanWeight,
    PlanWeightRange,
};
pub mod cursor_transport;
pub use cursor_transport::{
    CursorHttpVersion, CursorRunSseReason, CursorTransportObservation, CursorTransportPath,
};
pub mod event;
pub mod lane;
#[cfg(test)]
mod lane_contract_tests;
pub use lane::{
    LANE_ARTIFACT_REFS_MAX, LANE_BRIEF_INPUT_MAX_BYTES, LANE_BRIEF_ITEM_MAX_BYTES,
    LANE_BRIEF_ITEMS_MAX, LANE_BRIEF_MAX_BYTES, LANE_LIST_PAGE_MAX, LANE_LIST_PAGE_MAX_BYTES,
    LANE_OBJECTIVE_MAX_BYTES, LANE_QUESTION_REFS_MAX, LANE_REASON_CODE_MAX_BYTES,
    LANE_REF_MAX_BYTES, LANE_REPORT_MAX_BYTES, LANE_SUMMARY_MAX_BYTES,
    LANE_WORKSPACE_FIELD_MAX_BYTES, LANE_WORKSPACE_MAX_BYTES, LANE_WORKSPACE_NOTES_MAX_BYTES,
    LaneArtifactRef, LaneBrief, LaneInput, LaneInputKind, LanePolicy, LaneReport,
    LaneReportArtifactRef, LaneReportInput, LaneReportProducer, LaneScope, LaneStatus,
    LaneValidationError, LaneValidationKind, LaneWorkspaceDeclaration,
};
pub mod orchestrator;
pub mod otel;
pub mod pull_request;
pub use pull_request::{
    PullRequestAutoFixChange, PullRequestCandidateState, PullRequestChangedField, PullRequestEvent,
    PullRequestFetchStatus, PullRequestLinkEnd, PullRequestLinkOrigin, PullRequestRef,
};
pub mod ring;
pub mod setup_required;
pub mod thread_goal;
pub mod usage;
pub use thread_goal::{ThreadGoalCheck, ThreadGoalPhase, ThreadGoalSnapshot, ThreadGoalUsage};

pub use bus::{EventBus, EventReceiver, RecvError};
pub use event::{
    AgentMessage, AgentMessageEvent, AgentMessageKind, AgentRunPhase, AnswerOrigin,
    ApprovalCorrelation, CACHE_RETENTION_WARNING_THRESHOLD, CANCELLED_REASON,
    COMPACTION_DELTA_MAX_BYTES, CacheBaselineMissing, CacheComparison, CompactionEvent,
    CompactionMode, CompactionReason, ContextComposition, DeliveryDisposition, DiagnosticEvent,
    DiagnosticSeverity, EscalationMemoSummary, EscalationTrigger, Event, EventKind, EventMeta,
    FallbackAxis, FaultEvent, GenerationObservation, HumanChannel, LedgerEvent, LifecycleEvent,
    MessageEvent, PresentedInput, PresentedInputKind, ProviderEvent, ProviderFailureKind,
    QuestionGroups, QuestionPrompt, QuestionStatus, REQUEST_FAILED_DETAIL_MAX_BYTES,
    RequestPurpose, RoutingSource, RunActivity, SCHEMA_VERSION, ServiceTier, SkillDiagnosticKind,
    ToolEvent, UsageEvent, UserQuestion, WaitingCause, WaitingDelegate, WaitingMode,
    WaitingRelation, WaitingRun, WindowSource,
};
pub use orchestrator::OrchestratorEvent;
pub use otel::{
    ATTRIBUTE_WHITELIST, CardinalityViolation, MetricAttribute, MetricMeasurement, MetricValue,
    OPERATION_DURATION_METRIC, SECONDS_UNIT, SEMCONV_PIN, TIME_TO_FIRST_TOKEN_METRIC, TOKEN_UNIT,
    TOKEN_USAGE_METRIC, map_event, validate_metric_attributes,
};
pub use ring::RingBuffer;
pub use usage::{BucketKey, UsageAggregator, UsageBucket, UsageSink};

/// Stable conversation identity shared by the runtime and escalation projections.
pub fn escalation_thread_id(new_run_id: &str) -> String {
    format!("escalation-{new_run_id}")
}
