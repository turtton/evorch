//! Test-only semantic wrapper; explicit forwarding keeps the routed SDK, native and recovery paths.
use agents::Role;
use providers::{ChatResponse, Message, ToolSpec};
use runtime::{RuntimeError, model::*};
use std::{borrow::Cow, sync::Arc};

/// Rewrites the tools the runtime hands to the model, so a test can play the previous build.
pub type Swap = Arc<dyn Fn(&[ToolSpec]) -> Vec<ToolSpec> + Send + Sync>;

/// Forwards every `AgentModel` method to `inner`; only the tools of a request go through `swap`.
/// Without `swap` it is the identity, which the control tests use to show that the wrapper itself
/// changes nothing about a handoff or a cold boot.
pub struct DelegateSwapModel {
    inner: Arc<dyn AgentModel>,
    swap: Option<Swap>,
}

impl DelegateSwapModel {
    pub fn wrap(inner: Arc<dyn AgentModel>, swap: Option<Swap>) -> Arc<dyn AgentModel> {
        Arc::new(Self { inner, swap })
    }

    fn tools<'a>(&self, tools: &'a [ToolSpec]) -> Cow<'a, [ToolSpec]> {
        match &self.swap {
            Some(swap) => Cow::Owned(swap(tools)),
            None => Cow::Borrowed(tools),
        }
    }
}

#[async_trait::async_trait]
impl AgentModel for DelegateSwapModel {
    fn prompt_config(&self) -> Option<&config::Config> {
        self.inner.prompt_config()
    }

    fn initial_prompt_selection(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        requires_tools: bool,
    ) -> Result<Option<runtime::InitialPromptSelection>, RuntimeError> {
        self.inner
            .initial_prompt_selection(invocation, role, requires_tools)
    }

    fn continuation_uses_sdk(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        pins: &[runtime::RoutePinRecord],
    ) -> Result<bool, RuntimeError> {
        self.inner.continuation_uses_sdk(invocation, role, pins)
    }

    fn summary_stages(&self, invocation: &AgentInvocationContext, role: Role) -> Vec<SummaryStage> {
        self.inner.summary_stages(invocation, role)
    }

    async fn select_initial_provider(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        requires_tools: bool,
    ) -> Result<Option<runtime::InitialProviderSelection>, RuntimeError> {
        self.inner
            .select_initial_provider(invocation, role, requires_tools)
            .await
    }

    async fn complete_streaming_with_replay_reserved(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: &event_bus::EventBus,
        replay: &runtime::ResponsesReplayState,
        reservation: Option<runtime::ProviderReservation>,
        first: Option<&runtime::SdkFirstRequest>,
        call: &runtime::MainCall,
    ) -> Result<ChatResponse, RuntimeError> {
        let tools = self.tools(tools);
        self.inner
            .complete_streaming_with_replay_reserved(
                invocation,
                role,
                messages,
                &tools,
                bus,
                replay,
                reservation,
                first,
                call,
            )
            .await
    }

    fn waiting_for_provider_slot(&self, run_id: &str) -> bool {
        self.inner.waiting_for_provider_slot(run_id)
    }

    fn validate_checkpoint_compatibility(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        pins: &[RoutePinRecord],
        input: Option<&runtime::quiesce::ProviderInput>,
    ) -> Result<(), RuntimeError> {
        self.inner
            .validate_checkpoint_compatibility(invocation, role, pins, input)
    }

    fn adopt_recovery_checkpoint(
        &self,
        run_id: &str,
        pins: &[RoutePinRecord],
        input: Option<&runtime::quiesce::ProviderInput>,
    ) {
        self.inner.adopt_recovery_checkpoint(run_id, pins, input)
    }

    fn checkpoint_provider_input(&self, run_id: &str) -> Option<runtime::quiesce::ProviderInput> {
        self.inner.checkpoint_provider_input(run_id)
    }

    fn restore_checkpoint_provider_state(
        &self,
        run_id: &str,
        role: Role,
        category: Option<&str>,
        input: &runtime::quiesce::ProviderInput,
    ) {
        self.inner
            .restore_checkpoint_provider_state(run_id, role, category, input)
    }

    fn narrows_edit_tools(&self) -> bool {
        self.inner.narrows_edit_tools()
    }

    fn edit_tool_for_run(
        &self,
        run_id: &str,
        role: Role,
        category: Option<&str>,
    ) -> Option<config::EditToolConfig> {
        self.inner.edit_tool_for_run(run_id, role, category)
    }

