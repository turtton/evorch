//! Pure checkpoint compatibility checks. Shared affinity is never changed here.
use super::*;

pub(super) struct RecoveryOutputLimit {
    pub(super) profile: String,
    pub(super) model: String,
    pub(super) limit: Option<u64>,
}

impl RoutedModel {
    pub(super) fn validate_recovery_checkpoint(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        pins: &[crate::RoutePinRecord],
        input: Option<&crate::quiesce::ProviderInput>,
    ) -> Result<(), RuntimeError> {
        let incompatible = || model_error("current route/settings differ from recovery checkpoint");
        let mut scratch = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut seen = std::collections::BTreeSet::new();
        for pin in pins
            .iter()
            .filter(|pin| pin.chain != super::backend::BACKEND_PIN_CHAIN)
        {
            let key = normalize_chain_key(&pin.chain);
            if !seen.insert(key.clone()) {
                return Err(incompatible());
            }
            let (name, category) = key
                .split_once('/')
                .map_or((key.as_str(), None), |(r, c)| (r, Some(c)));
            let pin_role = [
                Role::Orchestrator,
                Role::Explorer,
                Role::Worker,
                Role::Reviewer,
                Role::WebResearcher,
                Role::Planner,
                Role::Advisor,
                Role::MultimodalLooker,
                Role::Evaluator,
            ]
            .into_iter()
            .find(|role| role_key(*role) == name)
            .ok_or_else(incompatible)?;
            let binding =
                self.binding_for_invocation(pin_role, category, invocation.review_basis.as_ref())?;
            let chain = self
                .router_for(false)
                .chain(key.clone(), &binding.models)
                .map_err(model_error)?;
            self.ensure_chat_chain(&chain)?;
            let pinned = routing::member_key(&pin.profile, &pin.model, pin.attributes);
            if !chain
                .members()
                .iter()
                .any(|m| m.target.member_key() == pinned)
            {
                return Err(incompatible());
            }
            if let Some(current) = scratch.pinned(&invocation.run_id, &key)
                && current.member_key() != pinned
            {
                return Err(incompatible());
            }
            scratch.pin(
                &invocation.run_id,
                &key,
                routing::RoutePin {
                    position: pin.position,
                    profile: pin.profile.clone(),
                    model: pin.model.clone(),
                    attributes: pin.attributes,
                },
            );
        }
        let Some(input) = input else {
            return Ok(());
        };
        let (route, generation, reasoning) = if invocation.model_preference.is_some() {
            // The explicit-selection branch does not touch affinity.
            let resolved = self.resolve_invocation(invocation, role, &input.request.tools)?;
            (
                resolved.route,
                resolved.generation,
                resolved.reasoning_effort,
            )
        } else {
            let (binding, choice) = self.resolve_binding_in(
                &mut scratch,
                invocation,
                role,
                &self.existing_run_router(&invocation.run_id, !input.request.tools.is_empty()),
            )?;
            let next = choice.chain.member(choice.position);
            let member = if invocation.model_system_destination.as_ref()
                == Some(&next.target.member_key())
                && next.target.member_key() != input.member_key()
            {
                // The next prompt is already prepared. Verify the actual
                // recorded wire against its own chain entry, not the next pin.
                let sent = input.member_key();
                choice
                    .chain
                    .members()
                    .iter()
                    .find(|member| member.target.member_key() == sent)
                    .ok_or_else(incompatible)?
            } else {
                next
            };
            (
                member.target.clone(),
                binding.generation,
                member.reasoning_effort.clone(),
            )
        };
        let provider = self
            .providers
            .get(&route.profile)
            .ok_or_else(incompatible)?;
        let model = route.model_id.as_str();
        let affinity = if provider.profile.api_protocol == model::ApiProtocol::OpenAiCodexResponses
        {
            providers::provider::codex::run_cache_affinity(&invocation.run_id)
        } else {
            invocation.run_id.clone()
        };
        if route.profile != input.profile
            || provider.profile.api_protocol != input.protocol
            || provider.profile.edit_tool_for(&route.model_id) != input.edit_tool
            || model != input.request.model
            || affinity != input.affinity_key
            || generation.temperature != input.request.temperature
            || reasoning != input.request.reasoning_effort
            || replay_service_tier(route.attributes.speed) != input.request.service_tier
            || access_program(route.attributes.daybreak) != input.request.access_program
            || self.checkpoint_output_limit(
                &invocation.run_id,
                &route,
                generation.max_tokens,
                input.request.max_tokens,
            )? != output_limits::checkpoint_limit(input.protocol, input.request.max_tokens)
        {
            return Err(incompatible());
        }
        Ok(())
    }
}
