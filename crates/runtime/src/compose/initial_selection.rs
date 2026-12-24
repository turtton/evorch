//! The first selection of a new run when providers have request limits or quota stop rules.
//!
//! The resolver's own choice is tried first: if its profile is not stopped and has a free
//! slot, nothing differs from a model without limits (validation and attribute refusals are
//! still found, and answered with the diagnostics and fallbacks they always had, when the
//! request is prepared). Otherwise the members of the chain are scanned in the chain's own
//! order, each judged for eligibility first, then for a quota stop, then for a free slot, and
//! [`StageScan`](super::stage_scan::StageScan) decides what each stage does when none of its
//! members can take the run: by default it waits on the first eligible full member and stays
//! there (a slot freeing elsewhere later does not move it, and crowding alone never sends it
//! on to the next routing pool), and a stage set to move on hands the run to the next one.
//! A member stopped by its quota rule is waited on like a full one, but for the stop to lift:
//! the run is pinned to it and holds its first request back in its own loop
//! (`AgentModel::initial_quota_hold`), never inside a request.
use super::stage_scan::{Candidate, MemberState, ScanResult, StageScan};
use super::*;

/// What the first selection of a run decided.
#[doc(hidden)]
pub struct InitialProviderSelection {
    /// The slot taken with the choice, for the run's first request. `None` when the run
    /// has to wait for its slot at the send.
    pub reservation: Option<ProviderReservation>,
}

/// The candidate the stage scan is fed for the member at `position` of a chain whose entries
/// are `models`: a stage moves on only when it is set to and is not the last one.
pub(super) fn stage_candidate(
    models: &[config::ChainEntryConfig],
    members: &[routing::ChainMember],
    position: usize,
    state: MemberState,
) -> Candidate {
    let member = &members[position];
    let move_on = member.entry + 1 < models.len()
        && models[member.entry].when_unavailable == config::ChainWhenUnavailable::NextPool;
    Candidate {
        position,
        entry: member.entry,
        move_on,
        state,
    }
}

