//! The first selection of a new run when providers have request limits.
//!
//! The resolver's own choice is tried first: if its profile has a free slot, nothing differs
//! from a model without limits (validation and attribute refusals are still found, and
//! answered with the diagnostics and fallbacks they always had, when the request is
//! prepared). Only when that profile is full are the following members of the chain scanned,
//! in the chain's own order, each judged for eligibility first and for a free slot second.
//! If every eligible member of the pool is full the run waits on the first eligible one and
//! stays there: a slot freeing elsewhere later does not move it, and crowding alone never
//! sends it on to the next routing pool. The scan reaches the next pool only when the pool
//! has no eligible member at all.
use super::*;

/// What the first selection of a run decided.
#[doc(hidden)]
pub struct InitialProviderSelection {
    /// The slot taken with the choice, for the run's first request. `None` when the run
    /// has to wait for its slot at the send.
    pub reservation: Option<ProviderReservation>,
}

impl RoutedModel {
    /// Chooses the member of a new run's first request and pins the run to it.
    ///
    /// Only a new, unsent run with no explicit selection and no final-review basis chooses
    /// here, once. Everything else keeps the choice the existing logic made.
    pub(super) async fn initial_provider_selection(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        requires_tools: bool,
    ) -> Result<Option<InitialProviderSelection>, RuntimeError> {
        if invocation.model_preference.is_some()
            || invocation.review_basis.is_some()
            || invocation.purpose != event_bus::RequestPurpose::Agent
            || !self.capacity.has_limits()
        {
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
        let Ok((_, ChainChoice { chain, position })) =
            self.resolve_binding_in(&mut scratch, invocation, role, &router)
        else {
            return Ok(None);
        };
        let first = position;
        let members = chain.members();
        if let Some(slot) = self.capacity.try_acquire(&members[first].target.profile) {
            self.pin_initial(invocation, &chain, first);
            return Ok(Some(InitialProviderSelection {
                reservation: Some(ProviderReservation::new(slot)),
            }));
        }
        self.verify_candidates().await;
        let mut waiting_on = None;
        let mut pool = members[first].entry;
        for position in std::iter::once(first).chain(chain.scan_order(first)) {
            // A pool that has an eligible member is the pool the run waits in: crowding alone
            // never sends it on to the next routing pool.
            if members[position].entry != pool {
                if waiting_on.is_some() {
                    break;
                }
                pool = members[position].entry;
            }
            let target = &members[position].target;
            if position != first && !router.is_member_available(target) {
                continue;
            }
            if !self.eligible_for_initial_selection(target).await {
                continue;
            }
            waiting_on.get_or_insert(position);
            if position == first {
                continue;
            }
            if let Some(slot) = self.capacity.try_acquire(&target.profile) {
                self.pin_initial(invocation, &chain, position);
                return Ok(Some(InitialProviderSelection {
                    reservation: Some(ProviderReservation::new(slot)),
                }));
            }
        }
        Ok(waiting_on.map(|position| {
            self.pin_initial(invocation, &chain, position);
            InitialProviderSelection { reservation: None }
        }))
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
