//! The first frames on a connection: version and capability negotiation.
//!
//! A client sends [`ClientHello`]; the core answers with a [`HandshakeReply`]
//! (a starting core first says [`HandshakeReply::Starting`]).
//! Nothing else may be sent first. [`Capability`] names are declarations of
//! what the protocol can express; whether a given core implements one is
//! reported by that core in [`ServerHello::capabilities`], never assumed.

use crate::ids::{CapabilityName, ClientId, CoreIdentity};
use crate::limits::{
    DEFAULT_BODY_CHUNK_BYTES, DEFAULT_FRAME_BYTES, HARD_MAX_FRAME_BYTES, MAX_NAME_BYTES,
};
use crate::validation::{ValidationError, check_count, check_line};
use crate::wire::InstanceEpoch;
use serde::{Deserialize, Serialize};

/// Protocol version; a plain integer that changes only on incompatible wire changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProtocolVersion(pub u32);

impl ProtocolVersion {
    /// The only version this crate speaks. Version 2 routes every request, reply
    /// and event through a typed namespace; version 3 adds the required creation
    /// order of a question (`QuestionView::sequence`) and of a shell job
    /// (`ShellJobView::observed_seq`); version 4 adds the planned restart's
    /// interrupt policy (`RestartBinding::interrupt_on_timeout`), its typed
    /// diagnostic (`RestartManagementStatus::diagnostic`) and the typed refusal
    /// reason (`ErrorDetails::RestartRefusal`); version 5 adds the clean core stop; version 6
    /// adds the credential fingerprint (`CredentialSlot::fingerprint`); version 7 adds the
    /// thread list's plan progress (`ThreadSummary::plan_progress`); version 8 adds the latest
    /// request's token counts to `RequestTiming` and the cost of a thread's lanes to
    /// `ThreadUsage`; version 9 adds the pull request description
    /// (`SnapshotView::body`); version 10 adds the plan change cause `runtime_link`; version 11 adds
    /// why a run waits (`RunSummary::waiting_kind`); version 12 adds the wall time of a thread and
    /// of a run to `ThreadUsage` and `RunUsage` (`wall_ms`, `running`). Version 13 replaces the
    /// composing preview text with a structured preview (`ComposingChanged::preview`: text,
    /// reasoning, prepared tool calls); version 14 adds the run's prompt-cache notice
    /// (`ExecutionEvent::CacheMissChanged`). Version 15 adds the idle compaction: the reservation
    /// of a waiting run (`RunSummary::idle_compact_due_at`), the divider row of a manual or idle
    /// compaction (`MessageRole::Compaction`, `CommittedMessage::compaction`) and its settings
    /// (`FeatureValues::idle_compaction`, `FeatureSettingsPatch::idle_compaction`). Version 16
    /// adds the live sandbox escalation section to Feature settings. Version 17 removes the
    /// Teams namespace and Team delegation. Version 18 adds the thread's stalled lane delivery
    /// flag (`ThreadSummary::lane_delivery_scan_stalled`). Version 19 adds scheduled reminders and
    /// their delivery history rows. Version 20 adds the live compaction card
    /// (`ConversationEvent::CompactionChanged`, `SnapshotItem::Compaction`) and widens the compaction row
    /// (`MessageRole::Compaction`) to every reason, with the summary as its content and the operation, window,
    /// range and checkpoint in `CompactionView`. Version 21 adds the subscription scope
    /// `all_with_system_stats` and `DiagnosticsEvent::SystemStatsChanged` (the core machine's CPU,
    /// memory and data-directory disk usage). Version 22 adds the running run's wait for a provider
    /// slot (`RunWaitingKind::ProviderCapacity`, carried with `RunPhase::Running`). Version 23 replaces
    /// `AnswerUserQuestion` with the group command `AnswerUserQuestionGroup`, gives `QuestionView` its
    /// group, heading and body (instead of `title`) and adds the read-only `GetQuestionGroupContext`
    /// and `GetLegacyPendingQuestions` queries. Version 24 adds the thread's own sandbox review setting
    /// (`ThreadDetail::sandbox_review`, `SetThreadSandboxReview`, `GetNewThreadDefaults`) and the setting a new thread is
    /// created with (`SendChat::thread_review`, `SubmitGoal::thread_review`). Earlier versions are not spoken at all, so a
    /// mismatched core and client fail the handshake instead of the first decode.
    /// Version 25 adds the settings command `save_provider_request_limit` and `max_concurrent_requests` on
    /// `ProviderView` and `ProviderInput`. Version 26 makes `StopChat` carry the root and the live
    /// subagents the client showed (`StopChat::expected_root`, `StopChat::expected`) and adds the
    /// refusal `ErrorDetails::StopTargetChanged`. Version 27 adds the read-only Discord status of a
    /// project (`GetProjectDiscordStatus`, `SettingsEvent::ProjectDiscordStatusChanged`). Version 28 adds
    /// the size the provider measured of a run to `RunUsage` (`RunUsage::measured`) and the window and
    /// compaction of a run's context to `RunContextOverview`, which an earlier client (it denies
    /// unknown fields) could not decode. Version 29 adds the diagnostics query `get_context_message` (the body of one
    /// message of a run's saved context) and `RunContextOverview::snapshot_ref`, which an earlier client could
    /// not decode. Version 30 adds the diagnostics queries `get_context_preview` and `get_context_section` (the base
    /// context a new run would start with, and the text of one section of it), which an earlier client could not
    /// decode.
    /// Version 31 adds the editing of a project's Discord settings
    /// (`GetProjectDiscordSettings`, `SaveProjectDiscordSettings`, `SetProjectDiscordEnabled`) and of its
    /// bot token in the `auth` namespace (`StoreProjectDiscordToken`, `RemoveProjectDiscordToken`,
    /// `RefreshProjectDiscordCredential`, `GetProjectDiscordCredential`).
    /// Version 32 replaces the settings command `SaveRoute` with `SaveRouting`, which saves every
    /// unsaved route of a profile in one write (`RouteEdit`), so an earlier core cannot parse it.
    /// Version 33 adds `ConversationEvent::HistoryInvalidated`, which tells a client that a late
    /// delivery changed the indices of one thread's published history; an earlier client (its
    /// event enum is closed) could not decode it.
    /// Version 34 adds `ProviderInput::Openai`, `SaveProvider::api_key` (a key saved together with a
    /// new API key provider) and `FetchProviderModels::draft` (models of an unsaved provider, asked
    /// with the key typed for it), which an earlier core could not decode (it denies unknown fields).
    /// Version 35 adds the update targets and Prepare of "update and restart"
    /// (`LifecycleCommand::Update`, `LifecycleQuery::Update`, `LifecycleResult::UpdatePrepared`) and
    /// `core.restart.update_hold_secs`, so an earlier core cannot parse them.
    /// Version 36 adds the diagnostics quota fields `ProviderQuota::hidden_from_status_bar` and
    /// `routing` (the verdict of a stop rule) and `ChainEntry::when_unavailable` (what a chain stage
    /// does when none of its candidates can take a new run), which an earlier core could not decode
    /// (it denies unknown fields).
    /// Version 37 adds `QuotaProvider::Openrouter`, which an earlier core could not decode.
    /// Version 38 makes a project's Discord binding a set: `SaveProjectDiscordSettings` carries the guilds and
    /// their parent channels, the hand-off conversation and the discovery, reply and quarantine-role
    /// choices; `ProjectDiscordStatus` and `ProjectDiscordSettingsView` report them per source (and a
    /// closed earlier binding), which an earlier peer cannot encode or decode.
    /// Version 39 adds `ProviderView::stop_at_quota_used_percent` / `stop_below_balance_usd` and the same
    /// two fields on the `OpenaiCompatible`, `Codex` and `Subscription` variants of `ProviderInput`
    /// (the stop rules the provider form writes), which an earlier core could not decode (it denies
    /// unknown fields).
    /// Version 43 adds `OpenaiCompatibleKind::Openrouter`, `ProviderView::management_credential`, the same
    /// field on `ProviderInput::OpenaiCompatible` and `SaveProvider::management_key` (the Management key
    /// of an OpenRouter provider), which an earlier core could not decode (it denies unknown fields).
    /// Version 44 adds the settings command `ResumeProjectDiscordWrites` (the owner lifts the stop of the
    /// replies, deletions or role changes of one parent channel), `DiscordBindingView::lead_thread` and
    /// `ProjectDiscordSettingsView::hand_off_candidates`, which an earlier peer cannot encode or decode.
    /// Version 45 lets a thread link several pull requests: `ThreadPullRequest` carries `links` and the
    /// detail of one `focus`, `GetThreadPullRequest` names the focus, and `UnlinkPullRequest` and
    /// `RefreshPullRequest` name the link (`link_revision`), which an earlier peer could not decode.
    /// Version 46 adds free-text problem reports (`ImprovementCommand::PrepareManualIssue`,
    /// `ImprovementQuery::GetIssueReporting`, `ImprovementEvent::IssueReportingChanged`,
    /// `ConfirmIssueSubmission::expected_account`) and two Features sections
    /// (`FeatureSection::SelfImprovement`, `FeatureSection::IssueReporting`, with their values
    /// and patch keys), so an earlier core or client cannot parse them.
    /// Version 47 adds the trials of an evaluation member (`list_evaluation_trials`,
    /// `get_evaluation_trial`, `get_evaluation_transcript`) and makes `EvaluationGroupDetail::notice` a
    /// structured value with `notice_pending`, which an earlier core cannot decode (it denies unknown
    /// fields).
    /// Version 48 adds `DiscordSourceView::{guild_name, channel_name}`,
    /// `ProjectDiscordSettingsView::guild_hints` (the names of the saved guilds, channels and the roles
    /// to choose from) and `DiscordBindingView::{waiting, posts}` (what waits and the posts handed on,
    /// by display name), all for the owner's screen only, which an earlier peer cannot encode or decode.
    /// Version 49 adds the Features section `WebAccess` (`FeatureSettingsPatch::web_access`,
    /// `FeatureValues::web_access`, `FeatureSettingsView::web_access`), which an earlier peer cannot
    /// encode or decode (it denies unknown fields and cannot decode the new section).
    /// Version 50 adds `LinkOrigin::Automatic` and `LinkView::source` (the run and call an automatic
    /// pull request link came from), which an earlier peer cannot decode (it denies unknown variants
    /// and fields).
    /// Version 51 adds the run roles `explorer`, `web_researcher`, `multimodal_looker` and `evaluator`
    /// (`RunRole`), which an earlier peer cannot decode (it denies unknown variants).
    /// Version 52 adds the project layout (`WorkspaceCommand::SetProjectLayout`,
    /// `WorkspaceQuery::GetProjectLayout`, `WorkspaceReply::ProjectLayout`), which an earlier peer
    /// cannot decode (it denies unknown variants).
    /// Version 53 adds `QuotaRouting::waiting` (how many new runs wait for a stopped profile), which an
    /// earlier peer cannot decode (it denies unknown fields).
    /// Version 54 adds the Claude Agent SDK sign-in to the auth and settings areas (`LoginMethod::ClaudeAgentSdk`,
    /// `CredentialSlot::sdk`, `StartLogin::draft`, `SaveProvider::sign_in`, `FetchProviderModels::sign_in`), which an
    /// earlier peer cannot decode (it denies unknown variants and fields).
    /// Version 55 adds `ThreadCleanupFeature::closed_lane_archive_after_days`, which an earlier peer cannot decode (it
    /// denies unknown fields).
    /// Version 56 adds effective archive/pin flags and sidebar tree metadata to `ThreadSummary`.
    /// Version 57 adds `InputReceipt::not_delivered`, which an earlier peer cannot decode (it denies unknown
    /// fields).
    /// Version 58 adds `LaneManagementAction::Move`, `LaneManagementState::lead_execution`,
    /// `LanesQuery::GetThreadLaneManagement` and four `LaneManagementError` values, which an earlier
    /// peer cannot decode (it denies unknown variants and fields).
    /// Version 59 adds the settings command `save_resident_session_limit` and `SettingsSnapshot::resident_sessions`,
    /// which an earlier peer cannot decode (it denies unknown variants and fields).
    /// Version 60 adds `RunSummary::automatic_wake_failure` and `ObservedStop::AutomaticWakeFailure`, which an earlier
    /// peer cannot decode (it denies unknown fields and variants).
    /// Version 61 adds `LaneSummary::latest_report_unreadable`, which an earlier peer cannot decode (it
    /// denies unknown fields).
    /// Version 62 adds `RunWaitingKind::ResidentSession` (a running run queued for a Claude Agent SDK resident place),
    /// which an earlier peer cannot decode (it denies unknown variants).
    /// Version 63 adds `RequestTiming::generation_tokens_per_second_x10` and `RequestTiming::generation_ttft_ms`,
    /// which an earlier peer cannot decode (it denies unknown fields).
    /// Version 64 adds `CoreStatus::tool_sandbox` (the tool sandbox backend and its guarantee level,
    /// ADR 0052), which an earlier peer cannot decode (it denies unknown fields).
    /// Version 65 adds `EvaluationGroupSummary::member_counts` and `EvaluationGroupSummary::trial_counts`, which an
    /// earlier peer cannot decode (it denies unknown fields).
    /// Version 66 adds `LanePage::unreadable_lanes` (ListLanes), which an earlier peer cannot decode (it denies
    /// unknown fields).
    /// Version 67 adds `AttributeReach::fast_not_enabled`, `ProviderView::supports_fast` and
    /// `ProviderInput::OpenaiCompatible::supports_fast` (Custom providers offer Fast only when it is
    /// turned on), which an earlier peer cannot decode (it denies unknown fields).
    /// Version 68 adds the Features section `RunJs` (`FeatureSection::RunJs`, `FeatureValues::run_js`,
    /// `FeatureSettingsPatch::run_js`, `FeatureSettingsView::run_js`), which an earlier peer cannot
    /// encode or decode (it denies unknown fields and variants).
    /// Version 69 makes every settings save of the user configuration apply it to the running core;
    /// an earlier core leaves that to `reload_models`, which a version 69 client offers only after a
    /// failed apply.
    /// Version 70 adds `LaneReportView::artifact_refs` (`LaneReportRefView`) and
    /// `QuestionGroupContextView::unreadable_reports`, which an earlier peer cannot decode (it denies unknown
    /// fields).
    /// Version 71 adds `PlanNodeView::link` (`PlanNodeLink`) and `PlanSummary::lane_leaves` to the
    /// conversation plan views and raises the bound of a conversation plan tree page to 48 KiB,
    /// which an earlier peer refuses (its bound is 16 KiB).
    /// Version 72 adds `LanesQuery::ListLeadAttention`, `LanesReply::LeadAttention`, `LeadAttentionPage`,
    /// `LaneDetail::attention_unreadable` and `LaneSummary::{latest_report_seq, latest_report_preview}`, which an
    /// earlier peer cannot decode (it denies unknown fields and variants).
    /// Version 73 adds `CommittedMessage::submission_id`, which an earlier peer cannot decode (it denies unknown fields).
    /// Version 74 adds `MessageRole::AgentInput` and `CommittedMessage::agent_input` (`AgentInputView`), which an
    /// earlier peer cannot decode (it denies unknown variants and fields).
    /// Version 75 adds the cloud provider token (`AuthCommand::{StoreCloudToken, RemoveCloudToken,
    /// RefreshCloudCredential}`, `AuthQuery::GetCloudCredential`, `AuthReply::CloudCredential`,
    /// `AuthEvent::CloudCredentialChanged` and three `AuthOperationKind` values), which an earlier
    /// peer cannot decode (it denies unknown variants).
    /// Version 76 adds `HandshakeReply::Starting` (`StartupStep`), which a core that is still starting sends
    /// before its final answer and an earlier client cannot decode.
    /// Version 77 adds `ReportRefView` (`LaneReportView::artifact_refs`, `QuestionContextReport::refs`) with
    /// `RefResolution`, and `unreadable_refs`; an earlier peer cannot decode them (it denies unknown fields).
    /// Version 78 adds `SnapshotView::diff_totals` and `PullRequestCardView::diff_totals` (`DiffTotalsView`),
    /// which an earlier peer cannot decode (it denies unknown fields).
    /// Version 79 adds `QuestionGroupContextView::refs`/`unreadable_refs` (`QuestionRefView`, `QuestionRefClaim`,
    /// `QuestionRefOrigin`), the `RefResolution` variants `lane_report`, `plan_task`, `run`, and
    /// `QuestionGroupInfo::superseded_by`/`replaces`; an earlier peer cannot decode them (it denies unknown fields).
    /// Version 80 raises the bounds of a question view's group title and body to 4,096 bytes, which
    /// an earlier peer refuses (its bound is 2,048 bytes).
    /// Version 81 adds `QuestionRefOrigin::{wake, lead_and_wake}`, the `reminder` claim and resolution, and
    /// `QuestionGroupContextView::wake`; an earlier peer cannot decode them.
    /// Version 82 adds `SettingsOperationView::route_append`,
    /// `SettingsQuery::GetRouteAppendReport` and `SettingsReply::RouteAppendReport`, which an earlier
    /// peer cannot decode (it denies unknown fields and variants).
    /// Version 83 adds `SettingsCommand::{PrepareGeneratedRoutes, AddGeneratedRoutes}` with their
    /// `SettingsOperationKind` values, `SettingsQuery::GetGeneratedRoutePreview` and
    /// `SettingsReply::GeneratedRoutePreview`, which an earlier peer cannot decode (it denies unknown
    /// variants).
    /// Version 84 adds `BindingSettingsView::image_input`, which an earlier peer cannot decode (it denies
    /// unknown fields).
    /// Version 85 adds `LanesQuery::ListLaneRecordIssues`, `LanesReply::LaneRecordIssues`
    /// (`LaneRecordIssue`, `LaneRecordIssueKind`) and `LaneManagementResult::withdrawn_instructions`; an
    /// earlier peer cannot decode them (it denies unknown variants and fields).
    /// Version 86 adds `MemoryPage::unreadable_lessons` and allows a `MemoryId` of up to 512 bytes;
    /// an earlier peer refuses both.
    pub const CURRENT: Self = Self(86);
}

