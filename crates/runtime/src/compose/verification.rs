use providers::ProviderError;
use std::collections::{BTreeMap, BTreeSet};

use super::stage_scan::{MemberState, ScanResult, StageScan};
use super::{FallbackAttempt, RoutedModel, model_error};

pub(super) enum RouteFailure {
    Unlisted(String),
    Unavailable(String),
}

/// The validation failure of a new run's head, held back at admission because the head is
/// stopped by its quota rule and the run may well be placed elsewhere. In memory only; the
/// run's first selection takes it (see `RoutedModel::initial_provider_selection`).
pub(super) struct HeldAdmission {
    profile: String,
    failure: RouteFailure,
}

impl RoutedModel {
    /// Verify every composed profile, including cross-role fallbacks and explicit selections.
    /// Results, including failures, are retained until this composition is replaced.
    pub async fn verify_candidates(&self) -> BTreeSet<String> {
        self.verification
            .get_or_init(|| async {
                let mut endpoints = BTreeMap::new();
                let mut profiles = BTreeMap::new();
                for (name, provider) in &self.providers {
                    match provider.client.list_models(&provider.auth).await {
                        Ok(Some(models)) => {
                            profiles.insert(name.clone(), Ok(models));
                            continue;
                        }
                        Err(error) => {
                            profiles.insert(name.clone(), Err(error));
                            continue;
                        }
                        Ok(None) => {}
                    }
                    let key = (
                        provider.profile.base_url.trim_end_matches('/').to_owned(),
                        provider.auth.api_key.clone(),
                    );
                    let result = match endpoints.get(&key) {
                        Some(result) => result,
                        None => {
                            let result = providers::list_models(&key.0, &provider.auth)
                                .await
                                .map_err(|error| match error {
                                    ProviderError::Http { status, .. } => ProviderError::Http {
                                        status,
                                        body: "catalog verification failed".into(),
                                    },
                                    other => other,
                                });
                            endpoints.entry(key).or_insert(result)
                        }
                    };
                    profiles.insert(name.clone(), result.clone());
                }
                profiles
            })
            .await
            .iter()
            .filter(|(_, result)| result.is_ok())
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Admits a run when its selected route verifies. Other configured routes only
    /// lose their place in fallback, so one broken profile cannot stop every run.
    pub(super) async fn admit_candidates(
        &self,
        invocation: &crate::AgentInvocationContext,
        role: agents::Role,
    ) -> Result<(), crate::RuntimeError> {
        if invocation.review_basis.is_some() {
            return self.admit_review_candidates(invocation, role).await;
        }
        let mut chain = None;
        let selected = match &invocation.model_preference {
            Some(preference) => {
                let provider = self.providers.get(&preference.profile).ok_or_else(|| {
                    self.provider_unavailable(
                        &preference.profile,
                        format!(
                            "selected provider profile `{}` is not configured",
                            preference.profile
                        ),
                        invocation,
                    )
                })?;
                routing::ResolvedRoute {
                    profile: preference.profile.clone(),
                    model_id: preference
                        .model
                        .clone()
                        .unwrap_or_else(|| provider.profile.default_model.clone()),
                    attributes: config::ModelAttributes::new(preference.speed, preference.daybreak),
                }
            }
            None => {
                let (_, choice) = self.resolve_admission_binding(invocation, role)?;
                let selected = choice.chain.member(choice.position).target.clone();
                chain = Some((choice.chain, choice.position));
                selected
            }
        };
        // Before anything else, so that a member that is not set up never reaches a fallback of
        // an explicit selection or a review. A role chain with another member that can serve here
        // passes the member by at its send instead (the run is refused only when none can).
        if let Some(error) = self.setup_required(&selected.profile, invocation) {
            if self.another_member_can_serve(chain.as_ref(), invocation) {
                self.verify_candidates().await;
                self.report_unverified_routes(&selected, invocation);
                return Ok(());
            }
            return Err(self.report_setup_required(error, invocation));
        }
        self.verify_candidates().await;
        if let Some(failure) = self.route_failure(&selected) {
            // A new run whose head is stopped by its quota rule may be placed on another member,
            // so the head's validation failure is held for its first selection instead of
            // refusing the run here. A run that is not new keeps its pin and is refused as ever.
            if invocation.model_preference.is_none()
                && self.capacity.quota_stop(&selected.profile).is_some()
                && self.is_new_initial_selection(invocation, role)
            {
                self.held_admission
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(
                        invocation.run_id.clone(),
                        HeldAdmission {
                            profile: selected.profile.clone(),
                            failure,
                        },
                    );
                return Ok(());
            }
            return Err(self.route_failure_error(&selected.profile, failure, invocation));
        }
        self.report_unverified_routes(&selected, invocation);
        Ok(())
    }

    /// Admits a run that holds an unfinished Claude Agent SDK summary boundary (one that stopped
    /// its session and was not completed). The boundary completes only on the session of the
    /// member the run is pinned to, so nothing is chosen here: the run's route is resolved on a
    /// copy of its affinity, and a run that would have to move to another member, or whose
    /// member is not usable, is refused with its pins, backend records and admission state as
    /// they were. `checkpoint` is the boundary's, when its record could be read.
    pub(super) async fn admit_stopped(
        &self,
        invocation: &crate::AgentInvocationContext,
        role: agents::Role,
        checkpoint: Option<&str>,
    ) -> Result<(), crate::RuntimeError> {
        let refused = |cause: &str| {
            let boundary = checkpoint.map_or_else(
                || "its record could not be read".to_owned(),
                |checkpoint| format!("checkpoint {checkpoint}"),
            );
            model_error(format!(
                "{} cannot be admitted: it holds an unfinished Claude Agent SDK summary boundary ({boundary}), which completes only on the member it is pinned to, and {cause}; nothing was moved or sent. Continue the run once that member is available.",
                invocation.run_id
            ))
        };
        let router =
            self.existing_run_router(&invocation.run_id, invocation.review_basis.is_some());
        let mut scratch = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let resolved = self.resolve_invocation_in(invocation, role, &router, &mut scratch)?;
        let route = resolved.route;
        if let (Some(before), Some(_)) = (&resolved.pinned_before, &resolved.chain)
            && *before != route.member_key()
        {
            return Err(refused(&format!(
                "{}/{} is not usable now, so the run would move to {}/{}",
                before.profile, before.model, route.profile, route.model_id
            )));
        }
        if let Some(error) = self.setup_required_in(&mut scratch, &route.profile, invocation) {
            return Err(self.report_setup_required(error, invocation));
        }
        self.verify_candidates().await;
        if let Some(failure) = self.route_failure(&route) {
            return Err(self.route_failure_error(&route.profile, failure, invocation));
        }
        self.report_unverified_routes(&route, invocation);
        Ok(())
    }

    /// The refusal of a run that would be served by a backend that is not set up on `profile`:
    /// only the user can change that, so it is never retried and never moved to another member.
    /// `None` when the run's backend there is set up, or is not the resident SDK. Reads no
    /// credential and starts nothing; judged on every call, so signing in takes effect at once.
    pub(super) fn setup_required(
        &self,
        profile: &str,
        invocation: &crate::AgentInvocationContext,
    ) -> Option<crate::RuntimeError> {
        let provider = self.providers.get(profile)?;
        // A backend that cannot be looked at is judged by the request that meets it.
        let (backend, client) = self
            .run_client(&invocation.run_id, invocation.purpose, provider)
            .ok()?;
        Self::setup_problem(profile, backend, client)
    }

    /// [`Self::setup_required`] on the given affinity, which the backend choice is pinned into:
    /// a scratch copy for a look that must change nothing the run's requests decide from.
    pub(super) fn setup_required_in(
        &self,
        affinity: &mut routing::SessionAffinity,
        profile: &str,
        invocation: &crate::AgentInvocationContext,
    ) -> Option<crate::RuntimeError> {
        let provider = self.providers.get(profile)?;
        let backend =
            Self::backend_in(affinity, &invocation.run_id, invocation.purpose, provider).ok()?;
        Self::setup_problem(profile, backend, provider.client_for(backend))
    }

    /// Whether a role-chain run (`chain` is the chain and the selected position) whose selected
    /// member is not set up has another member that can serve here. Judged on a copy of the
    /// affinity and from what the clients already know, so nothing is pinned or looked up.
    fn another_member_can_serve(
        &self,
        chain: Option<&(routing::Chain, usize)>,
        invocation: &crate::AgentInvocationContext,
    ) -> bool {
        let Some((chain, selected)) = chain else {
            return false;
        };
        if invocation.model_preference.is_some()
            || invocation.purpose == event_bus::RequestPurpose::EscalationReview
        {
            return false;
        }
        let mut scratch = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        chain
            .members()
            .iter()
            .enumerate()
            .filter(|(position, _)| position != selected)
            .any(|(_, member)| {
                self.local_unavailable_in(&mut scratch, &member.target.profile, invocation)
                    .is_none()
            })
    }

    /// Why the run cannot be served on `profile` here and now, from what its client already
    /// knows: it is not set up, or it is a stand-in for one that could not be built. `None` when
    /// it can. Reads no credential, starts nothing and sends nothing.
    pub(super) fn local_unavailable(
        &self,
        profile: &str,
        invocation: &crate::AgentInvocationContext,
    ) -> Option<crate::RuntimeError> {
        let provider = self.providers.get(profile)?;
        // A backend that cannot be looked at is judged by the request that meets it.
        let (backend, client) = self
            .run_client(&invocation.run_id, invocation.purpose, provider)
            .ok()?;
        Self::local_problem(profile, backend, client)
    }

    /// [`Self::local_unavailable`] on the given affinity, which the backend choice is pinned into:
    /// a scratch copy for a look that must change nothing the run's requests decide from.
    pub(super) fn local_unavailable_in(
        &self,
        affinity: &mut routing::SessionAffinity,
        profile: &str,
        invocation: &crate::AgentInvocationContext,
    ) -> Option<crate::RuntimeError> {
        let provider = self.providers.get(profile)?;
        let backend =
            Self::backend_in(affinity, &invocation.run_id, invocation.purpose, provider).ok()?;
        Self::local_problem(profile, backend, provider.client_for(backend))
    }

    /// The one judgement of whether the client resolved for a request cannot serve it: the
    /// backend's own setup first, then a stand-in client's reason. Touches no affinity.
    pub(super) fn local_problem(
        profile: &str,
        backend: Option<config::SubscriptionBackend>,
        client: &std::sync::Arc<dyn providers::ProviderClient>,
    ) -> Option<crate::RuntimeError> {
        Self::setup_problem(profile, backend, client).or_else(|| {
            client
                .unavailable_reason()
                .map(|reason| crate::RuntimeError::Model { reason })
        })
    }

    /// The text of a [`Self::local_problem`], without the wrapper of its error.
    pub(super) fn local_reason(problem: &crate::RuntimeError) -> String {
        match problem {
            crate::RuntimeError::SetupRequired { reason, .. }
            | crate::RuntimeError::Model { reason } => reason.clone(),
            other => other.to_string(),
        }
    }

    fn setup_problem(
        profile: &str,
        backend: Option<config::SubscriptionBackend>,
        client: &std::sync::Arc<dyn providers::ProviderClient>,
    ) -> Option<crate::RuntimeError> {
        if backend != Some(config::SubscriptionBackend::AgentSdk) {
            return None;
        }
        client
            .setup_readiness()
            .err()
            .map(|problem| crate::RuntimeError::SetupRequired {
                profile: profile.to_owned(),
                reason: problem.reason,
            })
    }

    /// [`Self::setup_required`] as an admission result, reported as an unavailable provider.
    pub(super) fn ensure_set_up(
        &self,
        profile: &str,
        invocation: &crate::AgentInvocationContext,
    ) -> Result<(), crate::RuntimeError> {
        let Some(error) = self.setup_required(profile, invocation) else {
            return Ok(());
        };
        Err(self.report_setup_required(error, invocation))
    }

    /// Shows the setup refusal as a diagnostic of the run and hands it back as the error.
    fn report_setup_required(
        &self,
        error: crate::RuntimeError,
        invocation: &crate::AgentInvocationContext,
    ) -> crate::RuntimeError {
        if let crate::RuntimeError::SetupRequired { reason, .. } = &error {
            self.emit_unavailable(
                event_bus::DiagnosticSeverity::Error,
                event_bus::setup_required::run_refusal(reason)
                    .chars()
                    .take(500)
                    .collect(),
                invocation,
            );
        }
        error
    }

    /// Why a new run on `profile` could not start now because the provider is not set up. The
    /// profile's own choice for new runs decides, not any run's saved one. `None` when it can.
    pub(super) fn new_run_setup_problem(&self, profile: &str) -> Option<String> {
        let provider = self.providers.get(profile)?;
        let backend = provider.profile.new_run_backend;
        if backend != Some(config::SubscriptionBackend::AgentSdk) {
            return None;
        }
        provider
            .client_for(backend)
            .setup_readiness()
            .err()
            .map(|problem| problem.reason)
    }

    /// The error a failed validation of `profile`'s route ends a run with.
    pub(super) fn route_failure_error(
        &self,
        profile: &str,
        failure: RouteFailure,
        invocation: &crate::AgentInvocationContext,
    ) -> crate::RuntimeError {
        match failure {
            RouteFailure::Unlisted(reason) => crate::RuntimeError::Model { reason },
            RouteFailure::Unavailable(detail) => {
                self.provider_unavailable(profile, detail, invocation)
            }
        }
    }

    pub(super) fn take_held_admission(&self, run_id: &str) -> Option<HeldAdmission> {
        self.held_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(run_id)
    }

    /// The error of the validation failure `held` that the run's selection did not move past.
    pub(super) fn held_admission_error(
        &self,
        held: HeldAdmission,
        invocation: &crate::AgentInvocationContext,
    ) -> crate::RuntimeError {
        self.route_failure_error(&held.profile, held.failure, invocation)
    }

    /// Whether the run has not chosen its member yet: no pin on its role's chain and no input
    /// restored from a checkpoint. A run that has sent a request, or was restored, is
    /// re-admitted and keeps its pin whatever a quota says.
    fn is_new_initial_selection(
        &self,
        invocation: &crate::AgentInvocationContext,
        role: agents::Role,
    ) -> bool {
        let key = super::chain_key(role, invocation.category.as_deref());
        let pinned = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pinned(&invocation.run_id, &key)
            .is_some();
        !pinned
            && !self
                .checkpoint_inputs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&invocation.run_id)
    }

