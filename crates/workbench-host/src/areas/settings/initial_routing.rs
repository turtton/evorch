//! Credential-free preview and single-use approval of the default role routes.
use std::collections::BTreeMap;

use config::{
    Config, ModelKind, RouteCandidateConfig,
    binding_change::{INITIAL_ROLES, PreparedBindingChange},
    types::agents::explicit_refs,
};
use workbench_protocol::{
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    ids::OperationId,
    namespaces::settings::{
        InitialRoutingPreview, InitialRoutingRow, InitialRoutingStatus, PrepareInitialRouting,
        ResolveInitialRouting, SettingsRevision,
    },
    operation::OperationState,
};

use super::{Done, Failure, Inner, SettingsArea, error, lock, store::SaveError};

pub(super) struct Prepared {
    pub view: InitialRoutingPreview,
    pub change: Option<PreparedBindingChange>,
}

pub(super) struct Draft {
    pub view: InitialRoutingPreview,
    pub additions: BTreeMap<String, RouteCandidateConfig>,
}

impl Draft {
    pub fn new(mut view: InitialRoutingPreview, local: &Config, current: &Config) -> Self {
        let mut additions = BTreeMap::new();
        let refs = explicit_refs(&current.agents);
        let local_refs = explicit_refs(&local.agents);
        let Some(provider) = current.providers.get(&view.provider) else {
            view.problems
                .push("The selected provider is not in the effective configuration.".into());
            return Self { view, additions };
        };
        view.default_model.clone_from(&provider.default_model);
        if provider.default_model.is_empty()
            || !provider
                .enabled_model_ids()
                .contains(&provider.default_model)
            || provider.model_kind(&provider.default_model) != ModelKind::Chat
        {
            view.problems
                .push("The selected provider needs an enabled default chat model.".into());
        }
        for role in INITIAL_ROLES {
            let address = if matches!(role, "orchestrator" | "explorer" | "worker" | "reviewer") {
                role.to_owned()
            } else {
                format!("roles.{role}")
            };
            let explicit = refs.iter().any(|(from, _)| from == &address);
            let row = if explicit || current.routing.routes.contains_key(role) {
                let binding = current.agents.binding_for(role, None).expect("known role");
                let local_explicit = local_refs.iter().any(|(from, _)| from == &address);
                let source_matches = local_explicit == explicit
                    && local
                        .agents
                        .binding_for(role, None)
                        .is_ok_and(|local| local.models == binding.models);
                match chain_view(current, local, &binding.models) {
                    Ok(chain) => InitialRoutingRow {
                        role: role.into(),
                        status: InitialRoutingStatus::Keep,
                        before: chain.clone(),
                        after: chain,
                        reason: if explicit && !source_matches {
                            "Existing explicit chain from effective layers (config.d)"
                        } else if explicit {
                            "Existing explicit chain in config.toml"
                        } else {
                            "Existing same-name route"
                        }
                        .into(),
                    },
                    Err(reason) => conflict(role, reason),
                }
            } else if local.routing.routes.contains_key(role) {
                conflict(
                    role,
                    format!(
                        "routing.routes.{role} exists in config.toml but does not resolve in the effective configuration."
                    ),
                )
            } else if let Some((from, _)) = refs.iter().find(|(_, route)| route == role) {
                conflict(
                    role,
                    format!(
                        "Adding routing.routes.{role} would resolve the existing explicit reference at agents.{from}.models. Fix it manually."
                    ),
                )
            } else {
                additions.insert(
                    role.into(),
                    RouteCandidateConfig {
                        profile: view.provider.clone(),
                        ..Default::default()
                    },
                );
                InitialRoutingRow {
                    role: role.into(),
                    status: InitialRoutingStatus::Add,
                    before: "Undefined".into(),
                    after: format!(
                        "routing.routes.{role} = [{{ profile = {:?} }}]",
                        view.provider
                    ),
                    reason: format!(
                        "Uses the provider's default model ({:?}).",
                        view.default_model
                    ),
                }
            };
            view.rows.push(row);
        }
        Self { view, additions }
    }
}

fn conflict(role: &str, reason: String) -> InitialRoutingRow {
    InitialRoutingRow {
        role: role.into(),
        status: InitialRoutingStatus::Conflict,
        before: "Unresolved".into(),
        after: "Unchanged".into(),
        reason,
    }
}