/// A feature a core may offer. Definitions only: the presence of a variant
/// here says nothing about any core implementing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Capability {
    #[serde(rename = "conversation.v1")]
    Conversation,
    #[serde(rename = "commands.v1")]
    Commands,
    #[serde(rename = "queries.v1")]
    Queries,
    #[serde(rename = "snapshot_events.v1")]
    SnapshotEvents,
    #[serde(rename = "input_receipts.v1")]
    InputReceipts,
    #[serde(rename = "approvals.v1")]
    Approvals,
    #[serde(rename = "questions.v1")]
    Questions,
    #[serde(rename = "committed_bodies.v1")]
    CommittedBodies,
    #[serde(rename = "safe_restart.v1")]
    SafeRestart,
    #[serde(rename = "setup_assistant.v1")]
    SetupAssistant,
    /// Offered only by a cluster core that accepts federation peers.
    #[serde(rename = "federation.v1")]
    Federation,
}

impl Capability {
    /// Every capability this crate can name, in canonical order.
    pub const ALL: [Capability; 11] = [
        Self::Commands,
        Self::Queries,
        Self::SnapshotEvents,
        Self::InputReceipts,
        Self::Approvals,
        Self::Questions,
        Self::CommittedBodies,
        Self::SafeRestart,
        Self::SetupAssistant,
        Self::Conversation,
        Self::Federation,
    ];