    /// The member the admitted run's chain resolves to now. While providers have request
    /// limits, a run with no pin yet is only resolved on a copy of the affinity: its first
    /// request chooses and pins its member (it may have to pass a full profile by), and a pin
    /// written here would make it look like a run that has already chosen.
    fn resolve_admission_binding(
        &self,
        invocation: &crate::AgentInvocationContext,
        role: agents::Role,
    ) -> Result<
        (
            config::types::agents::ResolvedAgentBinding,
            super::ChainChoice,
        ),
        crate::RuntimeError,
    > {
        let unpinned = self.capacity.selects_initial_member()
            && self
                .affinity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pinned(
                    &invocation.run_id,
                    &super::chain_key(role, invocation.category.as_deref()),
                )
                .is_none();
        if !unpinned {
            return self.resolve_binding(invocation, role, false);
        }
        let router = self.existing_run_router(&invocation.run_id, false);
        let mut scratch = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        self.resolve_binding_in(&mut scratch, invocation, role, &router)
    }

    async fn admit_review_candidates(
        &self,
        invocation: &crate::AgentInvocationContext,
        role: agents::Role,
    ) -> Result<(), crate::RuntimeError> {
        if invocation.model_preference.is_some() {
            return Err(model_error(
                "model preference cannot override a final-review chain",
            ));
        }
        let router = self.existing_run_router(&invocation.run_id, true);
        if self.is_new_initial_selection(invocation, role) {
            let binding = self.binding_for_invocation(
                role,
                invocation.category.as_deref(),
                invocation.review_basis.as_ref(),
            )?;
            let moves = binding.models.iter().enumerate().any(|(entry, member)| {
                entry + 1 < binding.models.len()
                    && member.when_unavailable == config::ChainWhenUnavailable::NextPool
            });
            if self.capacity.has_stop_rules() || moves {
                return self.admit_review_by_stage(invocation, role, &router).await;
            }
        }
        let (_, choice) = self.resolve_binding(invocation, role, true)?;
        // Before the catalogs are asked, so that a head that is not set up costs nobody a lookup.
        self.ensure_set_up(
            &choice.chain.member(choice.position).target.profile,
            invocation,
        )?;
        self.verify_candidates().await;
        let mut position = choice.position;
        let mut cycle = None;
        loop {
            let selected = &choice.chain.member(position).target;
            self.ensure_set_up(&selected.profile, invocation)?;
            let Some(failure) = self.route_failure(selected) else {
                routing::pin(
                    &mut self
                        .affinity
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    &invocation.run_id,
                    &choice.chain,
                    position,
                );
                self.report_unverified_routes(selected, invocation);
                return Ok(());
            };
            let detail = match failure {
                RouteFailure::Unlisted(reason) | RouteFailure::Unavailable(reason) => reason,
            };
            let step = FallbackAttempt {
                failed: position,
                from: selected,
                failure: routing::FailureKind::Other,
                transient: false,
                retry_after: None,
                detail: None,
            };
            let Some(next) = self
                .advance_fallback(&router, &choice.chain, &mut cycle, step, invocation, None)
                .await
            else {
                return Err(self.provider_unavailable(
                    &selected.profile,
                    format!("final-review candidates exhausted: {detail}"),
                    invocation,
                ));
            };
            position = next;
        }
    }

