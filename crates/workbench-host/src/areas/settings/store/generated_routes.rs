//! Routes proposed from the catalog grouping (ADR 0030, #1989): the preview of them, and the
//! write of the ones the person selected.
//!
//! An add writes only new routes, after the file as it is, and only while the proposals it
//! showed are still what the grouping makes of the configuration.
use super::{
    ConfigStore, SaveError, initial_validation_error, local_view,
    route_append::{Limits, RoutingLayers},
};
use crate::areas::settings::bindings;
use catalog::ModelCatalog;
use config::{Config, DEFAULT_ROLE_PROFILE, RouteCandidateConfig};
use runtime::model_grouping::propose_routes;
use std::{cell::OnceCell, collections::BTreeSet, sync::Arc};
use workbench_protocol::{
    limits::MAX_NAME_BYTES,
    namespaces::settings::{
        AddGeneratedRoutes, GeneratedRoute, GeneratedRouteCounts, GeneratedRoutePreview,
        MAX_DOCUMENT_BYTES, MAX_GENERATED_ROUTE_PREVIEW_BYTES, MAX_ROUTE_CANDIDATES, MAX_ROUTES,
        PrepareGeneratedRoutes, RouteCandidate, SettingsRevision,
    },
    validation::check_line,
};

const CHANGED: &str = "The configuration changed. Generate the routes again.";
const UNEDITABLE: &str = "The routing of config.toml is written in a form that cannot take new routes. Add them in the Routing tab.";
const TOO_LARGE: &str = "The selected routes do not fit. Select fewer routes.";

/// A preview with what it was made from, held while its operation is retained.
pub(in crate::areas::settings) struct PreparedRoutes {
    pub(in crate::areas::settings) view: GeneratedRoutePreview,
    catalog: Arc<ModelCatalog>,
    layers: RoutingLayers,
}