    /// What a core serving this protocol version offers: the capabilities with an
    /// implementation behind them, listed explicitly. A core must advertise this
    /// and not [`Self::ALL`]: a name existing in the protocol says nothing about
    /// an implementation. `SafeRestart` is absent until the restart transaction
    /// is implemented.
    pub const IMPLEMENTED: [Capability; 8] = [
        Self::Commands,
        Self::Queries,
        Self::SnapshotEvents,
        Self::InputReceipts,
        Self::Approvals,
        Self::Questions,
        Self::CommittedBodies,
        Self::Conversation,
    ];

    /// The wire spelling.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Commands => "commands.v1",
            Self::Queries => "queries.v1",
            Self::SnapshotEvents => "snapshot_events.v1",
            Self::InputReceipts => "input_receipts.v1",
            Self::Approvals => "approvals.v1",
            Self::Questions => "questions.v1",
            Self::CommittedBodies => "committed_bodies.v1",
            Self::SafeRestart => "safe_restart.v1",
            Self::SetupAssistant => "setup_assistant.v1",
            Self::Conversation => "conversation.v1",
            Self::Federation => "federation.v1",
        }
    }

    /// Resolve a wire spelling; `None` for names this crate does not know.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.name() == name)
    }
}

impl From<Capability> for CapabilityName {
    fn from(capability: Capability) -> Self {
        CapabilityName::new(capability.name()).expect("capability names are valid ids")
    }
}