    /// Chooses the member of a new final-review run the way a new run's first request does:
    /// each stage waits or moves on, a stopped member is passed by and a full one is judged
    /// without a slot being taken. A re-admitted run does not come here and keeps its pin.
    async fn admit_review_by_stage(
        &self,
        invocation: &crate::AgentInvocationContext,
        role: agents::Role,
        router: &routing::Router,
    ) -> Result<(), crate::RuntimeError> {
        let mut scratch = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let (binding, choice) = self.resolve_binding_in(&mut scratch, invocation, role, router)?;
        let members = choice.chain.members();
        let first = choice.position;
        self.ensure_set_up(&members[first].target.profile, invocation)?;
        self.verify_candidates().await;
        let mut scan = StageScan::new();
        let mut result = None;
        for position in std::iter::once(first).chain(choice.chain.scan_order(first)) {
            let target = &members[position].target;
            // The head is the member the run uses; the others are only passed by or taken.
            let state = if !router.is_member_available(target)
                || self.route_failure(target).is_some()
                || (position != first && self.setup_required(&target.profile, invocation).is_some())
            {
                MemberState::Ineligible
            } else if self.capacity.quota_stop(&target.profile).is_some() {
                MemberState::Stopped
            } else if self.capacity.has_room(&target.profile) {
                MemberState::Open
            } else {
                MemberState::Full
            };
            let candidate = super::initial_selection::stage_candidate(
                &binding.models,
                members,
                position,
                state,
            );
            if let Some(decided) = scan.feed(candidate) {
                result = Some(decided);
                break;
            }
        }
        let pin = |position: usize| {
            routing::pin(
                &mut self
                    .affinity
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                &invocation.run_id,
                &choice.chain,
                position,
            );
            self.report_unverified_routes(&members[position].target, invocation);
        };
        match result.unwrap_or_else(|| scan.finish()) {
            ScanResult::Take(position) | ScanResult::WaitOn(position) => {
                pin(position);
                Ok(())
            }
            ScanResult::NoChoice => {
                let detail = match self.route_failure(&members[first].target) {
                    Some(RouteFailure::Unlisted(reason) | RouteFailure::Unavailable(reason)) => {
                        reason
                    }
                    None => "no member is available".to_owned(),
                };
                Err(self.provider_unavailable(
                    &members[first].target.profile,
                    format!("final-review candidates exhausted: {detail}"),
                    invocation,
                ))
            }
        }
    }

