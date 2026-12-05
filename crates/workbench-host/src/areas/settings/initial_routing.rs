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

pub(crate) struct SetupProposal {
    pub source: crate::projection::ProjectionSource,
    pub review: workbench_protocol::conversation::SetupReview,
    pub model: String,
    pub overrides: BTreeMap<String, (String, String)>,
}

pub(super) struct Prepared {
    pub proposal: Option<SetupProposal>,
    pub view: InitialRoutingPreview,
    pub change: Option<PreparedBindingChange>,
}

pub(super) struct Draft {
    pub view: InitialRoutingPreview,
    pub additions: BTreeMap<String, RouteCandidateConfig>,
}

impl Draft {
    pub fn new(
        mut view: InitialRoutingPreview,
        local: &Config,
        current: &Config,
        proposal: Option<&SetupProposal>,
    ) -> Self {
        let mut additions = BTreeMap::new();
        let refs = explicit_refs(&current.agents);
        let local_refs = explicit_refs(&local.agents);
        let Some(provider) = current.providers.get(&view.provider) else {
            view.problems
                .push("The selected provider is not in the effective configuration.".into());
            return Self { view, additions };
        };
        view.default_model =
            proposal.map_or_else(|| provider.default_model.clone(), |p| p.model.clone());
        if !enabled_chat(provider, &view.default_model) {
            view.problems
                .push("The selected provider needs an enabled chat model.".into());
        }
        for role in INITIAL_ROLES {
            let address = if matches!(role, "orchestrator" | "explorer" | "worker" | "reviewer") {
                role.to_owned()
            } else {
                format!("roles.{role}")
            };
            let explicit = refs.iter().any(|(from, _)| from == &address);
            let override_ = proposal.and_then(|p| p.overrides.get(role));
            let row = if (explicit || current.routing.routes.contains_key(role))
                && override_.is_some()
            {
                conflict(
                    role,
                    "Proposals cannot replace an existing assignment.".into(),
                )
            } else if explicit || current.routing.routes.contains_key(role) {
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
                            "Existing explicit chain from effective layers (included files)"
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
                let (profile, model) =
                    override_.map_or((&view.provider, &view.default_model), |(p, m)| (p, m));
                if let Some(provider) = current
                    .providers
                    .get(profile)
                    .filter(|p| enabled_chat(p, model))
                {
                    let fixed = (model != &provider.default_model).then(|| model.clone());
                    let model_field = fixed
                        .as_ref()
                        .map_or_else(String::new, |id| format!(", model = {id:?}"));
                    additions.insert(
                        role.into(),
                        RouteCandidateConfig {
                            profile: profile.clone(),
                            model: fixed.clone(),
                            ..Default::default()
                        },
                    );
                    InitialRoutingRow {
                        role: role.into(),
                        status: InitialRoutingStatus::Add,
                        before: "Undefined".into(),
                        after: format!(
                            "routing.routes.{role} = [{{ profile = {profile:?}{model_field} }}]"
                        ),
                        reason: if fixed.is_some() {
                            format!("Pins the model to {model:?}.")
                        } else {
                            format!("Uses the provider's default model ({model:?}).")
                        },
                    }
                } else {
                    conflict(role, "The proposal must use an enabled chat model.".into())
                }
            };
            view.rows.push(row);
        }
        Self { view, additions }
    }
}

pub(crate) fn enabled_chat(provider: &config::ProviderProfileConfig, model: &str) -> bool {
    !model.is_empty()
        && provider.enabled_model_ids().iter().any(|id| id == model)
        && provider.model_kind(model) == ModelKind::Chat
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

enum RouteCheck<'a> {
    Missing,
    MissingProvider(&'a str),
    InvalidModel,
}

// PR2's routing preview and the diagnostic projection use the same target
// resolution, but only the preview needs to name the user's routes or models.
fn checked_route<'a>(
    config: &'a Config,
    route: &str,
) -> Result<&'a [RouteCandidateConfig], RouteCheck<'a>> {
    let candidates = config
        .routing
        .routes
        .get(route)
        .filter(|c| !c.is_empty())
        .ok_or(RouteCheck::Missing)?;
    for candidate in candidates {
        if !config.providers.contains_key(&candidate.profile) {
            return Err(RouteCheck::MissingProvider(&candidate.profile));
        }
        if candidate
            .model_id(&config.providers)
            .is_none_or(str::is_empty)
            || candidate.kind(&config.providers) != Some(ModelKind::Chat)
        {
            return Err(RouteCheck::InvalidModel);
        }
    }
    Ok(candidates)
}

