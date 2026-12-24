use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use providers::{ChatResponse, Message, ToolSpec};

use crate::{AgentInvocationContext, AgentModel, Role, RuntimeError};

#[derive(Clone)]
pub struct SwitchableModel(Arc<RwLock<Arc<dyn AgentModel>>>);

impl SwitchableModel {
    pub fn available_profiles(&self) -> Vec<super::ProfileSummary> {
        self.current().available_profiles()
    }

    pub fn new(model: Arc<dyn AgentModel>) -> Self {
        Self(Arc::new(RwLock::new(model)))
    }

    /// Swaps in a reconfigured model. Chain pins (ADR 0030) and the editing interfaces
    /// used by previous requests carry over; cooldowns do not.
    pub fn replace(&self, model: Arc<dyn AgentModel>) {
        let previous = {
            let mut target = self
                .0
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (run_id, pins) in target.route_pins_by_run() {
                model.restore_route_pins(&run_id, &pins);
            }
            model.restore_edit_tools(&target.edit_tools_by_run());
            if let Some(shared) = target.output_limit_catalogs() {
                model.restore_output_limit_catalogs(&shared);
            }
            if let Some(shared) = target.reasoning_pins() {
                model.adopt_reasoning_pins(&shared);
            }
            std::mem::replace(&mut *target, model)
        };
        drop(previous);
    }

    /// Whether a `replace` would have to wait now: someone holds the read lock.
    #[cfg(test)]
    pub(super) fn replace_would_wait(&self) -> bool {
        self.0.try_write().is_err()
    }

    fn current(&self) -> Arc<dyn AgentModel> {
        Arc::clone(
            &self
                .0
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

#[async_trait]
impl AgentModel for SwitchableModel {
    fn continuation_uses_sdk(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        pins: &[crate::RoutePinRecord],
    ) -> Result<bool, RuntimeError> {
        self.current().continuation_uses_sdk(invocation, role, pins)
    }

    fn initial_prompt_selection(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        requires_tools: bool,
    ) -> Result<Option<crate::InitialPromptSelection>, RuntimeError> {
        self.current()
            .initial_prompt_selection(invocation, role, requires_tools)
    }

    fn recovery_snapshot(&self) -> Option<crate::RecoveryModelSnapshot> {
        let current = self.current();
        let snapshot =
            current
                .recovery_snapshot()
                .unwrap_or_else(|| crate::RecoveryModelSnapshot {
                    generation: Arc::clone(&current),
                    model: current,
                });
        let model = if snapshot.model.narrows_edit_tools() {
            snapshot.model
        } else {
            Arc::new(Self::new(snapshot.model))
        };
        Some(crate::RecoveryModelSnapshot {
            generation: snapshot.generation,
            model,
        })
    }
    fn validate_checkpoint_compatibility(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        pins: &[crate::RoutePinRecord],
        input: Option<&crate::quiesce::ProviderInput>,
    ) -> Result<(), RuntimeError> {
        self.current()
            .validate_checkpoint_compatibility(invocation, role, pins, input)
    }
    fn adopt_recovery_checkpoint(
        &self,
        run_id: &str,
        pins: &[crate::RoutePinRecord],
        input: Option<&crate::quiesce::ProviderInput>,
    ) {
        self.current()
            .adopt_recovery_checkpoint(run_id, pins, input);
    }
    fn restore_checkpoint_provider_state(
        &self,
        run_id: &str,
        role: Role,
        category: Option<&str>,
        input: &crate::quiesce::ProviderInput,
    ) {
        self.current()
            .restore_checkpoint_provider_state(run_id, role, category, input);
    }
    fn checkpoint_provider_input(&self, run_id: &str) -> Option<crate::quiesce::ProviderInput> {
        self.current().checkpoint_provider_input(run_id)
    }
    fn narrows_edit_tools(&self) -> bool {
        true
    }

    fn edit_tool_for_run(
        &self,
        run_id: &str,
        role: Role,
        category: Option<&str>,
    ) -> Option<config::EditToolConfig> {
        let current = self.current();
        crate::edit_tools::selection(
            current.narrows_edit_tools(),
            current.edit_tool_for_run(run_id, role, category),
        )
    }

    fn edit_tools_by_run(
        &self,
    ) -> std::collections::BTreeMap<(String, String), config::EditToolConfig> {
        self.current().edit_tools_by_run()
    }

    fn restore_edit_tools(
        &self,
        history: &std::collections::BTreeMap<(String, String), config::EditToolConfig>,
    ) {
        self.current().restore_edit_tools(history);
    }

    fn model_switch_prepared(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        selected: &str,
    ) {
        self.current()
            .model_switch_prepared(invocation, role, selected);
    }

    fn invocation_snapshot(&self) -> Option<Arc<dyn AgentModel>> {
        let current = self.current();
        let current = current.invocation_snapshot().unwrap_or(current);
        if current.narrows_edit_tools() {
            Some(current)
        } else {
            Some(Arc::new(Self::new(current)))
        }
    }

    fn web_search_provider(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
        usage_sink: Arc<dyn Fn(providers::Usage) + Send + Sync>,
    ) -> Result<Option<Arc<dyn tools::search::SearchProvider>>, RuntimeError> {
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), tools);
        current.web_search_provider(invocation, role, &tools, usage_sink)
    }

    fn image_generation_enabled(&self) -> bool {
        self.current().image_generation_enabled()
    }

    async fn generate_image(
        &self,
        invocation: &AgentInvocationContext,
        request: providers::ImageGenerationRequest,
    ) -> Result<crate::image_generation::GeneratedImage, String> {
        self.current().generate_image(invocation, request).await
    }

    async fn benchmark_settings(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
    ) -> Result<crate::benchmark::BenchmarkModelSettings, RuntimeError> {
        self.current()
            .benchmark_settings(invocation, role, tools)
            .await
    }

    fn freeze_for_benchmark(
        self: Arc<Self>,
        settings: crate::benchmark::BenchmarkModelSettings,
    ) -> Result<Arc<dyn AgentModel>, RuntimeError> {
        let frozen = self.current().freeze_for_benchmark(settings)?;
        if frozen.narrows_edit_tools() {
            Ok(frozen)
        } else {
            Ok(Arc::new(Self::new(frozen)))
        }
    }
    fn requires_admission(&self) -> bool {
        self.current().requires_admission()
    }

    async fn admit(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Result<(), RuntimeError> {
        self.current().admit(invocation, role).await
    }

    async fn sdk_summary_destination(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
    ) -> Result<bool, RuntimeError> {
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), tools);
        current
            .sdk_summary_destination(invocation, role, &tools)
            .await
    }

