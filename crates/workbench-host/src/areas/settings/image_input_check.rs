//! The image input warnings of the bindings view: for the models bound to the two roles that are
//! given images (`multimodal_looker` and the `visual` category of `worker`), which of them are not
//! known to accept image input. It says nothing about what a run delegates or sends.

use catalog::ModelCatalog;
use config::model_capabilities::{Source, Support};
use config::{Config, ModelEntryConfig, RoleProfileConfig};
use std::collections::BTreeSet;
use std::time::UNIX_EPOCH;
use workbench_protocol::namespaces::settings::{
    BindingSettingsView, ImageInputCheck, ImageInputStatus, ImageInputWarning,
};

#[cfg(test)]
mod tests;

/// The warnings of `profile` as references into the routes of `view`; `None` when there is none.
/// `catalog` is the models.dev data already in memory.
pub(super) fn check(
    config: &Config,
    profile: &RoleProfileConfig,
    view: &BindingSettingsView,
    catalog: Option<&ModelCatalog>,
) -> Option<ImageInputCheck> {
    let of = |role, category| warnings(config, profile, view, catalog, role, category);
    let multimodal_looker = of("multimodal_looker", None);
    let visual = of("worker", Some("visual"));
    if multimodal_looker.is_empty() && visual.is_empty() {
        return None;
    }
    Some(ImageInputCheck {
        catalog_fetched_at: catalog
            .and_then(|catalog| catalog.fetched_at().duration_since(UNIX_EPOCH).ok())
            .map(|age| age.as_secs()),
        multimodal_looker,
        visual,
    })
}

/// The warnings of one binding, in the order its chain reaches the models.
fn warnings(
    config: &Config,
    profile: &RoleProfileConfig,
    view: &BindingSettingsView,
    catalog: Option<&ModelCatalog>,
    role: &str,
    category: Option<&str>,
) -> Vec<ImageInputWarning> {
    let Ok(binding) = profile.agents.binding_for(role, category) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut warnings = Vec::new();
    for chain in &binding.models {
        let Some((route_index, route)) = view
            .routes
            .iter()
            .enumerate()
            .find(|(_, route)| route.name == chain.route)
        else {
            continue;
        };
        for (candidate_index, candidate) in route.candidates.iter().enumerate() {
            let name = candidate.provider_profile.as_str();
            let Some(provider) = config.providers.get(name) else {
                continue;
            };
            let model = candidate.model.as_ref().unwrap_or(&provider.default_model);
            if model.is_empty() || !seen.insert((name, model.as_str())) {
                continue;
            }
            let fallback;
            let entry = match provider.models.iter().find(|entry| &entry.id == model) {
                Some(entry) => entry,
                None => {
                    fallback = ModelEntryConfig::enabled(model.as_str());
                    &fallback
                }
            };
            let resolved = runtime::model_resolve::image_input_of(
                entry,
                Some(name),
                Some(provider.provider_type),
                catalog,
            );
            let status = match (resolved.support, resolved.source) {
                (Support::Supported, _) => continue,
                (Support::Unsupported, Some(Source::Config)) => ImageInputStatus::SettingFalse,
                (Support::Unsupported, _) => ImageInputStatus::ModelsDevNoImage,
                (Support::Unknown, _) => ImageInputStatus::Unknown,
            };
            let (Ok(route), Ok(candidate)) =
                (u16::try_from(route_index), u16::try_from(candidate_index))
            else {
                continue;
            };
            warnings.push(ImageInputWarning {
                route,
                candidate,
                status,
            });
        }
    }
    warnings
}
