//! Which subscription backend a run uses on a profile (ADR 0048 stage 3).
//!
//! A new, empty run fixes its backend when it is admitted, before anything is sent, and the choice
//! is saved with the run's other pins. A run is never moved to the other backend afterwards: the
//! configuration only decides for runs that have no saved choice. One place decides, so that
//! the SDK's boundary judgements, idle compaction, quota and the cache gate's exception all see
//! the same value.

use std::sync::Arc;

use config::SubscriptionBackend;
use event_bus::RequestPurpose;
use providers::ProviderClient;
use routing::{ComposedProvider, SessionAffinity};

use super::{RoutedModel, RuntimeError};
use crate::RoutePinRecord;

/// The `chain` of a [`RoutePinRecord`] that carries a run's backend choice instead of a chain pin:
/// its `profile` is the subscription profile and its `model` the backend's word
/// ([`SubscriptionBackend::as_str`]). No role or category can have this key, so the record travels
/// with the run's other pins through every place a run is saved and restored.
pub(crate) const BACKEND_PIN_CHAIN: &str = "@backend";

/// The `chain` of a [`RoutePinRecord`] that carries where the SDK backend first answered in a run's
/// history: its `profile` is the subscription profile and its `position` the number of non-system
/// messages up to and including the first SDK response the run adopted. Only a successful, ordinary
/// agent response on the SDK sets it; a planned send, a failed attempt or a side request never does.
/// It is host metadata of the run's snapshot, never part of a model input.
pub(crate) const FIRST_SDK_END_PIN_CHAIN: &str = "@first-sdk-end";

/// Whether `pin` is host metadata of the subscription backend rather than a chain pin.
pub(crate) fn is_backend_metadata(pin: &RoutePinRecord) -> bool {
    pin.chain == BACKEND_PIN_CHAIN || pin.chain == FIRST_SDK_END_PIN_CHAIN
}

/// Requests that belong to no run: a title or a routing question is asked under a synthetic run ID
/// that is never admitted, so it takes the profile's choice for new runs.
fn belongs_to_no_run(purpose: RequestPurpose) -> bool {
    matches!(
        purpose,
        RequestPurpose::Title
            | RequestPurpose::Routing
            | RequestPurpose::UserSimulation
            | RequestPurpose::Judging
    )
}

impl RoutedModel {
    /// Fixes the backend a new, empty run uses on every subscription profile, from the
    /// configuration as it is now. Nothing is changed for a profile the run already has a choice on.
    pub(super) fn pin_new_run_backends(&self, run_id: &str) {
        let mut affinity = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (name, provider) in &self.providers {
            if let Some(backend) = provider.profile.new_run_backend {
                affinity.pin_backend(run_id, name, backend);
            }
        }
    }

    /// The backend `run_id` uses on `provider`'s profile, `None` for a profile that is not a
    /// subscription. A choice saved with the run wins over the configuration. A run without one
    /// predates the choice: a saved SDK session record means it is an SDK run, no record means the
    /// profile's explicit choice or, with none, the native client it always used. A record that
    /// cannot be looked at is an error for this run alone and never stands for "no record".
    pub(super) fn effective_backend(
        &self,
        run_id: &str,
        purpose: RequestPurpose,
        provider: &ComposedProvider,
    ) -> Result<Option<SubscriptionBackend>, RuntimeError> {
        let mut affinity = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::backend_in(&mut affinity, run_id, purpose, provider)
    }

