//! Registry-backed approval gate. Bus messages are notifications only.
use event_bus::EventBus;
use std::{sync::Arc, time::Duration};
mod registry;
pub use registry::*;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalOutcome {
    Approved,
    Denied,
    TimedOut,
    Cancelled,
    Shutdown(ApprovalShutdown),
}

/// Keeps the existing construction API; every gate on a core bus shares authority.
pub struct ApprovalGate {
    event_bus: Arc<EventBus>,
    timeout: Duration,
}
impl ApprovalGate {
    pub const fn new(event_bus: Arc<EventBus>, timeout: Duration) -> Self {
        Self { event_bus, timeout }
    }
    pub fn registry(&self) -> Arc<ApprovalRegistry> {
        ApprovalRegistry::for_bus(&self.event_bus)
    }
    pub async fn request_for(&self, request: ApprovalRequest<'_>) -> ApprovalOutcome {
        match self.registry().register(request, self.timeout) {
            Ok(pending) => pending.wait().await,
            Err(shutdown) => ApprovalOutcome::Shutdown(shutdown),
        }
    }
}