/// Which program and version a peer is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildInfo {
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

impl BuildInfo {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("build.name", &self.name, MAX_NAME_BYTES, false)?;
        check_line("build.version", &self.version, MAX_NAME_BYTES, false)?;
        if let Some(revision) = &self.revision {
            check_line("build.revision", revision, MAX_NAME_BYTES, false)?;
        }
        Ok(())
    }
}

/// Claimed local interface for audit display only; never transport authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalSurface {
    Desktop,
    Cli,
    /// A relay to a federated peer core. It may use only the federation namespace and the
    /// core status; like the others the claim is self-declared.
    Federation,
}

/// First frame, client to core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientHello {
    pub supported_versions: Vec<ProtocolVersion>,
    /// The connection is useless without these; the core rejects if it lacks one.
    pub required_capabilities: Vec<CapabilityName>,
    /// Used when present; unknown names are ignored.
    pub optional_capabilities: Vec<CapabilityName>,
    pub client_build: BuildInfo,
    pub client_instance_id: ClientId,
    /// Refuse to talk to any other core.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired_core: Option<CoreIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_surface: Option<LocalSurface>,
}

const MAX_HELLO_VERSIONS: usize = 16;
const MAX_HELLO_CAPABILITIES: usize = 32;

impl ClientHello {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.supported_versions.is_empty() {
            return Err(ValidationError::Empty {
                field: "supported_versions",
            });
        }
        check_count(
            "supported_versions",
            self.supported_versions.len(),
            MAX_HELLO_VERSIONS,
        )?;
        check_count(
            "required_capabilities",
            self.required_capabilities.len(),
            MAX_HELLO_CAPABILITIES,
        )?;
        check_count(
            "optional_capabilities",
            self.optional_capabilities.len(),
            MAX_HELLO_CAPABILITIES,
        )?;
        self.client_build.validate()
    }
}

