//! モデル呼び出しの境界トレイト。
//!
//! runtime はモデル名・プロバイダ選択のロジックを一切持たない (issue #7 の
//! ルーティング委譲要件)。

use agents::Role;
use async_trait::async_trait;
use providers::{ChatResponse, Message, ToolSpec};

use crate::error::RuntimeError;

/// Explicit per-run provider selection; `None` model uses the profile default.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelPreference {
    pub profile: String,
    pub model: Option<String>,
    /// Speed of this selection. Standard (the default) sends no `service_tier`.
    #[serde(default, skip_serializing_if = "config::ModelSpeed::is_default")]
    pub speed: config::ModelSpeed,
    /// Daybreak of this selection. Off (the default) sends nothing.
    #[serde(default, skip_serializing_if = "config::DaybreakAccess::is_default")]
    pub daybreak: config::DaybreakAccess,
    /// Reasoning effort sent with this selection; `None` uses the provider default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

/// An input-scoped selection update. Keep never consults a thread's saved choice.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelPreferenceUpdate {
    #[default]
    Keep,
    RoleDefault,
    Explicit(Box<ModelPreference>),
}

impl ModelPreferenceUpdate {
    /// Keep inbox messages small; only explicit updates allocate a selection.
    pub fn explicit(value: ModelPreference) -> Self {
        Self::Explicit(Box::new(value))
    }

    pub fn selection(&self) -> Option<Option<ModelPreference>> {
        match self {
            Self::Keep => None,
            Self::RoleDefault => Some(None),
            Self::Explicit(value) => Some(Some((**value).clone())),
        }
    }
}

/// The member a run pinned in one role chain, kept in run snapshots (ADR 0030).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutePinRecord {
    /// Affinity key of the chain (role, or role and category).
    pub chain: String,
    /// Position in the expanded chain; re-located by profile and model if it moved.
    pub position: usize,
    pub profile: String,
    pub model: String,
    /// Speed and Daybreak of the pinned member. A record saved before they existed
    /// has none, which reads as standard / off.
    #[serde(default, skip_serializing_if = "config::ModelAttributes::is_default")]
    pub attributes: config::ModelAttributes,
}

/// Which models a summary request may use when `agents.roles.compactor` has a chain
/// (ADR 0030). Without a compactor chain only [`Self::Whole`] is used: the running role's
/// chain, from the run's pin, as one request. Otherwise every candidate is its own request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SummaryStage {
    /// The running role's chain from the run's pin, falling back along the chain. The route
    /// of every summary that is not staged.
    #[default]
    Whole,
    /// Only the member at this position of the running role's chain.
    Role(usize),
    /// Only the member at this position of the compactor's chain.
    Compactor(usize),
}

/// 1 回のモデル呼び出し (agent-loop の complete) の相関文脈。
///
/// agent-loop は実行中 run の [`RunId`](crate::RunId) をここへ載せて
/// [`AgentModel::complete`] へ渡す。production 実装はこれを provider request
/// の観測相関 (`ChatRequest.observation`) へ写し、provider attempt 観測イベント
/// へ run 相関を stamp する。テスト・demo 実装は受け取って無視してよい
/// (`_invocation`)。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgentInvocationContext {
    /// System destination for this Agent request, not the router's next pin.
    #[doc(hidden)]
    pub model_system_destination: Option<routing::MemberKey>,
    /// モデル呼び出しを行う run の ID ([`crate::RunId`] の表示形式)。
    pub run_id: String,
    pub model_preference: Option<ModelPreference>,
    pub review_basis: Option<crate::ReviewBasis>,
    pub category: Option<String>,
    /// 呼び出しの目的。provider 観測イベントへ写し、usage 集計で付随コストを区別する。
    pub purpose: event_bus::RequestPurpose,
    /// Logical input identity; model retries must retain this context unchanged.
    pub turn: Option<providers::RequestTurnContext>,
    /// Where the provider attempts made for this call are noted. Observation
    /// only: it reaches no wire request.
    pub attempts: Option<providers::AttemptLog>,
    /// Where the request sent for this call is published for `/btw`. Observation
    /// only: it reaches no wire request and never differs between contexts.
    pub btw: Option<crate::btw::BtwPublisher>,
    /// The run-owned prompt-cache input diagnosis state (Agent requests only). Observation only:
    /// it reaches no wire request and never differs between contexts.
    pub cache_observation: Option<providers::cache_observation::AgentCacheObservation>,
    /// Why the run's next SDK request is a continuation boundary. Observation of facts only:
    /// it reaches no wire request, authorises nothing, and never differs between contexts.
    pub sdk_boundary: Option<providers::sdk_boundary::SdkBoundary>,
    /// Which models a summary request may use. Only read for a summary without a model preference.
    #[doc(hidden)]
    pub summary_stage: SummaryStage,
    /// What the run's raw history says about offering native video reading, for the requests
    /// that send the run's history. Never stored; the default is the history nobody classified,
    /// which gets neither the declaration nor a projection.
    #[doc(hidden)]
    pub video_history: providers::message::video::HistoryVideo,
}