    /// [`Self::effective_backend`] on the given affinity, which it pins into: the real one for a
    /// request, a scratch copy for a read that must not change what the run's requests do later.
    pub(super) fn backend_in(
        affinity: &mut SessionAffinity,
        run_id: &str,
        purpose: RequestPurpose,
        provider: &ComposedProvider,
    ) -> Result<Option<SubscriptionBackend>, RuntimeError> {
        let profile = &provider.profile;
        let Some(new_run) = profile.new_run_backend else {
            return Ok(None);
        };
        if let Some(saved) = affinity.backend(run_id, &profile.name) {
            return Ok(Some(saved));
        }
        if belongs_to_no_run(purpose) {
            return Ok(Some(new_run));
        }
        use providers::provider::claude_agent_sdk::{SessionRecord, session_record_of};
        let chosen = match session_record_of(run_id) {
            // The record is the run's own session on this profile; another profile's record says
            // nothing about this one.
            Ok(SessionRecord::Live) => SubscriptionBackend::AgentSdk,
            Ok(SessionRecord::Profile(bound)) if bound == profile.name => {
                SubscriptionBackend::AgentSdk
            }
            Ok(SessionRecord::Absent | SessionRecord::Profile(_)) if profile.backend_explicit => {
                new_run
            }
            Ok(SessionRecord::Absent | SessionRecord::Profile(_)) => SubscriptionBackend::Native,
            Err(error) => {
                return Err(RuntimeError::Model {
                    reason: format!(
                        "profile={}: the run's Claude Agent SDK session record could not be looked at ({}), so its backend is not known; resolve the record's directory and continue the run",
                        profile.name,
                        error.kind()
                    ),
                });
            }
        };
        Ok(Some(affinity.pin_backend(run_id, &profile.name, chosen)))
    }

    /// The client `run_id` uses on `provider`, with the backend it uses.
    pub(super) fn run_client<'p>(
        &self,
        run_id: &str,
        purpose: RequestPurpose,
        provider: &'p ComposedProvider,
    ) -> Result<(Option<SubscriptionBackend>, &'p Arc<dyn ProviderClient>), RuntimeError> {
        let backend = self.effective_backend(run_id, purpose, provider)?;
        Ok((backend, provider.client_for(backend)))
    }

    /// The backend choices saved for `run_id`, and where the SDK first answered in its history, as
    /// records among its route pins.
    pub(super) fn backend_pin_records(&self, run_id: &str) -> Vec<RoutePinRecord> {
        if self
            .saves_without_backend_metadata
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Vec::new();
        }
        let affinity = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let choices = affinity
            .backends(run_id)
            .into_iter()
            .map(|(profile, backend)| RoutePinRecord {
                chain: BACKEND_PIN_CHAIN.to_owned(),
                position: 0,
                profile,
                model: backend.as_str().to_owned(),
                attributes: config::ModelAttributes::default(),
            });
        let ends = affinity
            .first_sdk_ends(run_id)
            .into_iter()
            .map(|(profile, end)| RoutePinRecord {
                chain: FIRST_SDK_END_PIN_CHAIN.to_owned(),
                position: end,
                profile,
                model: String::new(),
                attributes: config::ModelAttributes::default(),
            });
        choices.chain(ends).collect()
    }

    /// From now on this model hands out no backend metadata among the pins a run saves, as a build
    /// before the backend choice did: the choices themselves still decide in memory. Only for tests
    /// that must write the records of such a build with the real writer.
    #[doc(hidden)]
    pub fn save_pins_without_backend_metadata_for_tests(&self) {
        self.saves_without_backend_metadata
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Notes which profile's SDK backend answered the ordinary agent request of `run_id` that
    /// just succeeded (`None` when another backend did), for its loop to take with the response.
    pub(super) fn set_sdk_answer(&self, run_id: &str, profile: Option<&str>) {
        let mut answers = self
            .sdk_answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match profile {
            Some(profile) => answers.insert(run_id.to_owned(), profile.to_owned()),
            None => answers.remove(run_id),
        };
    }

    /// The profile whose SDK backend answered the run's last request, taken once.
    pub(super) fn take_sdk_answer(&self, run_id: &str) -> Option<String> {
        self.sdk_answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(run_id)
    }

    /// Restores the backend choices among `pins` into `affinity`. A saved choice never replaces
    /// one the run already holds there.
    pub(super) fn restore_backend_pins_into(
        affinity: &mut SessionAffinity,
        run_id: &str,
        pins: &[RoutePinRecord],
    ) {
        for pin in pins {
            if pin.chain == BACKEND_PIN_CHAIN {
                if let Some(backend) = SubscriptionBackend::parse(&pin.model) {
                    affinity.pin_backend(run_id, &pin.profile, backend);
                }
            } else if pin.chain == FIRST_SDK_END_PIN_CHAIN {
                affinity.record_first_sdk_end(run_id, &pin.profile, pin.position);
            }
        }
    }
}