/// Core lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoreState {
    Starting,
    Ready,
    /// Finishing in-flight work before it stops accepting new work.
    Quiescing,
    /// Refusing new work while shutting down.
    Draining,
    Restarting,
    Failed,
}

/// Why a core stays alive when no client is connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionReason {
    /// A published reindex request has pending targets, even with no client.
    PendingReindex,
    ActiveTurn,
    ToolExecution,
    WaitingLane,
    BackgroundShellJob,
    PendingApproval,
    PendingQuestion,
    ConnectedClients,
    /// Web delivery is enabled even when no browser is connected.
    WebServing,
    /// A CLI invocation (`evorch run`) is running; it retains the core even
    /// while its own connection is the only sign of it.
    CliInvocation,
    /// A CLIENT preview has a finite control-reconnection grace period.
    /// This is not a live client, helper watcher, or executing tool.
    RendererReconnectGrace,
}

/// How much work is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityCounts {
    pub turns: u32,
    pub tool_calls: u32,
    pub waiting_lanes: u32,
    pub shell_jobs: u32,
    pub clients: u32,
}

/// What a core is doing and why it stays up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoreStatus {
    pub state: CoreState,
    pub retention_reasons: Vec<RetentionReason>,
    pub running: ActivityCounts,
    pub tool_sandbox: ToolSandbox,
}