/// What a host-summary boundary is staged for: the run's next Agent request as the checkpoint will
/// leave it (`after`), the conversation the run's session holds before it (`before`), and the
/// boundary that names the compaction.
pub struct SdkBoundaryRequest<'a> {
    pub invocation: &'a AgentInvocationContext,
    pub role: Role,
    pub boundary: &'a providers::sdk_boundary::SdkBoundary,
    pub before: &'a [Message],
    pub after: &'a [Message],
    pub tools: &'a [ToolSpec],
    /// The session the run holds waits on the results of the last tool batch `before` ends in
    /// (some or all of its results may follow it), and `after` is the conversation without that
    /// batch. The session is stopped kill-first and its calls are never answered.
    pub open_batch: bool,
    /// The boundary completes one that stopped the run's session and was not committed, or asks
    /// a read-only question (`restart_summary_finding`) before any summary is decided. Its
    /// target is resolved on a copy of the run's affinity, so that nothing the run's later
    /// requests decide from is pinned or recorded by the preparation.
    pub recovery: bool,
}

/// Whether anything of a main call's invocation was put on the wire. `Unknown` for a model that
/// does not report it (nothing is then assumed); `Unsent` from the start of a routed invocation
/// until the moment right before `structured::send`; `Sent` from then on, never again `Unsent`.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct SendMark(std::sync::atomic::AtomicU8);

impl SendMark {
    const UNSENT: u8 = 1;
    const SENT: u8 = 2;

    /// The routed invocation began and nothing was sent yet.
    pub fn mark_unsent(&self) {
        self.0
            .fetch_max(Self::UNSENT, std::sync::atomic::Ordering::SeqCst);
    }

    /// The request is about to be put on the wire. Irreversible.
    pub fn mark_sent(&self) {
        self.0
            .fetch_max(Self::SENT, std::sync::atomic::Ordering::SeqCst);
    }

    /// A routed invocation that sent nothing: the only state in which the run's "a provider
    /// request started" flag may be restored.
    pub fn unsent(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst) == Self::UNSENT
    }
}

/// Resolves while the run's quiesce coordinator wants an acknowledgement from the run, so that a
/// request that waits for a resident SDK place can leave the wait (see
/// `compose::resident_launch`). Never resolves for a call that cannot withdraw.
#[doc(hidden)]
#[derive(Clone)]
pub struct ResidentYield(
    std::sync::Arc<dyn Fn() -> futures_util::future::BoxFuture<'static, ()> + Send + Sync>,
);

impl ResidentYield {
    /// A yield that resolves when the future `signal` makes returns.
    pub fn new<F, Fut>(signal: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        Self(std::sync::Arc::new(move || Box::pin(signal())))
    }

    /// Resolves when an acknowledgement is wanted from the run.
    pub async fn requested(&self) {
        (self.0)().await;
    }
}

impl std::fmt::Debug for ResidentYield {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ResidentYield")
    }
}

/// What a run's main model call tells the routed model that serves it. Not part of any request:
/// it never reaches a provider.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct MainCall {
    /// Set only when the call may leave a wait for a resident SDK place (not a release round, not
    /// a recovered request).
    pub resident_yield: Option<ResidentYield>,
    /// Whether anything of the invocation was sent.
    pub send: SendMark,
    /// Set by `compose` only for the call's final refusal that is a refusal of the reasoning
    /// effort made before anything of the call was put on the wire (a refusal by the SDK
    /// backend's effort syntax, or by the effort capability its launched session reported). Never
    /// inferred from a message, an event or the history.
    pub(crate) unsent_refusal: std::sync::atomic::AtomicBool,
}

impl MainCall {
    /// Whether the invocation was routed and nothing of it was sent.
    pub fn unsent(&self) -> bool {
        self.send.unsent()
    }

    /// The call ends in a refusal of the reasoning effort that nothing of the call preceded.
    pub(crate) fn note_unsent_refusal(&self) {
        self.unsent_refusal
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether the call's final refusal was an unsent refusal of the reasoning effort.
    pub fn unsent_refusal(&self) -> bool {
        self.unsent_refusal
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// The resident place a restart summary waited for, with the preparation marker of its run:
/// opaque, given back to the model that made it ([`AgentModel::prepare_sdk_boundary_placed`]).
/// Dropping it removes the marker and counts the place back once.
#[doc(hidden)]
#[derive(Debug)]
pub struct RestartPlace(pub(crate) providers::PreparedLaunch);

/// What the first request after a completed summary boundary (B) must be, for the session that
/// the boundary was staged for to be the one that answers it: the route and the settings that
/// the session's identity is made of, and the tools it was given.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkFirstRequest {
    pub route: routing::ResolvedRoute,
    pub max_tokens: Option<u64>,
    pub reasoning_effort: Option<String>,
    pub edit_tool: config::EditToolConfig,
    pub tools: Vec<String>,
}

impl SdkFirstRequest {
    pub(crate) fn of(
        route: &routing::ResolvedRoute,
        edit_tool: config::EditToolConfig,
        chat: &providers::ChatRequest,
    ) -> Self {
        Self {
            route: route.clone(),
            max_tokens: chat.max_tokens,
            reasoning_effort: chat.reasoning_effort.clone(),
            edit_tool,
            tools: chat.tools.iter().map(|tool| tool.name.clone()).collect(),
        }
    }

    /// What differs between this request and `other`, named for the reason a refusal gives.
    pub(crate) fn differences(&self, other: &Self) -> Vec<&'static str> {
        [
            (self.route != other.route, "route"),
            (self.max_tokens != other.max_tokens, "output limit"),
            (
                self.reasoning_effort != other.reasoning_effort,
                "reasoning effort",
            ),
            (self.edit_tool != other.edit_tool, "editing tool"),
            (self.tools != other.tools, "tools"),
        ]
        .into_iter()
        .filter_map(|(differs, what)| differs.then_some(what))
        .collect()
    }
}

/// The refusal of a request that is not the one the Claude Agent SDK summary boundary it follows
/// was prepared for. Nothing was sent.
pub(crate) fn sdk_recovery_refused(cause: &str) -> RuntimeError {
    RuntimeError::Model {
        reason: format!(
            "the first request after the completed Claude Agent SDK summary boundary goes only to the request it was prepared for, and {cause}; nothing was sent"
        ),
    }
}

/// Why the host-summary boundary was not prepared or not adopted. The run's earlier state is
/// as it was before the preparation, except where the text says a commit already happened.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SdkBoundaryRefusal(pub String);

/// A session started for the boundary and ready (Messages 0), holding the run's slot. Being
/// prepared is not a permission to infer: the first request the host allows after its commit
/// is the one that reaches it, once [`Self::adopt`] made it the run's session.
pub struct PreparedSdkBoundary {
    candidate: providers::provider::claude_agent_sdk::StagedCandidate,
    first: Option<SdkFirstRequest>,
}

impl PreparedSdkBoundary {
    pub(crate) fn new(
        candidate: providers::provider::claude_agent_sdk::StagedCandidate,
        first: Option<SdkFirstRequest>,
    ) -> Self {
        Self { candidate, first }
    }