    /// Whether the profile of `route` lists models and its model is not among them.
    pub(super) fn is_unlisted(&self, route: &routing::ResolvedRoute) -> bool {
        self.providers.get(&route.profile).is_some_and(|provider| {
            !provider.profile.models.is_empty()
                && !provider.profile.models.contains(&route.model_id)
        })
    }

    pub(super) fn route_failure(&self, route: &routing::ResolvedRoute) -> Option<RouteFailure> {
        let base = route.model_id.as_str();
        if self.is_unlisted(route) {
            return Some(RouteFailure::Unlisted(format!(
                "model `{}` is not listed for profile `{}`",
                route.model_id, route.profile
            )));
        }
        let provider_type = self
            .provider_configs
            .get(&route.profile)
            .map(|config| &config.provider_type);
        let failure = verification_failure_text(
            provider_type,
            self.verification
                .get()
                .and_then(|results| results.get(&route.profile)),
            Some(base),
        )?;
        Some(RouteFailure::Unavailable(
            if is_api_key_backend(provider_type) {
                super::reason_display::bounded_detail(
                    &[("profile", &route.profile), ("model", &route.model_id)],
                    &failure,
                    self.providers
                        .get(&route.profile)
                        .map_or("", |provider| provider.auth.api_key.as_str()),
                    ROUTE_DETAIL_LIMIT,
                )
            } else {
                format!(
                    "profile={} model={}: {failure}",
                    route.profile, route.model_id
                )
            },
        ))
    }