pub(super) fn diagnostic_routes(config: &Config) -> crate::setup_diagnostics::Routes {
    use crate::setup_diagnostics::RouteState;
    INITIAL_ROLES.map(|role| {
        let Ok(binding) = config.agents.binding_for(role, None) else {
            return RouteState::Unknown;
        };
        let mut state = RouteState::ResolvedInConfig;
        for entry in binding.models {
            match checked_route(config, &entry.route) {
                Ok(candidates)
                    if candidates.iter().all(|candidate| {
                        enabled_chat(
                            &config.providers[&candidate.profile],
                            candidate.model_id(&config.providers).unwrap_or_default(),
                        )
                    }) => {}
                Err(RouteCheck::Missing) => state = RouteState::Missing,
                _ => return RouteState::InvalidTarget,
            }
        }
        state
    })
}

fn chain_view(
    config: &Config,
    local: &Config,
    entries: &[config::ChainEntryConfig],
) -> Result<String, String> {
    let mut chains = Vec::new();
    for entry in entries {
        let route = &entry.route;
        let candidates = checked_route(config, route).map_err(|why| match why {
            RouteCheck::Missing => format!("routing.routes.{route} is missing or empty."),
            RouteCheck::MissingProvider(profile) => {
                format!("routing.routes.{route} refers to missing provider {profile:?}.")
            }
            RouteCheck::InvalidModel => {
                format!("routing.routes.{route} must resolve to chat models.")
            }
        })?;
        let mut chain = Vec::new();
        for candidate in candidates {
            let model = candidate.model_id(&config.providers).unwrap_or_default();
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
        let source = if local
            .routing
            .routes
            .get(route)
            .is_some_and(|local| local.as_slice() == candidates)
        {
            "config.toml"
        } else {
            "effective layers (included files)"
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
        proposal: Option<SetupProposal>,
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
        let prepared =
            Self::blocking(move || store.prepare_initial_routing(command, proposal)).await??;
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

impl SettingsArea {
    pub(crate) fn started_without_providers(&self) -> Result<bool, WorkbenchError> {
        Ok(self.inner()?.store.startup().providers.is_empty())
    }

    pub(crate) fn submit_setup_proposal(
        &self,
        source: crate::projection::ProjectionSource,
        thread: workbench_protocol::ids::ThreadId,
        provider: String,
        model: String,
        overrides: BTreeMap<String, (String, String)>,
    ) -> Result<(), WorkbenchError> {
        let revision = self.snapshot()?.revision;
        let prepare_id = OperationId::new(uuid::Uuid::new_v4().to_string())?;
        self.submit_inner(
            workbench_protocol::namespaces::settings::SettingsCommand::PrepareInitialRouting(
                PrepareInitialRouting {
                    operation_id: prepare_id.clone(),
                    expected_revision: revision.clone(),
                    provider: provider.clone(),
                },
            ),
            None,
            None,
            Some(SetupProposal {
                source,
                review: workbench_protocol::conversation::SetupReview {
                    thread,
                    prepare_id,
                    provider,
                    revision,
                },
                model,
                overrides,
            }),
            None,
        )?;
        Ok(())
    }

    pub(crate) fn setup_review(
        &self,
        thread: &workbench_protocol::ids::ThreadId,
    ) -> Result<Option<workbench_protocol::conversation::SetupReview>, WorkbenchError> {
        let state = lock(&self.inner()?.state);
        Ok(state.initial_routing.as_ref().and_then(|prepared| {
            let review = &prepared.proposal.as_ref()?.review;
            let op = state.operations.get(&review.prepare_id)?;
            (&review.thread == thread
                && op.operation.state == OperationState::Ready
                && review.revision == state.snapshot.revision)
                .then(|| review.clone())
        }))
    }
}

impl SettingsArea {
    /// A start may not race a write/reload. Keep the gate through root registration.
    pub(crate) fn setup_start_gate(
        &self,
        expected: &SettingsRevision,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, WorkbenchError> {
        let inner = self.inner()?;
        let gate = inner.writer.clone().try_lock_owned().map_err(|_| {
            error(
                ErrorCode::Busy,
                "Settings are changing. Try again once they are applied.",
                RetryAdvice::SameRequest,
            )
        })?;
        let state = lock(&inner.state);
        let snapshot = &state.snapshot;
        if &snapshot.revision != expected
            || snapshot.pending_apply()
            || snapshot.problem.is_some()
            || snapshot.apply_failure.is_some()
            || inner.store.check_revision(expected).is_err()
        {
            return Err(error(
                ErrorCode::Conflict,
                "Read and apply the latest Model Settings before starting setup.",
                RetryAdvice::UserActionRequired,
            ));
        }
        Ok(gate)
    }
}