/// The tool sandbox backend of the core's platform (ADR 0052). Each backend is
/// one guarantee level, so clients must not present them as equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSandbox {
    /// bubblewrap on Linux: the full guarantee level.
    Bubblewrap,
    /// Seatbelt on macOS: an explicitly weaker level than the Linux sandbox.
    Seatbelt,
    /// No backend on this platform; tools that need the sandbox stay disabled.
    #[default]
    Unavailable,
}

/// Sizes both peers honour for the life of a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireLimits {
    /// Longest frame payload, in bytes.
    pub max_frame_bytes: u32,
    /// Longest body chunk, in bytes.
    pub max_body_chunk_bytes: u32,
    /// Requests a client may have unanswered at once.
    pub max_in_flight_requests: u32,
    /// Events queued per subscription before it is declared slow.
    pub subscription_queue_events: u32,
    /// Bytes queued per subscription before it is declared slow.
    pub subscription_queue_bytes: u32,
}

impl Default for WireLimits {
    fn default() -> Self {
        Self {
            max_frame_bytes: DEFAULT_FRAME_BYTES,
            max_body_chunk_bytes: DEFAULT_BODY_CHUNK_BYTES,
            max_in_flight_requests: 64,
            subscription_queue_events: 1024,
            subscription_queue_bytes: 4 * 1024 * 1024,
        }
    }
}

