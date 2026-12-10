//! Negotiate structured output without changing the selected provider or prompt.
use std::sync::Arc;

use event_bus::EventBus;
use providers::{ChatRequest, ChatResponse, ProviderClient, ProviderError};
use routing::ComposedProvider;

use super::provider_capacity::CapacityGuard;

/// A slot already taken for the first send, with the client it is for. That client is the
/// one the profile's capacity wrapper wraps, so the call does not take a second slot.
pub(super) type HeldSlot = (Arc<dyn ProviderClient>, CapacityGuard);

pub(super) async fn send(
    provider: &ComposedProvider,
    client: &Arc<dyn ProviderClient>,
    request: &mut ChatRequest,
    bus: Option<&EventBus>,
    held: Option<HeldSlot>,
) -> Result<ChatResponse, ProviderError> {
    if !client.supports_structured_output() {
        request.output_schema = None;
    }
    let result = send_once(provider, client, request, bus, held).await;
    if request.output_schema.is_some()
        && result
            .as_ref()
            .is_err_and(ProviderError::is_structured_output_unsupported)
    {
        // Only an explicit unsupported-format error permits a single downgrade.
        // Keep messages, generation settings, routing and cache affinity identical.
        // Never retry a successful verdict, malformed answer or unrelated failure here.
        // The first send's slot is already back, so the resend takes its own.
        tracing::info!("structured output unsupported; retrying with prompt-only output");
        request.output_schema = None;
        return send_once(provider, client, request, bus, None).await;
    }
    result
}

async fn send_once(
    provider: &ComposedProvider,
    client: &Arc<dyn ProviderClient>,
    request: &ChatRequest,
    bus: Option<&EventBus>,
    held: Option<HeldSlot>,
) -> Result<ChatResponse, ProviderError> {
    let (client, _slot) = match held {
        Some((client, slot)) => (client, Some(slot)),
        None => (Arc::clone(client), None),
    };
    match bus {
        Some(bus) => client.send_streaming(&provider.auth, request, bus).await,
        None => client.send(&provider.auth, request).await,
    }
}