    /// Resolve one preflight binding using the same router and chat-chain checks
    /// as admission. A scratch affinity keeps this read-only with respect to any
    /// already-running session. Every fallback must resolve, not just the head.
    pub fn preflight_chain(
        &self,
        key: &str,
        entries: &[config::ChainEntryConfig],
    ) -> Result<Vec<routing::ResolvedRoute>, crate::RuntimeError> {
        let error = |error| crate::RuntimeError::Model {
            reason: format!("preflight binding `{key}`: {error}"),
        };
        let chain = self.router.chain(key, entries).map_err(error)?;
        self.ensure_chat_chain(&chain)?;
        self.router
            .resolve_chain(
                &mut routing::SessionAffinity::default(),
                "preflight",
                &chain,
            )
            .map_err(error)?;
        Ok(chain
            .members()
            .iter()
            .map(|member| member.target.clone())
            .collect())
    }

    /// Why a new run on `profile` could not be served now, from what its client already
    /// knows: it is not set up, or it is a stand-in for one that could not be built. The
    /// profile's own choice for new runs decides. `None` when it can, or when the profile
    /// is unknown. Reads no credential, starts nothing and sends nothing.
    pub fn new_run_local_problem(&self, profile: &str) -> Option<String> {
        let provider = self.providers.get(profile)?;
        let backend = provider.profile.new_run_backend;
        Self::local_problem(profile, backend, provider.client_for(backend))
            .map(|problem| self.scrub(profile, &Self::local_reason(&problem)))
    }