impl WireLimits {
    /// Reject limits a peer must not accept: zero, absurd, or inconsistent.
    pub fn validate(&self) -> Result<(), ValidationError> {
        let out_of_range = |field, reason| ValidationError::OutOfRange { field, reason };
        if self.max_frame_bytes == 0 || self.max_frame_bytes > HARD_MAX_FRAME_BYTES {
            return Err(out_of_range("max_frame_bytes", "must be 1..=16 MiB"));
        }
        if self.max_body_chunk_bytes == 0
            || u64::from(self.max_body_chunk_bytes) * 6 + 4096 > u64::from(self.max_frame_bytes)
        {
            return Err(out_of_range(
                "max_body_chunk_bytes",
                "a chunk must fit a frame after JSON escaping",
            ));
        }
        if !(1..=1024).contains(&self.max_in_flight_requests) {
            return Err(out_of_range("max_in_flight_requests", "must be 1..=1024"));
        }
        if !(1..=65_536).contains(&self.subscription_queue_events) {
            return Err(out_of_range(
                "subscription_queue_events",
                "must be 1..=65536",
            ));
        }
        if self.subscription_queue_bytes < self.max_frame_bytes {
            return Err(out_of_range(
                "subscription_queue_bytes",
                "must hold at least one frame",
            ));
        }
        Ok(())
    }
}

/// Core's answer when it accepts a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerHello {
    pub protocol_version: ProtocolVersion,
    pub capabilities: Vec<Capability>,
    pub server_build: BuildInfo,
    pub core: CoreIdentity,
    /// Projection/cursor epoch. It may advance within a process; use lifecycle
    /// management query bindings, not this value, for administrative CAS.
    pub instance_epoch: InstanceEpoch,
    pub limits: WireLimits,
    pub status: CoreStatus,
}

impl ServerHello {
    pub fn has(&self, capability: Capability) -> bool {
        self.capabilities.contains(&capability)
    }
}

/// Why a core refused a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    UnsupportedVersion,
    MissingCapabilities,
    CoreMismatch,
    InvalidHello,
    CoreNotReady,
}

/// What the user or client should do about a rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecommendedAction {
    UpgradeClient,
    UpgradeCore,
    /// Restart the client; running work in the core is untouched.
    RestartClient,
    /// Restart the core at a safe point.
    RestartCore,
    RetryLater,
    None,
}

/// Core's answer when it refuses a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandshakeRejected {
    pub reason: RejectReason,
    pub message: String,
    pub supported_versions: Vec<ProtocolVersion>,
    pub missing_capabilities: Vec<CapabilityName>,
    pub recommended_action: RecommendedAction,
}

/// Interim answer of a core that accepted the connection but is still starting.
/// Sent only after the version and core identity of the hello passed; zero or
/// more precede the final [`HandshakeReply::Accepted`] or
/// [`HandshakeReply::Rejected`]. The client sends nothing else meanwhile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub enum StartupStep {
    /// Classifying and scanning what was interrupted, before restoring it.
    PreparingRecovery,
    /// Restoring one recovery component; `current` counts from 1.
    RestoringWork { current: u32, total: u32 },
    /// Starting the services and the management after the recovery.
    StartingServices,
}

impl StartupStep {
    /// # Errors
    /// [`ValidationError`] unless `1 <= current <= total`.
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::RestoringWork { current, total } if *current == 0 || current > total => {
                Err(ValidationError::OutOfRange {
                    field: "startup_step.current",
                    reason: "it must be between 1 and total",
                })
            }
            _ => Ok(()),
        }
    }
}

/// The core's answer to a [`ClientHello`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum HandshakeReply {
    Accepted(ServerHello),
    Rejected(HandshakeRejected),
    /// Not final: see [`StartupStep`].
    Starting(StartupStep),
}

/// What a core is willing to speak, as input to [`negotiate`].
#[derive(Debug, Clone, Copy)]
pub struct ServerOffer<'a> {
    pub core: &'a CoreIdentity,
    pub versions: &'a [ProtocolVersion],
    pub capabilities: &'a [Capability],
}

/// The outcome of a successful negotiation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Negotiated {
    pub version: ProtocolVersion,
    /// Offered capabilities the client asked for, in canonical order.
    pub capabilities: Vec<Capability>,
}

