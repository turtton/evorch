//! What the browser's link needs of the page: three calls to the Web adapter and the event
//! stream one of them opens.
//!
//! This is the whole of the platform in the connection code. The `fetch` and `EventSource` of a
//! real page implement it (`browser`); the tests implement it with a core that is a table.

use std::future::Future;

use crate::core_client::link::{MaybeSend, MaybeSync};

/// What the adapter answered with, before anything is made of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    pub body: Vec<u8>,
}

/// The request did not get an answer at all (the network, a proxy that hung up, a page that is
/// going away). Whether the core saw the request is not known.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("network error: {0}")]
pub struct NetworkError(pub String);

/// One message of an event stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseItem {
    /// A named message (`subscription_started`, `ui_event`) and its data.
    Message { name: String, data: String },
    /// The stream failed or was closed by the other side. A source that reports this is already
    /// closed: the browser's own reconnection must not run.
    Failed,
}

/// The adapter's HTTP surface, as one tab sees it. Cloning is cheap and the clones talk to the
/// same adapter.
pub trait HttpTransport: Clone + MaybeSend + MaybeSync + 'static {
    type Events: EventSource;

    /// `POST /api/v1/request` with exactly these bytes. The request is on its way when this
    /// returns, even if the returned future is dropped.
    fn post(
        &self,
        body: Vec<u8>,
    ) -> impl Future<Output = Result<HttpReply, NetworkError>> + MaybeSend;

    /// `GET /api/v1/health`.
    fn health(&self) -> impl Future<Output = Result<HttpReply, NetworkError>> + MaybeSend;

    /// Open `GET /api/v1/events?scope=<scope>`. Never `after`, never `Last-Event-ID`: a stream
    /// always starts from a snapshot, and the page reconnects by opening another one.
    fn open_events(&self, scope: &str) -> Self::Events;
}

/// An open event stream. Dropping it closes the connection and detaches its callbacks.
pub trait EventSource: MaybeSend {
    /// The next message. Cancel-safe.
    fn next(&mut self) -> impl Future<Output = SseItem> + MaybeSend;

    /// Close the connection now, so that the browser does not reconnect on its own.
    fn close(&mut self);
}