impl RoutedModel {
    /// The hold on a new run's first request while the member it is pinned to is stopped by its
    /// quota rule. Only a run with no explicit selection is held, whatever its basis: a new
    /// run and a new final-review run are pinned by their first selection, and nothing else
    /// pins a run before its first request.
    pub(super) fn initial_quota_hold(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Option<provider_capacity::QuotaHold> {
        if invocation.model_preference.is_some()
            || invocation.purpose != event_bus::RequestPurpose::Agent
        {
            return None;
        }
        let pin = self.initial_pin(invocation, role)?;
        if !self.pin_in_chain(invocation, role, &pin) {
            return None;
        }
        self.capacity.quota_hold(&pin.profile)
    }

    /// The member the run was pinned to by its first selection.
    fn initial_pin(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Option<routing::RoutePin> {
        let key = chain_key(role, invocation.category.as_deref());
        self.affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pinned(&invocation.run_id, &key)
            .cloned()
    }

    /// Whether the member `pin` names is still in the chain the run is judged on by this
    /// configuration. A reload can take it out.
    fn pin_in_chain(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        pin: &routing::RoutePin,
    ) -> bool {
        let Ok(binding) = self.binding_for_invocation(
            role,
            invocation.category.as_deref(),
            invocation.review_basis.as_ref(),
        ) else {
            return false;
        };
        let key = pin.member_key();
        [&self.router, &self.tool_router].into_iter().any(|router| {
            router
                .chain(
                    chain_key(role, invocation.category.as_deref()),
                    &binding.models,
                )
                .is_ok_and(|chain| chain.position_of(&key).is_some())
        })
    }

    /// The error of a run that waited for its pinned member and finds the member gone from the
    /// chain by a reload: it ends with the reason rather than wait for a profile it no longer
    /// uses, or send to a member nothing chose for it. `None` while the pin is still in the chain.
    pub(super) fn initial_pin_refusal(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Option<RuntimeError> {
        if invocation.model_preference.is_some()
            || invocation.purpose != event_bus::RequestPurpose::Agent
        {
            return None;
        }
        let pin = self.initial_pin(invocation, role)?;
        if self.pin_in_chain(invocation, role, &pin) {
            return None;
        }
        let detail = format!(
            "new run not sent: profile \"{}\", which it waited for, is no longer in its route \
             after the models were reloaded; start it again",
            pin.profile
        );
        Some(self.provider_unavailable(&pin.profile, detail, invocation))
    }

    /// The error of a first request that finds its member stopped again after the wait ended.
    /// It is the one a run that is refused at once ends with: reported as unavailable.
    pub(super) fn initial_quota_refusal(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
    ) -> Option<RuntimeError> {
        let hold = self.initial_quota_hold(invocation, role)?;
        let detail = format!(
            "new run not sent: profile \"{}\" is stopped by its quota rule again ({}) after it \
             was released; start it again when the quota recovers",
            hold.profile(),
            hold.reason()
        );
        Some(self.provider_unavailable(hold.profile(), detail, invocation))
    }

    /// Chooses the member of a new run's first request and pins the run to it.
    ///
    /// Only a new, unsent run with no explicit selection and no final-review basis chooses
    /// here, once. Everything else keeps the choice the existing logic made. A run whose
    /// admission held back the validation error of a stopped head (see
    /// [`Self::admit_candidates`]) that does not end up pinned to another member ends with
    /// that error and sends nothing.
    pub(super) async fn initial_provider_selection(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        requires_tools: bool,
    ) -> Result<Option<InitialProviderSelection>, RuntimeError> {
        if invocation.model_preference.is_some()
            || invocation.review_basis.is_some()
            || invocation.purpose != event_bus::RequestPurpose::Agent
        {
            return Ok(None);
        }
        let held = self.take_held_admission(&invocation.run_id);
        match self
            .select_initial_member(invocation, role, requires_tools, held.is_some())
            .await?
        {
            Some(selection) => Ok(Some(selection)),
            None => match held {
                Some(held) => Err(self.held_admission_error(held, invocation)),
                None => Ok(None),
            },
        }
    }

    async fn select_initial_member(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        requires_tools: bool,
        head_held: bool,
    ) -> Result<Option<InitialProviderSelection>, RuntimeError> {
        if !self.capacity.selects_initial_member() {
            return Ok(None);
        }
        let key = chain_key(role, invocation.category.as_deref());
        let mut scratch = {
            let affinity = self
                .affinity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if affinity.pinned(&invocation.run_id, &key).is_some() {
                return Ok(None);
            }
            affinity.clone()
        };
        if self
            .checkpoint_inputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&invocation.run_id)
        {
            return Ok(None);
        }
        let router = self.existing_run_router(&invocation.run_id, requires_tools);
        // A resolution error is reported by the request that meets it, as it always was.
        let Ok((binding, ChainChoice { chain, position })) =
            self.resolve_binding_in(&mut scratch, invocation, role, &router)
        else {
            return Ok(None);
        };
        let first = position;
        let members = chain.members();
        let head = &members[first].target.profile;
        // A head that cannot serve here is never the run's choice, whatever its slot or quota
        // says: judged once, and it also decides whether the run is told it was passed by.
        let head_problem = self.local_unavailable(head, invocation);
        if !head_held
            && head_problem.is_none()
            && self.capacity.quota_stop(head).is_none()
            && let Some(slot) = self.capacity.try_acquire(head)
        {
            self.pin_initial(invocation, &chain, first);
            return Ok(Some(InitialProviderSelection {
                reservation: Some(ProviderReservation::new(slot)),
            }));
        }
        self.verify_candidates().await;
        let mut scan = StageScan::new();
        let mut taken = None;
        let mut result = None;
        for position in std::iter::once(first).chain(chain.scan_order(first)) {
            let (state, slot) = self
                .initial_member_state(
                    invocation,
                    &router,
                    &members[position].target,
                    position != first,
                    (position == first).then_some(head_problem.is_some()),
                )
                .await;
            let candidate = stage_candidate(&binding.models, members, position, state);
            if let Some(decided) = scan.feed(candidate) {
                taken = slot;
                result = Some(decided);
                break;
            }
        }
        match result.unwrap_or_else(|| scan.finish()) {
            ScanResult::Take(at) => {
                self.pin_initial(invocation, &chain, at);
                self.report_head_passed_by(invocation, &chain, first, at, head_problem.as_ref());
                Ok(Some(InitialProviderSelection {
                    reservation: taken.map(ProviderReservation::new),
                }))
            }
            ScanResult::WaitOn(at) => {
                self.pin_initial(invocation, &chain, at);
                self.report_head_passed_by(invocation, &chain, first, at, head_problem.as_ref());
                Ok(Some(InitialProviderSelection { reservation: None }))
            }
            ScanResult::NoChoice => Ok(None),
        }
    }

    /// Tells the run's reader that its head was passed by before anything was sent to it: the
    /// fallback, a warning and the log line, once. Only when the head cannot serve here and the
    /// run was placed on another member (`at`).
    fn report_head_passed_by(
        &self,
        invocation: &AgentInvocationContext,
        chain: &routing::Chain,
        first: usize,
        at: usize,
        problem: Option<&RuntimeError>,
    ) {
        let Some(problem) = problem.filter(|_| at != first) else {
            return;
        };
        let from = &chain.member(first).target;
        let reason: String = self
            .scrub(&from.profile, &Self::local_reason(problem))
            .chars()
            .take(500)
            .collect();
        tracing::warn!(run_id = %invocation.run_id, profile = %from.profile,
            model = %from.model_id, reason = %reason,
            "role-chain head cannot serve here and was passed by before sending");
        self.emit_fallback_triggered(
            from,
            chain.member(at),
            routing::FailureKind::Other,
            Some(reason.clone()),
            invocation,
            None,
        );
        let detail: String = format!(
            "profile={} model={}{}: {reason}",
            from.profile,
            from.model_id,
            attributes_label(from.attributes)
                .map_or_else(String::new, |label| format!(" attributes={label}"))
        )
        .chars()
        .take(500)
        .collect();
        self.emit_unavailable(event_bus::DiagnosticSeverity::Warning, detail, invocation);
    }

    /// How the member `target` stands for a first request, and the slot taken when it is open.
    /// A member after the first must also be available to the router; the first is the
    /// resolver's own choice and already is. `known_local` is the judgement of whether the member
    /// cannot serve here when the caller already made it.
    async fn initial_member_state(
        &self,
        invocation: &AgentInvocationContext,
        router: &routing::Router,
        target: &routing::ResolvedRoute,
        check_router: bool,
        known_local: Option<bool>,
    ) -> (MemberState, Option<provider_capacity::CapacityGuard>) {
        if check_router && !router.is_member_available(target) {
            return (MemberState::Ineligible, None);
        }
        // A member that cannot serve here (not set up, or a stand-in for a client that could not
        // be built) is skipped like an unverified one, in any position: it must not be waited on
        // or take a slot.
        let local = known_local.unwrap_or_else(|| {
            self.local_unavailable(&target.profile, invocation)
                .is_some()
        });
        if local {
            return (MemberState::Ineligible, None);
        }
        if !self.eligible_for_initial_selection(target).await {
            return (MemberState::Ineligible, None);
        }
        if self.capacity.quota_stop(&target.profile).is_some() {
            return (MemberState::Stopped, None);
        }
        match self.capacity.try_acquire(&target.profile) {
            Some(slot) => (MemberState::Open, Some(slot)),
            None => (MemberState::Full, None),
        }
    }

    fn pin_initial(&self, invocation: &AgentInvocationContext, chain: &routing::Chain, at: usize) {
        routing::pin(
            &mut self
                .affinity
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            &invocation.run_id,
            chain,
            at,
        );
    }

    /// Whether `target` could serve a first request: it is listed and verified, and the
    /// catalog does not rule out its speed and Daybreak. These are the checks the request
    /// itself makes before it sends.
    async fn eligible_for_initial_selection(&self, target: &routing::ResolvedRoute) -> bool {
        if self.route_failure(target).is_some() {
            return false;
        }
        let Some(provider) = self.providers.get(&target.profile) else {
            return false;
        };
        matches!(
            self.attribute_refusal(
                provider,
                target,
                replay_service_tier(target.attributes.speed)
            )
            .await,
            Ok(None)
        )
    }
}