    /// Evaluation gate: every route must be listed and advertised by a fetched
    /// catalog. This sends no inference requests.
    pub async fn preflight_routes(
        &self,
        routes: &[routing::ResolvedRoute],
    ) -> Result<(), crate::RuntimeError> {
        self.verify_candidates().await;
        for route in routes {
            if let Some(RouteFailure::Unlisted(reason) | RouteFailure::Unavailable(reason)) =
                self.route_failure(route)
            {
                return Err(crate::RuntimeError::Model {
                    reason: self.scrub(&route.profile, &reason),
                });
            }
        }
        Ok(())
    }

    /// Warns once per composition about configured routes that fallback will pass over.
    fn report_unverified_routes(
        &self,
        selected: &routing::ResolvedRoute,
        invocation: &crate::AgentInvocationContext,
    ) {
        let failures: BTreeSet<String> = self
            .admission_routes
            .iter()
            .filter(|route| *route != selected)
            .filter_map(|route| match self.route_failure(route)? {
                RouteFailure::Unlisted(detail) | RouteFailure::Unavailable(detail) => {
                    Some(self.scrub(&route.profile, &detail))
                }
            })
            .collect();
        if failures.is_empty()
            || self
                .unverified_reported
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let detail = failures.into_iter().collect::<Vec<_>>().join("; ");
        self.emit_unavailable(
            event_bus::DiagnosticSeverity::Warning,
            detail.chars().take(500).collect(),
            invocation,
        );
    }