/// Pure negotiation rule shared by every core implementation and test fake.
pub fn negotiate(
    hello: &ClientHello,
    offer: &ServerOffer<'_>,
) -> Result<Negotiated, HandshakeRejected> {
    let reject = |reason, message: String, missing, action| HandshakeRejected {
        reason,
        message,
        supported_versions: offer.versions.to_vec(),
        missing_capabilities: missing,
        recommended_action: action,
    };

    if let Err(error) = hello.validate() {
        return Err(reject(
            RejectReason::InvalidHello,
            error.to_string(),
            Vec::new(),
            RecommendedAction::UpgradeClient,
        ));
    }
    if let Some(desired) = &hello.desired_core
        && desired != offer.core
    {
        return Err(reject(
            RejectReason::CoreMismatch,
            "this core is not the one the client asked for".to_owned(),
            Vec::new(),
            RecommendedAction::None,
        ));
    }

    let Some(version) = hello
        .supported_versions
        .iter()
        .filter(|v| offer.versions.contains(v))
        .max()
        .copied()
    else {
        let client_max = hello.supported_versions.iter().max();
        let server_max = offer.versions.iter().max();
        let action = if client_max < server_max {
            RecommendedAction::UpgradeClient
        } else {
            RecommendedAction::UpgradeCore
        };
        return Err(reject(
            RejectReason::UnsupportedVersion,
            "no protocol version is supported by both sides".to_owned(),
            Vec::new(),
            action,
        ));
    };

    let offered = |name: &CapabilityName| {
        Capability::from_name(name.as_str()).filter(|c| offer.capabilities.contains(c))
    };
    let missing: Vec<CapabilityName> = hello
        .required_capabilities
        .iter()
        .filter(|name| offered(name).is_none())
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Err(reject(
            RejectReason::MissingCapabilities,
            "the core lacks a capability the client requires".to_owned(),
            missing,
            RecommendedAction::UpgradeCore,
        ));
    }

    let wanted: Vec<Capability> = hello
        .required_capabilities
        .iter()
        .chain(&hello.optional_capabilities)
        .filter_map(offered)
        .collect();
    let capabilities = Capability::ALL
        .into_iter()
        .filter(|c| wanted.contains(c))
        .collect();
    Ok(Negotiated {
        version,
        capabilities,
    })
}

impl CoreStatus {
    /// Bound a status received from a peer.
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_count("retention_reasons", self.retention_reasons.len(), 16)
    }
}

const MAX_REJECTION_MESSAGE_BYTES: usize = 8 * 1024;

impl ServerHello {
    /// Check everything a peer-supplied hello carries before a connection is
    /// built on it: build identity, status and limits. The version, core
    /// identity and capabilities are checked against the client's request by
    /// the caller.
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.server_build.validate()?;
        self.status.validate()?;
        check_count(
            "capabilities",
            self.capabilities.len(),
            Capability::ALL.len(),
        )?;
        self.limits.validate()
    }
}

impl HandshakeRejected {
    /// Bound a rejection received from a peer.
    pub fn validate(&self) -> Result<(), ValidationError> {
        crate::validation::check_bytes(
            "message",
            &self.message,
            MAX_REJECTION_MESSAGE_BYTES,
            true,
        )?;
        check_count(
            "supported_versions",
            self.supported_versions.len(),
            MAX_HELLO_VERSIONS,
        )?;
        check_count(
            "missing_capabilities",
            self.missing_capabilities.len(),
            MAX_HELLO_CAPABILITIES,
        )
    }
}

#[cfg(test)]
mod renderer_retention_tests {
    use super::*;

    #[test]
    fn reconnect_grace_has_an_independent_wire_reason() {
        let wire = serde_json::json!({
            "state": "ready",
            "retention_reasons": ["renderer_reconnect_grace"],
            "running": {
                "turns": 0, "tool_calls": 0, "waiting_lanes": 0,
                "shell_jobs": 0, "clients": 0
            },
            "tool_sandbox": "unavailable"
        });
        let status: CoreStatus = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            status.retention_reasons,
            [RetentionReason::RendererReconnectGrace]
        );
        assert_eq!(status.running, ActivityCounts::default());
        assert_eq!(serde_json::to_value(status).unwrap(), wire);
    }
}
