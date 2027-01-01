//! Which image targets of `delegate` no configured model can serve (issue #1956).

use agents::Role;
use config::agent_categories::CategoryId;
use config::delegation_targets::{TargetRequirement, requirement};
use config::model_capabilities::Support;

use super::{RoutedModel, chain_key, role_key};

/// The image targets of `delegate` that are not offered. The default hides nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrozenImageTargets {
    pub multimodal_looker: bool,
    pub worker_visual: bool,
}

/// Whether one image target is offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TargetState {
    Shown,
    Hidden,
}

impl RoutedModel {
    /// Hidden only when the chain of the target has members that could serve a run and every
    /// one of them is known not to accept image input. A target whose chain has no such member,
    /// or cannot be expanded, is shown: this judgment is about image input alone, and admission
    /// reports the other problems. Cooldowns, stops and route pins are not looked at.
    pub(super) fn image_target_state(
        &self,
        role: Role,
        category: Option<&str>,
        catalog: Option<&catalog::ModelCatalog>,
    ) -> TargetState {
        let Ok(binding) = self.agents.binding_for(role_key(role), category) else {
            return TargetState::Shown;
        };
        let Ok(chain) = self
            .router
            .chain(chain_key(role, category), &binding.models)
        else {
            return TargetState::Shown;
        };
        if self.ensure_chat_chain(&chain).is_err() {
            return TargetState::Shown;
        }
        // The runs of both image targets always have tools.
        let mut structural = chain
            .members()
            .iter()
            .map(|member| &member.target)
            .filter(|target| {
                self.tool_router.is_member_configured(target) && !self.is_unlisted(target)
            })
            .peekable();
        if structural.peek().is_none()
            || structural.any(|target| self.may_accept_images(target, catalog))
        {
            TargetState::Shown
        } else {
            TargetState::Hidden
        }
    }

    /// Whether the member is not known to reject image input; the entry's `image_input`
    /// setting applies with or without `catalog`.
    fn may_accept_images(
        &self,
        target: &routing::ResolvedRoute,
        catalog: Option<&catalog::ModelCatalog>,
    ) -> bool {
        let provider = self.provider_configs.get(&target.profile);
        let fallback;
        let entry = match provider.and_then(|provider| {
            provider
                .models
                .iter()
                .find(|entry| entry.id == target.model_id)
        }) {
            Some(entry) => entry,
            None => {
                fallback = config::ModelEntryConfig::enabled(target.model_id.as_str());
                &fallback
            }
        };
        crate::model_resolve::image_input_of(
            entry,
            Some(&target.profile),
            provider.map(|provider| provider.provider_type),
            catalog,
        )
        .support
            != Support::Unsupported
    }

    pub(super) fn hidden_image_targets_with(
        &self,
        catalog: Option<&catalog::ModelCatalog>,
    ) -> FrozenImageTargets {
        let hidden = |role, category| {
            self.image_target_state(role, category, catalog) == TargetState::Hidden
        };
        FrozenImageTargets {
            multimodal_looker: hidden(Role::MultimodalLooker, None),
            worker_visual: hidden(Role::Worker, Some(CategoryId::Visual.as_str())),
        }
    }

    /// Judged against the current generation's catalog, which is not loaded for this.
    pub(super) fn current_image_target_refusal(
        &self,
        role: Role,
        category: Option<&str>,
    ) -> Option<String> {
        let TargetRequirement::ImageInput = requirement(role_key(role), category)?;
        let catalog = self.output_limit_state().current_catalog();
        if self.image_target_state(role, category, catalog.as_deref()) == TargetState::Shown {
            return None;
        }
        Some(image_target_unavailable(role, category))
    }
}

/// Why a delegation to an image target is refused.
pub(crate) fn image_target_unavailable(role: Role, category: Option<&str>) -> String {
    let target = category.map_or_else(
        || role_key(role).to_owned(),
        |category| format!("{} with category {category}", role_key(role)),
    );
    format!("{target} is unavailable: no configured model of its route accepts image input")
}