    /// The request the candidate was started for (the identity of its session): what the
    /// request that follows the boundary must be.
    pub(crate) fn first_request(&self) -> Option<&SdkFirstRequest> {
        self.first.as_ref()
    }

    /// Makes the session the run's own, after the host committed `checkpoint`.
    ///
    /// # Errors
    /// The session's record could not be saved; the session is released.
    pub fn adopt(self, boundary_id: &str, checkpoint: &str) -> Result<(), SdkBoundaryRefusal> {
        self.candidate
            .adopt(boundary_id, checkpoint)
            .map_err(|error| SdkBoundaryRefusal(error.to_string()))
    }
}

/// Final-review candidates as configured, plus the same-route overlap with the Worker chain.
///
/// The overlap is observation only: `models` is never filtered or reordered because of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewCandidates {
    pub models: Vec<config::ChainEntryConfig>,
    pub overlap: Option<config::ReviewRouteOverlap>,
}

impl ReviewCandidates {
    /// Candidates with no Worker-chain overlap.
    pub fn new(models: Vec<config::ChainEntryConfig>) -> Self {
        Self {
            models,
            overlap: None,
        }
    }
}

/// One immutable recovery model plus the concrete identity it represents.
/// Mutable wrappers retain their invocation semantics without hiding reloads.
pub struct RecoveryModelSnapshot {
    pub generation: std::sync::Arc<dyn AgentModel>,
    pub model: std::sync::Arc<dyn AgentModel>,
}

/// ロール実行のためのモデル呼び出し境界。
///
/// role→model の解決・フォールバックは v01-routing-profiles がこの境界の実装として
/// 提供する。runtime は model 名を一切持たない。このトレイトは「ロールと会話と
/// ツール定義を渡して応答を受け取る」ことのみを規定し、`role` は実装側
/// (routing profiles) がモデル解決に使う引数である。
#[async_trait]
pub trait AgentModel: Send + Sync {
    #[doc(hidden)]
    fn prompt_config(&self) -> Option<&config::Config> {
        None
    }

    /// Whether the request `invocation` would carry, were the saved run with `pins` continued
    /// with it, is served by the Claude Agent SDK backend. A read of the configuration and the
    /// saved pins only: nothing is pinned, restored or registered. A model that does no routing
    /// serves nothing on the SDK.
    #[doc(hidden)]
    fn continuation_uses_sdk(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        _pins: &[RoutePinRecord],
    ) -> Result<bool, RuntimeError> {
        Ok(false)
    }

    #[doc(hidden)]
    fn initial_prompt_selection(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        _requires_tools: bool,
    ) -> Result<Option<crate::InitialPromptSelection>, RuntimeError> {
        Ok(None)
    }

    /// The candidates a summary of `invocation` tries one request at a time, in order: the
    /// run's own model, the compactor's chain (`agents.roles.compactor`), then the rest of the
    /// running role's chain. The default is the one request a summary always was.
    #[doc(hidden)]
    fn summary_stages(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
    ) -> Vec<SummaryStage> {
        vec![SummaryStage::Whole]
    }

    /// Chooses the member of a new run's first request when providers have request limits,
    /// pinning the run to it. `requires_tools` says whether the run offers tools.
    /// The default chooses nothing: the run's first request resolves its member as it
    /// always did.
    #[doc(hidden)]
    async fn select_initial_provider(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        _requires_tools: bool,
    ) -> Result<Option<crate::InitialProviderSelection>, RuntimeError> {
        Ok(None)
    }

    /// The hold on a new run's first request while the member it is pinned to is stopped by its
    /// quota rule (see [`Self::select_initial_provider`]); `None` when nothing holds it back.
    /// The default holds nothing.
    #[doc(hidden)]
    fn initial_quota_hold(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
    ) -> Option<crate::QuotaHold> {
        None
    }

    /// The error a first request ends with when the member it is pinned to is stopped by its
    /// quota rule once more, after the run stopped waiting for it. Reports the diagnostic.
    #[doc(hidden)]
    fn initial_quota_refusal(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
    ) -> Option<RuntimeError> {
        None
    }

    /// The error of a run that waited for its pinned member and finds it gone from the route
    /// by a reload. The default never refuses.
    #[doc(hidden)]
    fn initial_pin_refusal(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
    ) -> Option<RuntimeError> {
        None
    }