    fn edit_tools_by_run(
        &self,
    ) -> std::collections::BTreeMap<(String, String), config::EditToolConfig> {
        self.inner.edit_tools_by_run()
    }

    fn restore_edit_tools(
        &self,
        history: &std::collections::BTreeMap<(String, String), config::EditToolConfig>,
    ) {
        self.inner.restore_edit_tools(history)
    }

    fn model_switch_prepared(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        selected: &str,
    ) {
        self.inner.model_switch_prepared(invocation, role, selected)
    }

    fn invocation_snapshot(&self) -> Option<std::sync::Arc<dyn AgentModel>> {
        let snapshot = self.inner.invocation_snapshot();
        assert!(
            snapshot.is_none(),
            "a snapshot would bypass the swap wrapper"
        );
        snapshot
    }

    fn recovery_snapshot(&self) -> Option<RecoveryModelSnapshot> {
        let snapshot = self.inner.recovery_snapshot();
        assert!(
            snapshot.is_none(),
            "a snapshot would bypass the swap wrapper"
        );
        snapshot
    }

    fn image_generation_enabled(&self) -> bool {
        self.inner.image_generation_enabled()
    }

    async fn generate_image(
        &self,
        invocation: &AgentInvocationContext,
        request: providers::ImageGenerationRequest,
    ) -> Result<runtime::image_generation::GeneratedImage, String> {
        self.inner.generate_image(invocation, request).await
    }

    fn web_search_provider(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
        usage_sink: std::sync::Arc<dyn Fn(providers::Usage) + Send + Sync>,
    ) -> Result<Option<std::sync::Arc<dyn tools::search::SearchProvider>>, RuntimeError> {
        let tools = self.tools(tools);
        self.inner
            .web_search_provider(invocation, role, &tools, usage_sink)
    }

    async fn benchmark_settings(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
    ) -> Result<runtime::benchmark::BenchmarkModelSettings, RuntimeError> {
        self.inner.benchmark_settings(invocation, role, tools).await
    }

    fn freeze_for_benchmark(
        self: std::sync::Arc<Self>,
        settings: runtime::benchmark::BenchmarkModelSettings,
    ) -> Result<std::sync::Arc<dyn AgentModel>, RuntimeError> {
        self.inner.clone().freeze_for_benchmark(settings)
    }

    fn requires_admission(&self) -> bool {
        self.inner.requires_admission()
    }

    async fn admit(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Result<(), RuntimeError> {
        self.inner.admit(invocation, role).await
    }

    async fn compact_context(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        instructions: &[Message],
        tools: &[ToolSpec],
    ) -> Result<Option<providers::CompactionResult>, RuntimeError> {
        let tools = self.tools(tools);
        self.inner
            .compact_context(invocation, role, messages, instructions, &tools)
            .await
    }

    async fn sdk_summary_destination(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
    ) -> Result<bool, RuntimeError> {
        let tools = self.tools(tools);
        self.inner
            .sdk_summary_destination(invocation, role, &tools)
            .await
    }

    async fn prepare_sdk_boundary(
        &self,
        request: SdkBoundaryRequest<'_>,
    ) -> Result<Option<PreparedSdkBoundary>, SdkBoundaryRefusal> {
        self.inner.prepare_sdk_boundary(request).await
    }

    async fn sdk_recovery_request(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        replay: &runtime::ResponsesReplayState,
    ) -> Result<Option<runtime::SdkFirstRequest>, RuntimeError> {
        let tools = self.tools(tools);
        self.inner
            .sdk_recovery_request(invocation, role, messages, &tools, replay)
            .await
    }

    async fn restart_summary_finding(
        &self,
        request: SdkBoundaryRequest<'_>,
    ) -> Result<Option<providers::sdk_boundary::Finding>, SdkBoundaryRefusal> {
        self.inner.restart_summary_finding(request).await
    }

    async fn sdk_member_summary_grounded(
        &self,
        request: SdkBoundaryRequest<'_>,
    ) -> Result<bool, SdkBoundaryRefusal> {
        self.inner.sdk_member_summary_grounded(request).await
    }

    async fn prepare_replay_context(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        replay: &runtime::ResponsesReplayState,
    ) -> Result<(), RuntimeError> {
        let tools = self.tools(tools);
        self.inner
            .prepare_replay_context(invocation, role, messages, &tools, replay)
            .await
    }

    async fn resolve_replay_scope(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
    ) -> Result<Option<providers::ResolvedResponsesScope>, RuntimeError> {
        let tools = self.tools(tools);
        self.inner
            .resolve_replay_scope(invocation, role, &tools)
            .await
    }

    async fn complete_streaming_with_replay(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: &event_bus::EventBus,
        replay: &runtime::ResponsesReplayState,
    ) -> Result<ChatResponse, RuntimeError> {
        let tools = self.tools(tools);
        self.inner
            .complete_streaming_with_replay(invocation, role, messages, &tools, bus, replay)
            .await
    }

    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        let tools = self.tools(tools);
        self.inner
            .complete(invocation, role, messages, &tools)
            .await
    }