    async fn prepare_sdk_boundary(
        &self,
        request: crate::SdkBoundaryRequest<'_>,
    ) -> Result<Option<crate::PreparedSdkBoundary>, crate::SdkBoundaryRefusal> {
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), request.tools);
        current
            .prepare_sdk_boundary(crate::SdkBoundaryRequest {
                tools: &tools,
                ..request
            })
            .await
    }

    async fn wait_for_restart_place(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
        call: &crate::MainCall,
    ) -> Result<Option<crate::RestartPlace>, RuntimeError> {
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), tools);
        current
            .wait_for_restart_place(invocation, role, &tools, call)
            .await
    }

    async fn prepare_sdk_boundary_placed(
        &self,
        request: crate::SdkBoundaryRequest<'_>,
        place: crate::RestartPlace,
    ) -> Result<Option<crate::PreparedSdkBoundary>, crate::SdkBoundaryRefusal> {
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), request.tools);
        current
            .prepare_sdk_boundary_placed(
                crate::SdkBoundaryRequest {
                    tools: &tools,
                    ..request
                },
                place,
            )
            .await
    }

    async fn restart_summary_finding(
        &self,
        request: crate::SdkBoundaryRequest<'_>,
    ) -> Result<Option<providers::sdk_boundary::Finding>, crate::SdkBoundaryRefusal> {
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), request.tools);
        current
            .restart_summary_finding(crate::SdkBoundaryRequest {
                tools: &tools,
                ..request
            })
            .await
    }

    async fn sdk_member_summary_grounded(
        &self,
        request: crate::SdkBoundaryRequest<'_>,
    ) -> Result<bool, crate::SdkBoundaryRefusal> {
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), request.tools);
        current
            .sdk_member_summary_grounded(crate::SdkBoundaryRequest {
                tools: &tools,
                ..request
            })
            .await
    }

    async fn compact_context(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        instructions: &[Message],
        tools: &[ToolSpec],
    ) -> Result<Option<providers::CompactionResult>, RuntimeError> {
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), tools);
        current
            .compact_context(invocation, role, messages, instructions, &tools)
            .await
    }

    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), tools);
        current.complete(invocation, role, messages, &tools).await
    }

    async fn complete_structured(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        schema: &providers::JsonSchema,
    ) -> Result<ChatResponse, RuntimeError> {
        self.current()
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
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), tools);
        current
            .complete_streaming(invocation, role, messages, &tools, bus)
            .await
    }

    async fn prepare_replay_context(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        replay: &crate::ResponsesReplayState,
    ) -> Result<(), RuntimeError> {
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), tools);
        current
            .prepare_replay_context(invocation, role, messages, &tools, replay)
            .await
    }

    async fn resolve_replay_scope(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        tools: &[ToolSpec],
    ) -> Result<Option<providers::ResolvedResponsesScope>, RuntimeError> {
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), tools);
        current.resolve_replay_scope(invocation, role, &tools).await
    }

    async fn complete_streaming_with_replay(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: &event_bus::EventBus,
        replay: &crate::ResponsesReplayState,
    ) -> Result<ChatResponse, RuntimeError> {
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), tools);
        current
            .complete_streaming_with_replay(invocation, role, messages, &tools, bus, replay)
            .await
    }

    fn summary_stages(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Vec<crate::SummaryStage> {
        self.current().summary_stages(invocation, role)
    }

    async fn select_initial_provider(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        requires_tools: bool,
    ) -> Result<Option<crate::InitialProviderSelection>, RuntimeError> {
        self.current()
            .select_initial_provider(invocation, role, requires_tools)
            .await
    }

    fn initial_quota_hold(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Option<crate::QuotaHold> {
        self.current().initial_quota_hold(invocation, role)
    }

    fn initial_quota_refusal(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Option<RuntimeError> {
        self.current().initial_quota_refusal(invocation, role)
    }

    fn initial_pin_refusal(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Option<RuntimeError> {
        self.current().initial_pin_refusal(invocation, role)
    }

    async fn complete_streaming_with_replay_reserved(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        bus: &event_bus::EventBus,
        replay: &crate::ResponsesReplayState,
        reservation: Option<crate::ProviderReservation>,
        first: Option<&crate::SdkFirstRequest>,
        call: &crate::MainCall,
    ) -> Result<ChatResponse, RuntimeError> {
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), tools);
        current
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

    async fn sdk_recovery_request(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
        replay: &crate::ResponsesReplayState,
    ) -> Result<Option<crate::SdkFirstRequest>, RuntimeError> {
        let current = self.current();
        let tools = crate::edit_tools::for_model(current.as_ref(), tools);
        current
            .sdk_recovery_request(invocation, role, messages, &tools, replay)
            .await
    }

    fn waiting_for_provider_slot(&self, run_id: &str) -> bool {
        self.current().waiting_for_provider_slot(run_id)
    }

    fn tool_description_identity(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Result<Option<routing::ResolvedRoute>, RuntimeError> {
        self.current().tool_description_identity(invocation, role)
    }

    fn selected_model(&self, role: Role, category: Option<&str>) -> String {
        self.current().selected_model(role, category)
    }

    fn chain_models(&self, role: Role, category: Option<&str>) -> Vec<String> {
        self.current().chain_models(role, category)
    }

    fn review_models(
        &self,
        category: Option<&str>,
    ) -> Result<crate::ReviewCandidates, RuntimeError> {
        self.current().review_models(category)
    }

    fn selected_model_for_invocation(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> String {
        self.current()
            .selected_model_for_invocation(invocation, role)
    }

    async fn idle_connection_unchanged(
        &self,
        profile: &str,
        connection: &crate::idle_compaction::IdleConnection,
        request: &providers::ChatRequest,
    ) -> bool {
        self.current()
            .idle_connection_unchanged(profile, connection, request)
            .await
    }

    fn idle_connection(&self, profile: &str) -> Option<crate::idle_compaction::IdleConnection> {
        self.current().idle_connection(profile)
    }

    fn selected_attributes_for_invocation(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> config::ModelAttributes {
        self.current()
            .selected_attributes_for_invocation(invocation, role)
    }

    fn selected_model_for_run(&self, run_id: &str, role: Role, category: Option<&str>) -> String {
        self.current()
            .selected_model_for_run(run_id, role, category)
    }

    fn selected_reasoning_effort(&self, role: Role, category: Option<&str>) -> Option<String> {
        self.current().selected_reasoning_effort(role, category)
    }

    fn binding_preview(
        &self,
        role: Role,
        category: Option<&str>,
    ) -> Option<config::types::agents::ResolvedAgentBinding> {
        self.current().binding_preview(role, category)
    }

    fn category_configured(&self, role: Role, category: &str) -> bool {
        self.current().category_configured(role, category)
    }

    fn catalog_context_window(&self, selected_model: &str) -> Option<u64> {
        self.current().catalog_context_window(selected_model)
    }

    fn validate_model_preference(
        &self,
        preference: &crate::ModelPreference,
    ) -> Result<(), RuntimeError> {
        self.current().validate_model_preference(preference)
    }

    fn available_profiles(&self) -> Vec<super::ProfileSummary> {
        SwitchableModel::available_profiles(self)
    }

    fn route_pins(&self, run_id: &str) -> Vec<crate::RoutePinRecord> {
        self.current().route_pins(run_id)
    }

    fn take_sdk_answer(&self, run_id: &str) -> Option<String> {
        self.current().take_sdk_answer(run_id)
    }

    fn take_sdk_rejection(
        &self,
        run_id: &str,
    ) -> Option<providers::provider::claude_agent_sdk::HeldView> {
        self.current().take_sdk_rejection(run_id)
    }

    fn arm_sdk_release(&self, run_id: &str, fence: providers::sdk_boundary::ReleaseFence) -> bool {
        self.current().arm_sdk_release(run_id, fence)
    }

    fn restore_route_pins(&self, run_id: &str, pins: &[crate::RoutePinRecord]) {
        // The read guard is held while writing, so that a concurrent `replace` (which takes the
        // write lock) either copies this write or happens before it lands in the new generation.
        let current = self
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        current.restore_route_pins(run_id, pins);
    }

    fn pin_new_run_backends(&self, run_id: &str) {
        self.current().pin_new_run_backends(run_id);
    }

    fn new_run_setup_problem(&self, profile: &str) -> Option<String> {
        self.current().new_run_setup_problem(profile)
    }

    fn route_pins_by_run(&self) -> std::collections::BTreeMap<String, Vec<crate::RoutePinRecord>> {
        self.current().route_pins_by_run()
    }

    fn publish_model_catalog(&self, catalog: Arc<catalog::ModelCatalog>) {
        self.current().publish_model_catalog(catalog);
    }

    fn output_limit_catalogs(&self) -> Option<super::OutputLimitCatalogs> {
        self.current().output_limit_catalogs()
    }

    fn restore_output_limit_catalogs(&self, shared: &super::OutputLimitCatalogs) {
        self.current().restore_output_limit_catalogs(shared);
    }

    fn reasoning_pins(&self) -> Option<super::ReasoningPins> {
        self.current().reasoning_pins()
    }

    fn adopt_reasoning_pins(&self, shared: &super::ReasoningPins) {
        self.current().adopt_reasoning_pins(shared);
    }
}

pub struct UnconfiguredModel;

#[async_trait]
impl AgentModel for UnconfiguredModel {
    fn requires_admission(&self) -> bool {
        true
    }

    async fn admit(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
    ) -> Result<(), RuntimeError> {
        Err(RuntimeError::Model {
            reason: "no provider configured — open Settings".into(),
        })
    }

    async fn complete(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        Err(RuntimeError::Model {
            reason: "no provider configured — open Settings".into(),
        })
    }

    fn selected_model(&self, role: Role, _category: Option<&str>) -> String {
        format!("unresolved:{}", super::role_key(role))
    }
}