impl ConfigStore {
    /// What the grouping proposes for one role profile of the file at the quoted revision.
    pub(in crate::areas::settings) fn prepare_generated_routes(
        &self,
        command: PrepareGeneratedRoutes,
        catalog: Arc<ModelCatalog>,
    ) -> Result<PreparedRoutes, SaveError> {
        let before = self.read()?;
        if self.revision_for(&before) != command.expected_revision {
            return Err(SaveError::Stale);
        }
        let text = String::from_utf8(before)
            .map_err(|_| SaveError::Io("the configuration file is not text".into()))?;
        let profile = command
            .profile
            .filter(|profile| profile != DEFAULT_ROLE_PROFILE);
        let scope = profile.as_deref().unwrap_or(DEFAULT_ROLE_PROFILE);
        self.refuse_included_profiles(&text, &[scope.to_owned()])?;
        // Taken before the included files are read for the proposals.
        let layers = self.routing_layers(&text);
        let effective = self.compose_for_proposals(&text)?;
        if local_view(&text)
            .map_err(initial_validation_error)?
            .role_profile_config(Some(scope))
            .is_none()
        {
            return Err(SaveError::Invalid(format!(
                "Role profile '{scope}' does not exist"
            )));
        }
        let (proposals, counts) = proposals_of(&effective, scope, &catalog);
        let fetched = catalog
            .fetched_at()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|since| since.as_secs());
        let view = pack_preview(
            GeneratedRoutePreview {
                prepare_id: command.operation_id,
                revision: command.expected_revision,
                profile,
                catalog_fetched_at: fetched,
                proposals: Vec::new(),
                not_proposed: counts,
            },
            proposals,
        );
        // Never approve a partial display or send a potentially sensitive identifier.
        let encoded = serde_json::to_string(&view).unwrap_or_default();
        if view.validate().is_err()
            || secret_guard::SecretRedactor::from_env()
                .redact(&encoded)
                .text
                != encoded
        {
            return Err(SaveError::Invalid(
                "The proposed routes cannot be displayed safely. Add them in the Routing tab."
                    .into(),
            ));
        }
        self.check_revision(&view.revision)?;
        Ok(PreparedRoutes {
            view,
            catalog,
            layers,
        })
    }

    /// Adds the routes `command` names, exactly as `prepared` showed them. Returns the revision
    /// written.
    pub(in crate::areas::settings) fn add_generated_routes(
        &self,
        prepared: &PreparedRoutes,
        command: &AddGeneratedRoutes,
        verified: Option<&crate::issue_submission::VerifiedLocal>,
    ) -> Result<SettingsRevision, SaveError> {
        self.add_generated_routes_within(prepared, command, verified, Limits::default())
    }

    pub(super) fn add_generated_routes_within(
        &self,
        prepared: &PreparedRoutes,
        command: &AddGeneratedRoutes,
        verified: Option<&crate::issue_submission::VerifiedLocal>,
        limits: Limits,
    ) -> Result<SettingsRevision, SaveError> {
        let view = &prepared.view;
        if command.expected_revision != view.revision {
            return Err(SaveError::Stale);
        }
        let mut names = BTreeSet::new();
        let mut selected = Vec::with_capacity(command.names.len());
        for name in &command.names {
            let mut shown = view.proposals.iter().filter(|route| &route.name == name);
            match (names.insert(name), shown.next(), shown.next()) {
                (true, Some(route), None) => selected.push(route),
                _ => {
                    return Err(SaveError::Invalid(
                        "Select routes of the preview, each once.".into(),
                    ));
                }
            }
        }
        let scope = view.profile.as_deref().unwrap_or(DEFAULT_ROLE_PROFILE);
        let changed = || SaveError::Invalid(CHANGED.into());
        let unchanged_layers = |text: &str| {
            if self.routing_layers(text) == prepared.layers {
                Ok(())
            } else {
                Err(changed())
            }
        };
        // The configuration the new text has to compose: the current one with these routes.
        let expected = OnceCell::<Config>::new();
        self.save_edited_guarded(
            &view.revision,
            verified,
            |current, _| {
                self.refuse_included_profiles(current, &[scope.to_owned()])?;
                unchanged_layers(current)?;
                let mut effective = self.compose_for_proposals(current)?;
                let (latest, _) = proposals_of(&effective, scope, &prepared.catalog);
                if selected.iter().any(|route| !latest.contains(route)) {
                    return Err(changed());
                }
                let routes: Vec<(String, Vec<RouteCandidateConfig>)> = selected
                    .iter()
                    .map(|route| (route.name.clone(), configured(&route.candidates)))
                    .collect();
                let text = config::append_new_routes(current, scope, &routes)
                    .filter(|text| text.starts_with(current))
                    .ok_or_else(|| SaveError::Invalid(UNEDITABLE.into()))?;
                let fits = text.len() <= limits.document_bytes.min(MAX_DOCUMENT_BYTES)
                    && route_count(&text, scope)? <= MAX_ROUTES
                    && bindings::view_fits(&text, scope, limits.view_bytes);
                if !fits {
                    return Err(SaveError::Invalid(TOO_LARGE.into()));
                }
                let routing = if scope == DEFAULT_ROLE_PROFILE {
                    Some(&mut effective.routing)
                } else {
                    effective
                        .role_profiles
                        .get_mut(scope)
                        .map(|profile| &mut profile.routing)
                };
                routing.ok_or_else(changed)?.routes.extend(routes);
                expected.get_or_init(|| effective);
                Ok(text)
            },
            |composed| {
                if expected.get() == Some(composed) {
                    Ok(())
                } else {
                    Err(SaveError::Invalid(UNEDITABLE.into()))
                }
            },
            &unchanged_layers,
        )
    }

    /// [`Self::compose`]; a refusal never carries the text of an included file.
    fn compose_for_proposals(&self, text: &str) -> Result<Config, SaveError> {
        Config::load_checked_with_file_text(&self.options(), &self.path(), text)
            .map_err(initial_validation_error)
    }
}