fn chain_view(
    config: &Config,
    local: &Config,
    entries: &[config::ChainEntryConfig],
) -> Result<String, String> {
    let mut chains = Vec::new();
    for entry in entries {
        let route = &entry.route;
        let Some(candidates) = config.routing.routes.get(route).filter(|c| !c.is_empty()) else {
            return Err(format!("routing.routes.{route} is missing or empty."));
        };
        let mut chain = Vec::new();
        for candidate in candidates {
            if !config.providers.contains_key(&candidate.profile) {
                return Err(format!(
                    "routing.routes.{route} refers to missing provider {:?}.",
                    candidate.profile
                ));
            }
            let model = candidate.model_id(&config.providers).unwrap_or_default();
            if model.is_empty() || candidate.kind(&config.providers) != Some(ModelKind::Chat) {
                return Err(format!(
                    "routing.routes.{route} must resolve to chat models."
                ));
            }
            chain.push(format!(
                "{:?}/{model:?} ({}; speed: {}; daybreak: {}; auto: {})",
                candidate.profile,
                if candidate.model.is_none() {
                    "provider default"
                } else {
                    "explicit model"
                },
                candidate.speed.as_str(),
                candidate.daybreak.as_str(),
                candidate.auto
            ));
        }
        let source = if local.routing.routes.get(route) == Some(candidates) {
            "config.toml"
        } else {
            "effective layers (config.d)"
        };
        let effort = entry.reasoning_effort.as_deref().unwrap_or("default");
        let preset = entry.preset.as_deref().unwrap_or("default");
        chains.push(format!(
            "{route:?} [{source}; effort: {effort:?}; preset: {preset:?}]: {}",
            chain.join(" → ")
        ));
    }
    Ok(chains.join(" → "))
}

impl SettingsArea {
    pub fn initial_routing_preview(
        &self,
        id: &OperationId,
    ) -> Result<InitialRoutingPreview, WorkbenchError> {
        let state = lock(&self.inner()?.state);
        state
            .operations
            .get(id)
            .filter(|op| op.operation.state == OperationState::Ready)
            .and_then(|_| state.initial_routing.as_ref())
            .filter(|preview| &preview.view.prepare_id == id)
            .map(|preview| preview.view.clone())
            .ok_or_else(|| {
                error(
                    ErrorCode::NotFound,
                    "The initial routing preview is not available. Prepare it again.",
                    RetryAdvice::Never,
                )
            })
    }
}

impl Inner {
    pub(super) async fn prepare_initial_routing(
        &self,
        command: PrepareInitialRouting,
    ) -> Result<Done, Failure> {
        let _writer = self.writer.lock().await;
        let ready = {
            let state = lock(&self.state);
            let snapshot = &state.snapshot;
            snapshot.revision == command.expected_revision
                && snapshot.applied_revision.as_ref() == Some(&command.expected_revision)
                && snapshot.problem.is_none()
                && snapshot.apply_failure.is_none()
        };
        if !ready {
            return Err(SaveError::Invalid("Read the latest settings and apply the saved provider before preparing initial routing.".into()).into());
        }
        let store = self.store.clone();
        let prepared = Self::blocking(move || store.prepare_initial_routing(command)).await??;
        lock(&self.state).initial_routing = Some(prepared);
        Ok(Done {
            revision: None,
            message: None,
        })
    }

    pub(super) async fn resolve_initial_routing(
        &self,
        command: ResolveInitialRouting,
    ) -> Result<Done, (Failure, Option<SettingsRevision>)> {
        let _writer = self.writer.lock().await;
        let prepared = {
            let mut state = lock(&self.state);
            let live = state
                .operations
                .get(&command.prepare_id)
                .is_some_and(|op| op.operation.state == OperationState::Ready)
                && state
                    .initial_routing
                    .as_ref()
                    .is_some_and(|p| p.view.prepare_id == command.prepare_id);
            live.then(|| state.initial_routing.take()).flatten()
        };
        let Some(prepared) = prepared else {
            return Err((Failure { code: ErrorCode::NotFound, message: "The initial routing preview expired or was already resolved. Prepare it again.".into() }, None));
        };
        let no_write = Done {
            revision: None,
            message: None,
        };
        if !command.approved
            || (prepared.view.problems.is_empty()
                && prepared
                    .view
                    .rows
                    .iter()
                    .all(|row| row.status == InitialRoutingStatus::Keep))
        {
            return Ok(no_write);
        }
        let store = self.store.clone();
        let saved = Self::blocking(move || store.save_initial_routing(prepared))
            .await
            .map_err(|e| (e, None))?;
        let written = match saved {
            Ok(written) => written,
            Err(error) => {
                let _ = self.reread().await;
                return Err((error.into(), None));
            }
        };
        if let Err(failure) = self.reread().await {
            self.set_applied(None, Some(failure.message.clone()));
            return Err((failure, Some(written)));
        }
        if lock(&self.state).snapshot.revision != written {
            let failure = Failure::from(SaveError::Stale);
            self.set_applied(None, Some(failure.message.clone()));
            return Err((failure, Some(written)));
        }
        self.reload_revision(written.clone())
            .await
            .map_err(|e| (e, Some(written)))
    }
}
