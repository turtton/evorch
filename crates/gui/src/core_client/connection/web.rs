//! The connection of a browser tab (ADR 0045, plan v3 §2.2 and §2.3).
//!
//! The Web adapter's HTTP surface (`POST /api/v1/request`, `GET /api/v1/health`, and the event
//! stream `GET /api/v1/events`) is made into a [`CoreLink`](super::super::link::CoreLink) that
//! the helpers shared with the desktop use unchanged: [`HttpLink`]. What differs from the
//! desktop is here and nowhere else:
//!
//! - `classify`: what an answer of the adapter means, and above all which commands are of
//!   unknown outcome;
//! - `gate`: the request that is fixed before it is sent, what the tab keeps of it, and the
//!   draft the person typed;
//! - `link`: the link, its event stream, and the explicit resend;
//! - `serve`: the loop that owns every attempt, and the pauses between them.
//!
//! The page itself (`fetch`, `EventSource`, `localStorage`, the page's visibility) is behind two
//! small traits so that all of this runs in the tests of the desktop; `browser` implements them.

mod classify;
pub mod gate;
pub mod link;
mod sends;
mod serve;
pub mod store;
pub mod transport;

#[cfg(target_arch = "wasm32")]
pub mod browser;
#[cfg(target_arch = "wasm32")]
pub mod entry;
#[cfg(test)]
mod tests;

pub use classify::HealthFailure;
pub use gate::{Gate, Recovered, Recovery, Sent, draft_key};
pub use link::{HttpLink, NotResent, Resend, WebCore, WebSubscription};
pub use serve::{Wake, core_changed, serve};
pub use store::{KvStore, MemoryStore};
pub use transport::{EventSource, HttpReply, HttpTransport, NetworkError, SseItem};

#[cfg(test)]
pub(in crate::core_client) fn apply_live_event_for_test(
    shared: &std::sync::Arc<std::sync::Mutex<super::super::Shared>>,
    ctx: &egui::Context,
    event: workbench_protocol::events::EventEnvelope,
) {
    serve::apply_live_event(shared, ctx, event, false);
}