/// The routes `profile` of the file `text` holds, which the Routing screen shows.
fn route_count(text: &str, profile: &str) -> Result<usize, SaveError> {
    Ok(local_view(text)
        .map_err(initial_validation_error)?
        .role_profile_config(Some(profile))
        .map_or(0, |selected| selected.routing.routes.len()))
}

fn configured(candidates: &[RouteCandidate]) -> Vec<RouteCandidateConfig> {
    candidates
        .iter()
        .map(|candidate| RouteCandidateConfig {
            profile: candidate.provider_profile.clone(),
            model: candidate.model.clone(),
            ..Default::default()
        })
        .collect()
}

/// The proposals of `scope` that can be shown whole, in name order, and why the others are not
/// among them. Preview and add judge them with this one function.
fn proposals_of(
    effective: &Config,
    scope: &str,
    catalog: &ModelCatalog,
) -> (Vec<GeneratedRoute>, GeneratedRouteCounts) {
    let routing = effective
        .role_profile_config(Some(scope))
        .map(|profile| profile.routing)
        .unwrap_or_default();
    let found = propose_routes(&effective.providers, &routing, catalog);
    let mut counts = GeneratedRouteCounts {
        already_grouped: found.already_grouped,
        name_conflict: found.name_conflict,
        several_models_match: found.several_models_match,
        undisplayable: 0,
        over_limit: 0,
    };
    let redactor = secret_guard::SecretRedactor::from_env();
    let shown = |value: &str| {
        check_line("proposal", value, MAX_NAME_BYTES, false).is_ok()
            && redactor.redact(value).text == value
    };
    let mut proposals = Vec::new();
    for route in found.routes {
        if route.candidates.len() > MAX_ROUTE_CANDIDATES {
            counts.over_limit += 1;
        } else if !shown(&route.name)
            || !route.candidates.iter().all(|candidate| {
                shown(&candidate.profile) && candidate.model.as_deref().is_some_and(shown)
            })
        {
            counts.undisplayable += 1;
        } else {
            proposals.push(GeneratedRoute {
                name: route.name,
                candidates: route
                    .candidates
                    .into_iter()
                    .map(|candidate| RouteCandidate {
                        provider_profile: candidate.profile,
                        model: candidate.model,
                        auto: candidate.auto,
                        speed: Default::default(),
                        daybreak: Default::default(),
                    })
                    .collect(),
            });
        }
    }
    (proposals, counts)
}

/// `view` with the proposals that fit it, one at a time in order; the others are counted and
/// cannot be selected.
fn pack_preview(
    mut view: GeneratedRoutePreview,
    proposals: Vec<GeneratedRoute>,
) -> GeneratedRoutePreview {
    let mut counts = view.not_proposed;
    let count = |count: usize| u32::try_from(count).unwrap_or(u32::MAX);
    // Measured with the largest count, so the final number only takes less.
    view.not_proposed.over_limit = counts.over_limit.saturating_add(count(proposals.len()));
    let weight = |value: &dyn Fn() -> serde_json::Result<Vec<u8>>| {
        value().map_or(usize::MAX, |bytes| bytes.len())
    };
    let mut size = weight(&|| serde_json::to_vec(&view));
    for proposal in proposals {
        let added = weight(&|| serde_json::to_vec(&proposal))
            .saturating_add(usize::from(!view.proposals.is_empty()));
        if view.proposals.len() < MAX_ROUTES
            && size.saturating_add(added) <= MAX_GENERATED_ROUTE_PREVIEW_BYTES
        {
            size += added;
            view.proposals.push(proposal);
        } else {
            counts.over_limit = counts.over_limit.saturating_add(1);
        }
    }
    view.not_proposed = counts;
    view
}

#[cfg(test)]
mod tests;
