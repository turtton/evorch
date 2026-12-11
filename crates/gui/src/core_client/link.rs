//! What the connection code asks of a connection to a core.
//!
//! [`CoreLink`] is the three requests the window makes, and the core's own account of itself
//! that the requests are bounded by. The desktop's link is the [`WorkbenchClient`], which a
//! helper reaches through [`CoreLink`] unchanged; a browser's link (the HTTP and SSE adapter,
//! `web::HttpLink`) is a second implementation. A helper that takes `&impl CoreLink` therefore
//! runs on both. What a subscription offers the shared code is [`CoreSubscription`]: the cut it
//! started from, the next event, and why it ended.
//!
//! A future a link returns is [`MaybeSend`]: on the desktop it must be `Send`, because the
//! connection actor runs on a multi-threaded runtime, and in a browser it need not be, because
//! the page is single-threaded.

use std::future::Future;

use workbench_client::{ClientError, Subscription, SubscriptionEnd, WorkbenchClient};
use workbench_protocol::{
    commands::{Command, CommandReply},
    events::{EventEnvelope, Subscribe, SubscriptionStarted},
    handshake::ServerHello,
    queries::{Query, QueryReply},
};

/// `Send` where threads exist, nothing where they do not.
#[cfg(not(target_arch = "wasm32"))]
pub trait MaybeSend: Send {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send + ?Sized> MaybeSend for T {}

/// `Send` where threads exist, nothing where they do not.
#[cfg(target_arch = "wasm32")]
pub trait MaybeSend {}
#[cfg(target_arch = "wasm32")]
impl<T: ?Sized> MaybeSend for T {}

/// `Sync` where threads exist, nothing where they do not: a helper holds `&impl CoreLink`
/// across an await, which a future that must be `Send` can only do for a `Sync` link.
#[cfg(not(target_arch = "wasm32"))]
pub trait MaybeSync: Sync {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Sync + ?Sized> MaybeSync for T {}

/// `Sync` where threads exist, nothing where they do not.
#[cfg(target_arch = "wasm32")]
pub trait MaybeSync {}
#[cfg(target_arch = "wasm32")]
impl<T: ?Sized> MaybeSync for T {}

/// A connection to a core that has accepted the handshake.
///
/// The requests keep the [`WorkbenchClient`]'s contract: once a request future has been polled
/// the request is queued and is sent even if the future is dropped, and a command whose reply is
/// lost is reported as unknown and never sent again by the link.
pub trait CoreLink: MaybeSync {
    /// The event stream of a subscription this link opened.
    type Subscription: CoreSubscription;

    /// Send a command and wait for the core's answer.
    fn command(
        &self,
        command: Command,
    ) -> impl Future<Output = Result<CommandReply, ClientError>> + MaybeSend;

    /// Send a read-only query and wait for the answer.
    fn query(
        &self,
        query: Query,
    ) -> impl Future<Output = Result<QueryReply, ClientError>> + MaybeSend;

    /// Start an event subscription.
    fn subscribe(
        &self,
        subscribe: Subscribe,
    ) -> impl Future<Output = Result<Self::Subscription, ClientError>> + MaybeSend;

    /// What the core said about itself when it accepted this connection: the limits the
    /// requests are bounded by and the capabilities it offers.
    fn server_hello(&self) -> &ServerHello;
}

/// A live stream of events, in cursor order and without duplicates, that starts from a snapshot.
pub trait CoreSubscription: MaybeSend {
    /// The core's answer to the subscribe request, including the snapshot.
    fn started(&self) -> &SubscriptionStarted;

    /// The next event, or `None` once the subscription is over. Cancel-safe: an event is taken
    /// only when it is returned, so a dropped future loses nothing.
    fn next(&mut self) -> impl Future<Output = Option<EventEnvelope>> + MaybeSend;

    /// Why the subscription ended; `None` while it is live.
    fn end(&self) -> Option<SubscriptionEnd>;
}

impl CoreSubscription for Subscription {
    fn started(&self) -> &SubscriptionStarted {
        Subscription::started(self)
    }

    fn next(&mut self) -> impl Future<Output = Option<EventEnvelope>> + MaybeSend {
        Subscription::next(self)
    }

    fn end(&self) -> Option<SubscriptionEnd> {
        Subscription::end(self)
    }
}

impl CoreLink for WorkbenchClient {
    type Subscription = Subscription;

    fn command(
        &self,
        command: Command,
    ) -> impl Future<Output = Result<CommandReply, ClientError>> + MaybeSend {
        WorkbenchClient::command(self, command)
    }

    fn query(
        &self,
        query: Query,
    ) -> impl Future<Output = Result<QueryReply, ClientError>> + MaybeSend {
        WorkbenchClient::query(self, query)
    }

    fn subscribe(
        &self,
        subscribe: Subscribe,
    ) -> impl Future<Output = Result<Subscription, ClientError>> + MaybeSend {
        WorkbenchClient::subscribe(self, subscribe)
    }

    fn server_hello(&self) -> &ServerHello {
        WorkbenchClient::server_hello(self)
    }
}