impl RoutedModel {
    /// Restores `pins` (the backend choices and the chain pins of a saved run) into `affinity`.
    pub(super) fn restore_pins_into(
        affinity: &mut SessionAffinity,
        run_id: &str,
        pins: &[RoutePinRecord],
    ) {
        Self::restore_backend_pins_into(affinity, run_id, pins);
        for pin in pins.iter().filter(|pin| !is_backend_metadata(pin)) {
            affinity.pin(
                run_id,
                &super::normalize_chain_key(&pin.chain),
                routing::RoutePin {
                    position: pin.position,
                    profile: pin.profile.clone(),
                    model: pin.model.clone(),
                    attributes: pin.attributes,
                },
            );
        }
    }

    /// Whether the request `invocation` would carry, were the saved run continued with it, is
    /// served by the SDK backend. It resolves the target as the real send does (the explicit
    /// model selection, else the member of the run's chain, from the pins the run saved), then
    /// takes that profile's backend from the run's saved choice. All of it happens on a scratch
    /// affinity that holds only `pins` under the invocation's run ID: nothing is pinned, no run
    /// is registered, and the model's own state is read for the configuration only.
    pub(super) fn continuation_uses_sdk(
        &self,
        invocation: &crate::AgentInvocationContext,
        role: crate::Role,
        pins: &[RoutePinRecord],
    ) -> Result<bool, RuntimeError> {
        let mut scratch = SessionAffinity::default();
        Self::restore_pins_into(&mut scratch, &invocation.run_id, pins);
        let router = self.existing_run_router(&invocation.run_id, true);
        let resolved = self.resolve_invocation_in(invocation, role, &router, &mut scratch)?;
        let provider =
            self.providers
                .get(&resolved.route.profile)
                .ok_or_else(|| RuntimeError::Model {
                    reason: "resolved provider profile is unavailable".to_string(),
                })?;
        let backend = Self::backend_in(
            &mut scratch,
            &invocation.run_id,
            invocation.purpose,
            provider,
        )?;
        Ok(backend == Some(SubscriptionBackend::AgentSdk))
    }
}

/// Whether the history of a saved run holds an answer of the SDK backend: the saved record of
/// where it first answered. It says where the conversation was, never where it goes next, and a
/// run saved without it is not judged.
pub(crate) fn answered_on_sdk(pins: &[RoutePinRecord]) -> bool {
    pins.iter().any(|pin| pin.chain == FIRST_SDK_END_PIN_CHAIN)
}

/// The subscription profile whose SDK backend answered in the history of the saved run `run_id`
/// up to `context_len` non-system messages, `None` when no SDK response is in it.
///
/// A run saved with its backend choices says it itself: the SDK is in the history when its first
/// response ended at or before `context_len` (the choice alone proves nothing, since every
/// subscription profile is pinned when a run begins, and a native run keeps its SDK pins unused).
/// A run saved before the choices existed has nothing but the session record it holds: a record
/// means the SDK. A record that cannot be looked at is an error, never "no SDK".
pub(crate) fn sdk_profile_in_saved_history(
    run_id: &str,
    pins: &[RoutePinRecord],
    context_len: u64,
) -> Result<Option<String>, RuntimeError> {
    use providers::provider::claude_agent_sdk::{SessionRecord, session_record_of};
    if let Some(pin) = pins
        .iter()
        .find(|pin| pin.chain == FIRST_SDK_END_PIN_CHAIN && pin.position as u64 <= context_len)
    {
        return Ok(Some(pin.profile.clone()));
    }
    if pins.iter().any(is_backend_metadata) {
        return Ok(None);
    }
    match session_record_of(run_id) {
        Ok(SessionRecord::Absent) => Ok(None),
        Ok(SessionRecord::Live) => Ok(Some(String::new())),
        Ok(SessionRecord::Profile(profile)) => Ok(Some(profile)),
        Err(error) => Err(RuntimeError::Model {
            reason: format!(
                "the Claude Agent SDK session record of run {run_id} could not be looked at ({}), so its backend is not known; resolve the record's directory and retry",
                error.kind()
            ),
        }),
    }
}