    /// [`Self::complete_streaming_with_replay`] for a request that may hold the slot chosen
    /// with it. The default frees the slot and sends through the existing method, and leaves
    /// `call` as it is: a model that does not report it keeps the send mark `Unknown`.
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    async fn complete_streaming_with_replay_reserved(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: &event_bus::EventBus,
        replay: &crate::ResponsesReplayState,
        reservation: Option<crate::ProviderReservation>,
        first: Option<&SdkFirstRequest>,
        _call: &MainCall,
    ) -> Result<ChatResponse, RuntimeError> {
        drop(reservation);
        if first.is_some() {
            return Err(sdk_recovery_refused(
                "this model does not serve the Claude Agent SDK",
            ));
        }
        self.complete_streaming_with_replay(invocation, role, messages, tools, bus, replay)
            .await
    }

    /// Whether an Agent request of `run_id` is blocked on a provider slot right now. Display
    /// only.
    #[doc(hidden)]
    fn waiting_for_provider_slot(&self, _run_id: &str) -> bool {
        false
    }

    /// Pure, fail-closed recovery check. No provider/tool calls or shared route mutation.
    ///
    /// Callers must load and publish any output-limit catalog needed to prove
    /// the effective settings before validation/activation. This method never
    /// loads missing catalog data as a side effect.
    fn validate_checkpoint_compatibility(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        pins: &[RoutePinRecord],
        input: Option<&crate::quiesce::ProviderInput>,
    ) -> Result<(), RuntimeError> {
        if input.is_none() && pins.is_empty() {
            Ok(())
        } else {
            Err(RuntimeError::Model {
                reason: "model cannot validate recovery checkpoint".into(),
            })
        }
    }

    /// Infallible adoption of a previously validated checkpoint, after durable ACK.
    fn adopt_recovery_checkpoint(
        &self,
        run_id: &str,
        pins: &[RoutePinRecord],
        _input: Option<&crate::quiesce::ProviderInput>,
    ) {
        self.restore_route_pins(run_id, pins);
    }

    /// Exact last provider input, not a reconstruction from current settings.
    /// Models that cannot expose it cannot produce restart-safe checkpoints.
    fn checkpoint_provider_input(&self, _run_id: &str) -> Option<crate::quiesce::ProviderInput> {
        None
    }

    /// Rehydrate only observational provider state; this grants no run/tool authority.
    /// Preserve the old editing interface to distinguish a real settings switch
    /// from a reconnect carrying an opaque provider compaction item.
    fn restore_checkpoint_provider_state(
        &self,
        _run_id: &str,
        _role: Role,
        _category: Option<&str>,
        _input: &crate::quiesce::ProviderInput,
    ) {
    }

    /// Whether request assembly selects editing tools separately for each candidate.
    /// Legacy/fixed implementations keep edit/write via the runtime call boundary.
    fn narrows_edit_tools(&self) -> bool {
        false
    }

    /// Editing interface of the run's selected route, for context/UI inspection.
    /// Models without routing information use the legacy edit/write interface.
    fn edit_tool_for_run(
        &self,
        _run_id: &str,
        _role: Role,
        _category: Option<&str>,
    ) -> Option<config::EditToolConfig> {
        None
    }

    /// Transient editing interfaces used by agent requests, keyed by (run, chain).
    /// Reconfiguration carries these over; they are not part of persisted snapshots.
    fn edit_tools_by_run(
        &self,
    ) -> std::collections::BTreeMap<(String, String), config::EditToolConfig> {
        std::collections::BTreeMap::new()
    }

    /// Restores request history, not edit-tool choices inferred from new settings.
    fn restore_edit_tools(
        &self,
        _history: &std::collections::BTreeMap<(String, String), config::EditToolConfig>,
    ) {
    }

    /// Commits an editing-interface boundary only after context preparation succeeds.
    fn model_switch_prepared(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        _selected: &str,
    ) {
    }

    /// Mutable composition wrappers expose the model to retain for a whole
    /// invocation, including tool capabilities used after its response arrives.
    fn invocation_snapshot(&self) -> Option<std::sync::Arc<dyn AgentModel>> {
        None
    }

    /// Pin the concrete model across recovery validation, durable ACK, adoption
    /// and execution. Mutable wrappers must identify their actual inner Arc as
    /// the generation; a fixed semantic wrapper may be the retained model.
    fn recovery_snapshot(&self) -> Option<RecoveryModelSnapshot> {
        None
    }

    /// Fixed image-generator capability for a run; independent of its chat route.
    fn image_generation_enabled(&self) -> bool {
        false
    }

    async fn generate_image(
        &self,
        _invocation: &AgentInvocationContext,
        _request: providers::ImageGenerationRequest,
    ) -> Result<crate::image_generation::GeneratedImage, String> {
        Err("image generation is not configured".into())
    }

    /// Resolve an optional hosted search capability for the invocation that
    /// produced the tool call. The callback accounts completed search usage even
    /// when response parsing or cancellation prevents delivery of its result.
    fn web_search_provider(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        _tools: &[ToolSpec],
        _usage_sink: std::sync::Arc<dyn Fn(providers::Usage) + Send + Sync>,
    ) -> Result<Option<std::sync::Arc<dyn tools::search::SearchProvider>>, RuntimeError> {
        Ok(None)
    }

    /// Resolve exact model and effective generation for a trusted benchmark.
    async fn benchmark_settings(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        _tools: &[ToolSpec],
    ) -> Result<crate::benchmark::BenchmarkModelSettings, RuntimeError> {
        Err(crate::benchmark::unsupported(
            "model cannot freeze request settings",
        ))
    }