    async fn complete_structured(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        schema: &providers::JsonSchema,
    ) -> Result<ChatResponse, RuntimeError> {
        self.inner
            .complete_structured(invocation, role, messages, schema)
            .await
    }

    async fn complete_streaming(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: &event_bus::EventBus,
    ) -> Result<ChatResponse, RuntimeError> {
        let tools = self.tools(tools);
        self.inner
            .complete_streaming(invocation, role, messages, &tools, bus)
            .await
    }

    fn tool_description_identity(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Result<Option<routing::ResolvedRoute>, RuntimeError> {
        self.inner.tool_description_identity(invocation, role)
    }

    fn selected_model(&self, role: Role, category: Option<&str>) -> String {
        self.inner.selected_model(role, category)
    }

    fn chain_models(&self, role: Role, category: Option<&str>) -> Vec<String> {
        self.inner.chain_models(role, category)
    }

    fn review_models(&self, category: Option<&str>) -> Result<ReviewCandidates, RuntimeError> {
        self.inner.review_models(category)
    }

    fn selected_model_for_invocation(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> String {
        self.inner.selected_model_for_invocation(invocation, role)
    }

    fn selected_attributes_for_invocation(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> config::ModelAttributes {
        self.inner
            .selected_attributes_for_invocation(invocation, role)
    }

    async fn idle_connection_unchanged(
        &self,
        profile: &str,
        connection: &runtime::idle_compaction::IdleConnection,
        request: &providers::ChatRequest,
    ) -> bool {
        self.inner
            .idle_connection_unchanged(profile, connection, request)
            .await
    }

    fn idle_connection(&self, profile: &str) -> Option<runtime::idle_compaction::IdleConnection> {
        self.inner.idle_connection(profile)
    }

    fn selected_model_for_run(&self, run_id: &str, role: Role, category: Option<&str>) -> String {
        self.inner.selected_model_for_run(run_id, role, category)
    }

    fn catalog_context_window(&self, selected_model: &str) -> Option<u64> {
        self.inner.catalog_context_window(selected_model)
    }

    fn validate_model_preference(&self, preference: &ModelPreference) -> Result<(), RuntimeError> {
        self.inner.validate_model_preference(preference)
    }

    fn available_profiles(&self) -> Vec<runtime::compose::ProfileSummary> {
        self.inner.available_profiles()
    }

    fn selected_reasoning_effort(&self, role: Role, category: Option<&str>) -> Option<String> {
        self.inner.selected_reasoning_effort(role, category)
    }

    fn binding_preview(
        &self,
        role: Role,
        category: Option<&str>,
    ) -> Option<config::types::agents::ResolvedAgentBinding> {
        self.inner.binding_preview(role, category)
    }

    fn category_configured(&self, role: Role, category: &str) -> bool {
        self.inner.category_configured(role, category)
    }

    fn route_pins(&self, run_id: &str) -> Vec<RoutePinRecord> {
        self.inner.route_pins(run_id)
    }

    fn take_sdk_answer(&self, run_id: &str) -> Option<String> {
        self.inner.take_sdk_answer(run_id)
    }

    fn restore_route_pins(&self, run_id: &str, pins: &[RoutePinRecord]) {
        self.inner.restore_route_pins(run_id, pins)
    }

    fn pin_new_run_backends(&self, run_id: &str) {
        self.inner.pin_new_run_backends(run_id)
    }

    fn publish_model_catalog(&self, catalog: std::sync::Arc<catalog::ModelCatalog>) {
        self.inner.publish_model_catalog(catalog)
    }

    fn output_limit_catalogs(&self) -> Option<runtime::compose::OutputLimitCatalogs> {
        self.inner.output_limit_catalogs()
    }

    fn restore_output_limit_catalogs(&self, shared: &runtime::compose::OutputLimitCatalogs) {
        self.inner.restore_output_limit_catalogs(shared)
    }

    fn route_pins_by_run(&self) -> std::collections::BTreeMap<String, Vec<RoutePinRecord>> {
        self.inner.route_pins_by_run()
    }
}
