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
use routing::ComposedProvider;

use super::{RoutedModel, RuntimeError};
use crate::RoutePinRecord;

/// The `chain` of a [`RoutePinRecord`] that carries a run's backend choice instead of a chain pin:
/// its `profile` is the subscription profile and its `model` the backend's word
/// ([`SubscriptionBackend::as_str`]). No role or category can have this key, so the record travels
/// with the run's other pins through every place a run is saved and restored.
pub(crate) const BACKEND_PIN_CHAIN: &str = "@backend";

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
        let profile = &provider.profile;
        let Some(new_run) = profile.new_run_backend else {
            return Ok(None);
        };
        let mut affinity = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(saved) = affinity.backend(run_id, &profile.name) {
            return Ok(Some(saved));
        }
        if belongs_to_no_run(purpose) {
            return Ok(Some(new_run));
        }
        let chosen = match providers::provider::claude_agent_sdk::holds_session_record(run_id) {
            Ok(true) => SubscriptionBackend::AgentSdk,
            Ok(false) if profile.backend_explicit => new_run,
            Ok(false) => SubscriptionBackend::Native,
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

    /// The backend choices saved for `run_id`, as records among its route pins.
    pub(super) fn backend_pin_records(&self, run_id: &str) -> Vec<RoutePinRecord> {
        self.affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .backends(run_id)
            .into_iter()
            .map(|(profile, backend)| RoutePinRecord {
                chain: BACKEND_PIN_CHAIN.to_owned(),
                position: 0,
                profile,
                model: backend.as_str().to_owned(),
                attributes: config::ModelAttributes::default(),
            })
            .collect()
    }

    /// Restores the backend choices among `pins`. A saved choice never replaces one the run
    /// already holds in this model.
    pub(super) fn restore_backend_pins(&self, run_id: &str, pins: &[RoutePinRecord]) {
        let mut affinity = self
            .affinity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for pin in pins.iter().filter(|pin| pin.chain == BACKEND_PIN_CHAIN) {
            if let Some(backend) = SubscriptionBackend::parse(&pin.model) {
                affinity.pin_backend(run_id, &pin.profile, backend);
            }
        }
    }
}