    /// Return a model with an explicit route, stable settings and no fallback.
    fn freeze_for_benchmark(
        self: std::sync::Arc<Self>,
        _settings: crate::benchmark::BenchmarkModelSettings,
    ) -> Result<std::sync::Arc<dyn AgentModel>, RuntimeError> {
        Err(crate::benchmark::unsupported(
            "model cannot replay request settings",
        ))
    }
    fn requires_admission(&self) -> bool {
        false
    }

    async fn admit(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    /// provider が公式 compaction を提供する場合のみ利用する。
    /// 非対応は None、失敗は Err とし、呼び出し元が既存の要約へフォールバックする。
    ///
    /// `messages` は圧縮対象の履歴、`instructions` は通常の生成 request と同じ system
    /// message 列です。圧縮 request も同じ指示文 (Codex では同一の developer message) を
    /// 先頭に持つよう、provider はこれを `messages` の前に置いて送ります。
    async fn compact_context(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        _messages: &[Message],
        _instructions: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<Option<providers::CompactionResult>, RuntimeError> {
        Ok(None)
    }

    /// Whether the run's next Agent request is routed to the resident Claude Agent SDK backend,
    /// the only destination a host-summary boundary can be prepared for.
    async fn sdk_summary_destination(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        _tools: &[ToolSpec],
    ) -> Result<bool, RuntimeError> {
        Ok(false)
    }

    /// Prepares a session for a host-summary boundary (a non-inference operation): verifies the
    /// run's session against the conversation before the checkpoint, stops it kill-first and
    /// starts a candidate that holds nothing. `Ok(None)` when the destination is not the
    /// resident SDK backend.
    async fn prepare_sdk_boundary(
        &self,
        _request: SdkBoundaryRequest<'_>,
    ) -> Result<Option<PreparedSdkBoundary>, SdkBoundaryRefusal> {
        Ok(None)
    }

    /// Waits, before anything of a restart summary is prepared, for the resident place its
    /// staging launches on (EX-1: this wait never stalls; it ends with a place, or when `call`'s
    /// yield asks for an acknowledgement, and the caller drops the future to leave it). `Ok(None)`
    /// when the run needs no place from here (the destination is not the resident SDK backend,
    /// or the run holds a slot): the boundary is then prepared as it always was.
    ///
    /// # Errors
    /// [`RuntimeError::ResidentWithdrawn`] when a quiesce wanted an acknowledgement and the place
    /// was not granted; nothing was prepared, sent or recorded.
    #[doc(hidden)]
    async fn wait_for_restart_place(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        _tools: &[ToolSpec],
        _call: &MainCall,
    ) -> Result<Option<RestartPlace>, RuntimeError> {
        Ok(None)
    }

    /// [`Self::prepare_sdk_boundary`] for a restart summary that waited for `place`: the
    /// candidate launches on it. The default gives the place back and prepares as before.
    #[doc(hidden)]
    async fn prepare_sdk_boundary_placed(
        &self,
        request: SdkBoundaryRequest<'_>,
        place: RestartPlace,
    ) -> Result<Option<PreparedSdkBoundary>, SdkBoundaryRefusal> {
        drop(place);
        self.prepare_sdk_boundary(request).await
    }

    /// The request the first request after the completion of a stopped boundary (see
    /// [`SdkBoundaryRequest::recovery`]) must be, as the run's records say it now: resolved on a
    /// copy of the run's affinity, so nothing is pinned, recorded or moved. `Ok(None)` when the
    /// destination is not the resident SDK backend; an error when the request needs anything
    /// that would not be the stopped session's (another member, a switch, a scope change).
    #[doc(hidden)]
    async fn sdk_recovery_request(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _replay: &crate::ResponsesReplayState,
    ) -> Result<Option<SdkFirstRequest>, RuntimeError> {
        Ok(None)
    }

    /// What a restarted run's saved SDK record is, before any boundary is prepared: `Some` only
    /// for a transcript copy that is truly missing or was written by another SDK, Claude Code or
    /// Node (the findings a restart's host summary replaces), or for a tool catalog that differs
    /// with nothing to prove why (alone for a restore with no activation, beside one of those for
    /// a restart). Nothing is started or written; with [`SdkBoundaryRequest::recovery`] the
    /// route is resolved on a copy of the run's affinity and nothing is pinned.
    /// `None` for every other judgement and when the destination is not the resident SDK backend.
    async fn restart_summary_finding(
        &self,
        _request: SdkBoundaryRequest<'_>,
    ) -> Result<Option<providers::sdk_boundary::Finding>, SdkBoundaryRefusal> {
        Ok(None)
    }

    /// Whether a role-chain member switch of the run (the request's boundary names the member
    /// it goes to) is one the resident SDK backend follows with a host summary: the run's last
    /// ordinary request there was refused for certain and its session is gone, so its copy
    /// cannot move to the member in place. `false` when the destination is not the SDK backend
    /// or the switch is not grounded that way, and then the switch goes on as it always did.
    async fn sdk_member_summary_grounded(
        &self,
        _request: SdkBoundaryRequest<'_>,
    ) -> Result<bool, SdkBoundaryRefusal> {
        Ok(false)
    }

    /// Validate D3 and replay boundaries before estimating the next window.
    async fn prepare_replay_context(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        _messages: &[Message],
        _tools: &[ToolSpec],
        _replay: &crate::ResponsesReplayState,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    /// Resolve the actual candidate scope before D3/window preparation.
    ///
    /// The default is for models without Responses replay. Implementations that
    /// return `ResponsesReasoning` must participate in replay preparation and
    /// check the prepared scope before sending (as `RoutedModel` does). Response
    /// origins alone must never bind durable state or reconstruct its floor.
    async fn resolve_replay_scope(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        _tools: &[ToolSpec],
    ) -> Result<Option<providers::ResolvedResponsesScope>, RuntimeError> {
        Ok(None)
    }

    /// Replay-aware seams keep legacy models source compatible.
    /// The default does not authorize opaque replay or infer a scope from output.
    async fn complete_streaming_with_replay(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: &event_bus::EventBus,
        _replay: &crate::ResponsesReplayState,
    ) -> Result<ChatResponse, RuntimeError> {
        self.complete_streaming(invocation, role, messages, tools, bus)
            .await
    }

    /// ロールの会話履歴に対して補完を要求する。
    ///
    /// `invocation` は呼び出し元 run の相関文脈である。実装側は観測相関
    /// (provider attempt イベントの run_id stamp) へ写すことが期待されるが、
    /// 相関が不要な実装は無視してよい。
    ///
    /// # Errors
    /// 境界の実装側 (モデル呼び出し) の失敗は [`RuntimeError::Model`] に寄せられる。
    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError>;

    /// Requests a schema-constrained final answer without tool access.
    /// Implementations without structured output retain the prompt-only path.
    /// Callers must still validate the response and handle incomplete/refused output.
    async fn complete_structured(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        _schema: &providers::JsonSchema,
    ) -> Result<ChatResponse, RuntimeError> {
        self.complete(invocation, role, messages, &[]).await
    }

    /// Completes with live deltas on `bus`; legacy models emit deferred deltas once.
    /// Overrides own delta emission; callers must never replay the canonical response.
    /// The canonical response alone supplies history and tools. Dropping cancels it,
    /// but already published display deltas cannot be retracted.
    /// Arguments mirror `complete` to preserve the existing model boundary.
    async fn complete_streaming(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: &event_bus::EventBus,
    ) -> Result<ChatResponse, RuntimeError> {
        let response = self.complete(invocation, role, messages, tools).await?;
        for block in &response.message.content {
            let event = match block {
                providers::ContentBlock::Text { text } if !text.is_empty() => {
                    event_bus::MessageEvent::MessageDelta {
                        delta: text.clone(),
                        run_id: Some(invocation.run_id.clone()),
                    }
                }
                block if block.reasoning_text().is_some_and(|text| !text.is_empty()) => {
                    event_bus::MessageEvent::ReasoningDelta {
                        delta: block.reasoning_text().unwrap().to_owned(),
                        run_id: Some(invocation.run_id.clone()),
                    }
                }
                providers::ContentBlock::Compaction { .. } => {
                    tracing::warn!("この処理では compaction block をスキップします");
                    continue;
                }
                providers::ContentBlock::Image { .. }
                | providers::ContentBlock::Text { .. }
                | providers::ContentBlock::Reasoning { .. }
                | providers::ContentBlock::Anthropic { .. }
                | providers::ContentBlock::ResponsesReasoning { .. }
                | providers::ContentBlock::ToolUse { .. }
                | providers::ContentBlock::ToolResult { .. } => continue,
            };
            bus.emit(event_bus::Event::new(event));
        }
        Ok(response)
    }

    /// Resolve run-entry identity in the routing layer, including explicit user selection.
    /// Fixed models have no route identity and cannot select model overrides.
    fn tool_description_identity(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
    ) -> Result<Option<routing::ResolvedRoute>, RuntimeError> {
        Ok(None)
    }

    /// ロールに選択されたモデル識別子を報告する。
    ///
    /// 実装側 (routing profile 層) がロールごとの選択済みモデル identity を報告し、
    /// runtime はそれをそのまま記録する。runtime は解決を行わない
    /// (lib.rs の「ルーティングの委譲」契約と一貫)。
    fn selected_model(&self, role: Role, category: Option<&str>) -> String;

    /// Identities of every member of the role's model chain, in declaration order.
    ///
    /// The system prompt applies a role×family layer only when all of them belong to one
    /// family. A fixed model has no chain, so it is its own only member.
    fn chain_models(&self, role: Role, category: Option<&str>) -> Vec<String> {
        vec![self.selected_model(role, category)]
    }

    /// Resolve final-review candidates in this project's effective configuration.
    ///
    /// The candidates are returned exactly as configured, in order, even when one of them
    /// is also in the Worker chain; that overlap is reported alongside, never acted on.
    fn review_models(&self, _category: Option<&str>) -> Result<ReviewCandidates, RuntimeError> {
        Err(RuntimeError::Model {
            reason: "review_models is not configured for this project".into(),
        })
    }

    /// Identity the run's next request goes to, following its chain pin when it has one.
    fn selected_model_for_invocation(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> String {
        self.selected_model_for_run(&invocation.run_id, role, invocation.category.as_deref())
    }

    /// Speed and Daybreak of the member [`Self::selected_model_for_invocation`] names. The
    /// identity string carries neither, so a request that follows it must ask here.
    fn selected_attributes_for_invocation(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
    ) -> config::ModelAttributes {
        config::ModelAttributes::default()
    }

    /// Whether `profile` resolves, now and in one generation of this model, to `connection`
    /// and to the replay scope `request` carried (an account or endpoint can change under
    /// an unchanged credential reference). An error resolving the scope is a mismatch. A
    /// model that cannot tell answers no.
    async fn idle_connection_unchanged(
        &self,
        _profile: &str,
        _connection: &crate::idle_compaction::IdleConnection,
        _request: &providers::ChatRequest,
    ) -> bool {
        false
    }

    /// The connection `profile` resolves to now, for deciding whether a frozen request may
    /// be sent again through its own client. `None` when this model cannot tell.
    fn idle_connection(&self, _profile: &str) -> Option<crate::idle_compaction::IdleConnection> {
        None
    }

    fn selected_model_for_run(&self, _run_id: &str, role: Role, category: Option<&str>) -> String {
        self.selected_model(role, category)
    }

    /// Catalog window for an identity returned by `selected_model`, if known.
    fn catalog_context_window(&self, _selected_model: &str) -> Option<u64> {
        None
    }

    /// Validate an authoritative explicit selection without provider calls or pin changes.
    fn validate_model_preference(&self, _preference: &ModelPreference) -> Result<(), RuntimeError> {
        Err(RuntimeError::Model {
            reason: "model selection is unavailable".into(),
        })
    }

    /// Configured picker entries; fixed models expose no provider profiles.
    fn available_profiles(&self) -> Vec<crate::compose::ProfileSummary> {
        Vec::new()
    }

    /// Reasoning effort the routed candidate for `selected_model` sends, for inspection.
    fn selected_reasoning_effort(&self, _role: Role, _category: Option<&str>) -> Option<String> {
        None
    }

    /// Logical model and generation overrides the role binding resolves to, for inspection.
    /// Fixed models have no binding and return `None`.
    fn binding_preview(
        &self,
        _role: Role,
        _category: Option<&str>,
    ) -> Option<config::types::agents::ResolvedAgentBinding> {
        None
    }

    /// Whether the applied configuration itself defines `category` for `role`, rather
    /// than the role's own binding standing in for it. Fixed models define none.
    fn category_configured(&self, _role: Role, _category: &str) -> bool {
        false
    }

    /// Chain pins the run holds, for its snapshot. Fixed models do not route.
    fn route_pins(&self, _run_id: &str) -> Vec<RoutePinRecord> {
        Vec::new()
    }

    /// The subscription profile whose SDK backend answered the run's last ordinary agent request,
    /// taken once and only right after that request succeeded. The run's loop reads it from the
    /// model that served the request, so a reload while it was in flight cannot lose it.
    #[doc(hidden)]
    fn take_sdk_answer(&self, _run_id: &str) -> Option<String> {
        None
    }

    /// The tool batch outside the host catalog that the run's SDK session holds after the request
    /// that was just answered (the Claude Code CLI rejected it; the session waits for the one
    /// request that releases it). Read, not consumed: the provider consumes it when it releases.
    #[doc(hidden)]
    fn take_sdk_rejection(
        &self,
        _run_id: &str,
    ) -> Option<providers::provider::claude_agent_sdk::HeldView> {
        None
    }

    /// Arms the release of the run's held rejection with `fence`: the runtime's permission to send
    /// the one request that releases it, which the provider asks once before it writes. `false`
    /// when the session holds none (nothing was armed).
    #[doc(hidden)]
    fn arm_sdk_release(
        &self,
        _run_id: &str,
        _fence: providers::sdk_boundary::ReleaseFence,
    ) -> bool {
        false
    }

    /// Seeds a restored run's chain pins; the next resolution checks them as usual.
    fn restore_route_pins(&self, _run_id: &str, _pins: &[RoutePinRecord]) {}

    /// Fixes the subscription backend a new, empty run uses, from the configuration as it is
    /// now, before anything is sent. Called only for a run that starts with no history.
    fn pin_new_run_backends(&self, _run_id: &str) {}

    /// Why a new run on the provider profile `profile` cannot be started now because the backend
    /// it would use is not set up, and only the user can change that. Judged from the profile's
    /// own choice for new runs, never from a saved run's choice. `None` when it can start.
    fn new_run_setup_problem(&self, _profile: &str) -> Option<String> {
        None
    }

    /// Publishes refreshed models.dev data. Only runs admitted afterwards resolve output
    /// limits from it; admitted runs keep the data they started with.
    fn publish_model_catalog(&self, _catalog: std::sync::Arc<catalog::ModelCatalog>) {}

    /// The shared output-limit catalog state, handed to a replacement model.
    fn output_limit_catalogs(&self) -> Option<crate::compose::OutputLimitCatalogs> {
        None
    }

    /// Adopts the state of the model this one replaces; unsupported models ignore it.
    fn restore_output_limit_catalogs(&self, _shared: &crate::compose::OutputLimitCatalogs) {}

    /// The store of the runs' reasoning pins, handed to a replacement model like the
    /// output-limit state above; models that pin nothing have none.
    fn reasoning_pins(&self) -> Option<crate::compose::ReasoningPins> {
        None
    }

    /// Adopts the pin store of the model this one replaces; unsupported models ignore it.
    fn adopt_reasoning_pins(&self, _shared: &crate::compose::ReasoningPins) {}

    /// Every run's chain pins, carried over when a reconfigured model replaces this one.
    fn route_pins_by_run(&self) -> std::collections::BTreeMap<String, Vec<RoutePinRecord>> {
        std::collections::BTreeMap::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use providers::{ContentBlock, FinishReason, Role as MessageRole, Usage};

    #[derive(Default)]
    struct ToolObserver(std::sync::Mutex<Vec<Vec<ToolSpec>>>);

    #[async_trait]
    impl AgentModel for ToolObserver {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "fixed-model".into()
        }

        async fn complete(
            &self,
            _: &AgentInvocationContext,
            _: Role,
            _: &[Message],
            tools: &[ToolSpec],
        ) -> Result<ChatResponse, RuntimeError> {
            self.0.lock().unwrap().push(tools.to_vec());
            Ok(ChatResponse {
                usage_reported: true,
                message: Message {
                    role: MessageRole::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "done".into(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            })
        }

        async fn compact_context(
            &self,
            _: &AgentInvocationContext,
            _: Role,
            _: &[Message],
            _: &[Message],
            tools: &[ToolSpec],
        ) -> Result<Option<providers::CompactionResult>, RuntimeError> {
            self.0.lock().unwrap().push(tools.to_vec());
            Ok(None)
        }
    }

    #[tokio::test]
    async fn legacy_model_boundary_narrows_complete_streaming_and_compaction() {
        let observer = std::sync::Arc::new(ToolObserver::default());
        assert!(!observer.narrows_edit_tools());
        assert_eq!(observer.edit_tool_for_run("run", Role::Worker, None), None);
        let model = crate::compose::SwitchableModel::new(observer.clone());
        let specs = ["edit", "apply_patch", "write"]
            .into_iter()
            .map(|name| ToolSpec {
                description_overridden: false,
                codex_nullable_closed_v1: false,
                name: name.into(),
                description: name.into(),
                input_schema: serde_json::json!({}),
            })
            .collect::<Vec<_>>();
        let invocation = AgentInvocationContext::default();
        model
            .complete(&invocation, Role::Worker, &[], &specs)
            .await
            .unwrap();
        model
            .invocation_snapshot()
            .unwrap()
            .complete_streaming(
                &invocation,
                Role::Worker,
                &[],
                &specs,
                &event_bus::EventBus::new(8),
            )
            .await
            .unwrap();
        model
            .compact_context(&invocation, Role::Worker, &[], &[], &specs)
            .await
            .unwrap();
        let observed = observer.0.lock().unwrap();
        assert_eq!(observed.len(), 3);
        for tools in observed.iter() {
            assert_eq!(tools, &[specs[0].clone(), specs[2].clone()]);
        }
        assert_eq!(specs.len(), 3);
    }

    #[tokio::test]
    async fn fixed_runtime_keeps_apply_patch_out_of_stub_requests() {
        let observer = std::sync::Arc::new(ToolObserver::default());
        let bus = std::sync::Arc::new(event_bus::EventBus::new(128));
        let executor = std::sync::Arc::new(tools::ToolExecutor::with_standard_tools(
            bus.clone(),
            std::sync::Arc::new(sandbox::DirectSandbox::new_unchecked()),
        ));
        let runtime = crate::AgentRuntime::new(bus, executor, observer.clone());
        let run =
            runtime.delegate_background(Role::Worker, "task".into(), crate::RunConfig::default());
        assert_eq!(runtime.wait(run).await.unwrap(), crate::AgentRunPhase::Done);
        let observed = observer.0.lock().unwrap();
        assert_eq!(observed.len(), 1);
        let names = observed[0]
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        assert!(names.contains(&"edit"));
        assert!(names.contains(&"write"));
        assert!(!names.contains(&"apply_patch"));
    }

    /// 履歴長を本文へエコーする stub 実装。
    struct EchoModel;

    #[tokio::test]
    async fn streaming_falls_back_when_model_only_implements_complete() {
        // Given: a legacy model behind the object-safe boundary.
        let model: &dyn AgentModel = &EchoModel;
        let bus = event_bus::EventBus::new(8);
        // When: the streaming API is requested.
        let response = model
            .complete_streaming(
                &AgentInvocationContext::default(),
                Role::Worker,
                &[],
                &[],
                &bus,
            )
            .await
            .expect("legacy completion");
        // Then: its canonical completion is preserved without an override.
        assert_eq!(
            response.message.content,
            vec![ContentBlock::Text {
                text: "0 messages".into()
            }]
        );
    }

    #[async_trait]
    impl AgentModel for EchoModel {
        async fn complete(
            &self,
            _invocation: &AgentInvocationContext,
            _role: Role,
            messages: &[Message],
            _tools: &[ToolSpec],
        ) -> Result<ChatResponse, RuntimeError> {
            Ok(ChatResponse {
                usage_reported: true,
                message: Message {
                    role: MessageRole::Assistant,
                    content: vec![ContentBlock::Text {
                        text: format!("{} messages", messages.len()),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            })
        }

        fn selected_model(&self, _role: Role, _category: Option<&str>) -> String {
            "echo".to_string()
        }
    }

    // Given: EchoModel を dyn AgentModel として用意し 2 件の履歴
    // When: 境界経由で complete を呼ぶ
    // Then: object-safe に呼び出せ、実装へ渡った履歴長が応答本文に現れる
    #[tokio::test]
    async fn agent_model_is_object_safe_and_passes_history() {
        let model: std::sync::Arc<dyn AgentModel> = std::sync::Arc::new(EchoModel);
        let history = vec![
            Message {
                role: MessageRole::User,
                content: vec![ContentBlock::Text {
                    text: "a".to_string(),
                }],
            },
            Message {
                role: MessageRole::User,
                content: vec![ContentBlock::Text {
                    text: "b".to_string(),
                }],
            },
        ];

        let invocation = AgentInvocationContext {
            summary_stage: Default::default(),
            video_history: Default::default(),
            sdk_boundary: None,
            model_system_destination: None,
            review_basis: None,
            btw: None,
            attempts: None,
            turn: None,
            category: None,
            run_id: "run-1".to_string(),
            model_preference: None,
            purpose: Default::default(),
            cache_observation: None,
        };
        let response = model
            .complete(&invocation, Role::Worker, &history, &[])
            .await
            .expect("stub は常に成功する");

        assert_eq!(response.message.role, MessageRole::Assistant);
        assert_eq!(
            response.message.content,
            vec![ContentBlock::Text {
                text: "2 messages".to_string(),
            }]
        );
    }
}