    pub(super) fn provider_unavailable(
        &self,
        profile: &str,
        detail: String,
        invocation: &crate::AgentInvocationContext,
    ) -> crate::RuntimeError {
        let detail: String = self.scrub(profile, &detail).chars().take(500).collect();
        self.emit_unavailable(
            event_bus::DiagnosticSeverity::Error,
            detail.clone(),
            invocation,
        );
        crate::RuntimeError::Model { reason: detail }
    }

    pub(super) fn scrub(&self, profile: &str, detail: &str) -> String {
        match self.providers.get(profile) {
            Some(provider) if !provider.auth.api_key.is_empty() => {
                detail.replace(&provider.auth.api_key, "***")
            }
            Some(_) | None => detail.to_owned(),
        }
    }

    pub(super) fn emit_unavailable(
        &self,
        severity: event_bus::DiagnosticSeverity,
        detail: String,
        invocation: &crate::AgentInvocationContext,
    ) {
        if let Some(bus) = &self.event_bus {
            bus.emit(event_bus::Event::new(event_bus::DiagnosticEvent {
                source: "runtime::compose".into(),
                severity,
                code: event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE.into(),
                detail,
                run_id: Some(invocation.run_id.clone()),
                thread_id: None,
                call_id: None,
            }));
        }
    }
}

/// What an admission's route failure keeps of its text: with the `final-review candidates
/// exhausted: ` prefix `provider_unavailable` puts before it (35 characters), the whole stays
/// within the 500 characters it keeps.
const ROUTE_DETAIL_LIMIT: usize = 465;

/// Whether the profile is a Claude API-key backend (`ProviderTypeConfig::Anthropic`): the only
/// one whose verification failures say how to recover and keep their reason when the names
/// around it are long. The Claude Agent SDK and every other provider keep their text as it was.
fn is_api_key_backend(provider_type: Option<&config::ProviderTypeConfig>) -> bool {
    provider_type == Some(&config::ProviderTypeConfig::Anthropic)
}

/// Why a route's model cannot be used according to its profile's verification `result`, or
/// `None` when the model is advertised. `model` is `None` when only the profile's own outcome
/// is asked about (a profile that did not verify).
pub(super) fn verification_failure_text(
    provider_type: Option<&config::ProviderTypeConfig>,
    result: Option<&Result<Vec<String>, ProviderError>>,
    model: Option<&str>,
) -> Option<String> {
    let api_key = is_api_key_backend(provider_type);
    Some(match result {
        Some(Ok(models)) if model.is_some_and(|model| models.iter().any(|m| m == model)) => {
            return None;
        }
        Some(Ok(_)) if model.is_some() => {
            if api_key {
                "model is not advertised by provider (absent from its fetched model list); check the model id, then reload".to_owned()
            } else {
                "model is not advertised by provider".to_owned()
            }
        }
        Some(Err(error)) => {
            if api_key {
                format!(
                    "model list could not be fetched ({error}); kept until the next reload: reload to verify again"
                )
            } else {
                error.to_string()
            }
        }
        _ => {
            if api_key {
                "profile was not verified; reload to verify again".to_owned()
            } else {
                "profile was not verified".to_owned()
            }
        }
    })
}
