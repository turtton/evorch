//! The browser's [`CoreLink`]: the Web adapter's HTTP surface as the three requests the shared
//! connection code makes (plan v3 §2.2).
//!
//! One [`WebCore`] stands for the adapter this page talks to and lives as long as the page does:
//! it holds the transport and the sending gate. An attempt that has read a compatible hello from
//! `/api/v1/health` makes an [`HttpLink`] from it; a link is only ever made from a hello, so
//! nothing is sent on the strength of a hello that is older than the attempt.

use workbench_client::{ClientError, SubscriptionEnd, TransportError};
use workbench_protocol::namespaces::{ProjectionQuery, ProjectionReply};
use workbench_protocol::{
    commands::{Command, CommandReply},
    envelope::{RequestBody, RequestEnvelope},
    errors::WorkbenchError,
    events::{
        CursorDecision, CursorTracker, EventCursor, EventEnvelope, ResyncReason, Subscribe,
        SubscriptionScope, SubscriptionStarted, UiEvent,
    },
    handshake::{ProtocolVersion, ServerHello},
    ids::{RequestId, SessionId},
    namespaces::ProjectionEvent,
    queries::{CommandReceiptState, Query, QueryReply},
};

use super::classify::{HealthFailure, command_outcome, health_outcome, query_outcome};
use super::gate::Gate;
use super::store::KvStore;
use super::transport::{EventSource, HttpReply, HttpTransport, NetworkError, SseItem};
use crate::core_client::link::{CoreLink, CoreSubscription};

/// How long the adapter has to start a subscription.
const SUBSCRIBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The adapter this page talks to.
#[derive(Clone)]
pub struct WebCore<T: HttpTransport, S: KvStore> {
    transport: T,
    gate: Gate<S>,
}

impl<T: HttpTransport, S: KvStore> WebCore<T, S> {
    pub fn new(transport: T, gate: Gate<S>) -> Self {
        Self { transport, gate }
    }

    pub fn gate(&self) -> &Gate<S> {
        &self.gate
    }

    /// What the core says about itself now.
    pub async fn health(&self) -> Result<ServerHello, HealthFailure> {
        health_outcome(self.transport.health().await)
    }

    /// The link of an attempt that read `hello`.
    pub fn link(&self, hello: ServerHello) -> HttpLink<T, S> {
        HttpLink {
            core: self.clone(),
            hello,
        }
    }

    /// What the gate does with the answer to a POST of a command, the first one and a resend alike:
    /// taken in, it is forgotten; refused for good, a message is kept as not sent and never posted
    /// again; a lost answer changes nothing.
    fn settle(
        &self,
        request_id: &RequestId,
        reply: Result<HttpReply, NetworkError>,
    ) -> Result<CommandReply, ClientError> {
        let outcome = command_outcome(request_id, reply);
        match &outcome {
            Ok(_) => self.gate.applied(request_id),
            Err(ClientError::Server(_)) => self.gate.refused(request_id),
            Err(_) => {}
        }
        outcome
    }

    async fn query_in(
        &self,
        hello: &ServerHello,
        session: &SessionId,
        query: Query,
    ) -> Result<QueryReply, ClientError> {
        let body = RequestBody::Query(query);
        if let Some(capability) = body.required_capability()
            && !hello.has(capability)
        {
            return Err(ClientError::UnsupportedCapability(capability));
        }
        body.validate(&hello.limits)?;
        let request_id = Gate::<S>::new_request_id();
        let envelope = RequestEnvelope {
            request_id: request_id.clone(),
            session_id: session.clone(),
            body,
        };
        let bytes = serde_json::to_vec(&envelope).map_err(|_| super::gate::unserializable())?;
        query_outcome(&request_id, self.transport.post(bytes).await)
    }

    /// Send a command again, because the person asked to, with the bytes it was first sent with.
    ///
    /// Nothing is posted unless the core that took the first request is the one answering now,
    /// speaking this page's protocol, and has no record of the request: the health answer is read
    /// again for it (the event stream's state says nothing about a reply that was lost), and the
    /// receipt is asked for in the session the request was sent in, right before. A core that
    /// restarted is still the same core: only its identity is compared, not its epoch.
    pub async fn resend(&self, request_id: &RequestId) -> Resend {
        let Some(sent) = self.gate.lookup(request_id) else {
            return Resend::Refused(NotResent::NoRecord);
        };
        if sent.refused {
            return Resend::Refused(NotResent::RefusedByCore);
        }
        if sent.protocol_version != ProtocolVersion::CURRENT {
            return Resend::Refused(NotResent::Incompatible);
        }
        let hello = match self.health().await {
            Ok(hello) => hello,
            Err(failure) => return Resend::Refused(NotResent::Unreachable(failure)),
        };
        if hello.protocol_version != ProtocolVersion::CURRENT {
            return Resend::Refused(NotResent::Incompatible);
        }
        if hello.core != sent.core {
            return Resend::Refused(NotResent::CoreChanged);
        }
        let receipt = self
            .query_in(
                &hello,
                &sent.session_id,
                Query::Projection(ProjectionQuery::GetCommandReceipt {
                    request_id: request_id.clone(),
                }),
            )
            .await;
        match receipt {
            Ok(QueryReply::Projection(ProjectionReply::CommandReceipt(receipt)))
                if &receipt.request_id == request_id =>
            {
                match receipt.state {
                    CommandReceiptState::Applied { reply } => {
                        self.gate.applied(request_id);
                        return Resend::Settled(Ok(reply));
                    }
                    CommandReceiptState::Rejected { error } => {
                        self.gate.refused(request_id);
                        return Resend::Settled(Err(error));
                    }
                    CommandReceiptState::Unknown => {}
                }
            }
            Ok(_) => {
                return Resend::Refused(NotResent::ReceiptUnavailable(
                    TransportError::Disconnected.into(),
                ));
            }
            Err(error) => return Resend::Refused(NotResent::ReceiptUnavailable(error)),
        }
        let reply = self.transport.post(sent.envelope.into_bytes()).await;
        Resend::Posted(self.settle(request_id, reply))
    }
}

/// What an explicit resend came to.
#[derive(Debug)]
pub enum Resend {
    /// The stored request was posted, and this is its outcome (it can be unknown again).
    Posted(Result<CommandReply, ClientError>),
    /// The core had settled the request before the person pressed: nothing was posted.
    Settled(Result<CommandReply, WorkbenchError>),
    /// Nothing was posted.
    Refused(NotResent),
}

#[derive(Debug)]
pub enum NotResent {
    /// The tab holds no such request: it was never sent from here, or this page was opened after
    /// it and it was not one that outlives a page.
    NoRecord,
    /// The core refused the request for good: it was not sent, and is not posted again.
    RefusedByCore,
    /// The request, or the core now, speaks another protocol version than this page.
    Incompatible,
    /// Another core answers now than the one the request was sent to.
    CoreChanged,
    /// The adapter could not be asked.
    Unreachable(HealthFailure),
    /// The receipt could not be read, so whether the core took the request is still unknown.
    ReceiptUnavailable(ClientError),
}

/// A connection made from a hello.
#[derive(Clone)]
pub struct HttpLink<T: HttpTransport, S: KvStore> {
    core: WebCore<T, S>,
    hello: ServerHello,
}

impl<T: HttpTransport, S: KvStore> HttpLink<T, S> {
    /// The adapter this link was made for.
    pub fn core(&self) -> &WebCore<T, S> {
        &self.core
    }
}

impl<T: HttpTransport, S: KvStore> CoreLink for HttpLink<T, S> {
    type Subscription = WebSubscription<T::Events>;

    async fn command(&self, command: Command) -> Result<CommandReply, ClientError> {
        let prepared = self.core.gate.prepare(&command, &self.hello)?;
        let reply = self.core.transport.post(prepared.bytes).await;
        self.core.settle(&prepared.request_id, reply)
    }

    async fn query(&self, query: Query) -> Result<QueryReply, ClientError> {
        let receipt_of = match &query {
            Query::Projection(ProjectionQuery::GetCommandReceipt { request_id }) => {
                Some(request_id.clone())
            }
            _ => None,
        };
        let session = receipt_of.as_ref().map_or_else(
            || self.core.gate.session_id().clone(),
            |request_id| self.core.gate.session_of(request_id),
        );
        let reply = self.core.query_in(&self.hello, &session, query).await;
        if let Some(request_id) = receipt_of
            && let Ok(QueryReply::Projection(ProjectionReply::CommandReceipt(receipt))) = &reply
        {
            match receipt.state {
                CommandReceiptState::Applied { .. } => self.core.gate.applied(&request_id),
                CommandReceiptState::Rejected { .. } => self.core.gate.refused(&request_id),
                CommandReceiptState::Unknown => {}
            }
        }
        reply
    }

    async fn subscribe(&self, subscribe: Subscribe) -> Result<Self::Subscription, ClientError> {
        if subscribe.after.is_some() {
            return Err(ClientError::Server(WorkbenchError::invalid_request(
                "the web link always starts from a snapshot",
            )));
        }
        if !self
            .hello
            .has(workbench_protocol::handshake::Capability::SnapshotEvents)
        {
            return Err(ClientError::UnsupportedCapability(
                workbench_protocol::handshake::Capability::SnapshotEvents,
            ));
        }
        let mut source = self
            .core
            .transport
            .open_events(&scope_text(&subscribe.scope));
        let started = crate::rt::timeout(SUBSCRIBE_TIMEOUT, async {
            loop {
                match source.next().await {
                    SseItem::Message { name, data } if name == "subscription_started" => {
                        let started = serde_json::from_str::<SubscriptionStarted>(&data)
                            .ok()
                            .filter(|started| started.validate().is_ok());
                        return started;
                    }
                    SseItem::Message { .. } => {}
                    SseItem::Failed => return None,
                }
            }
        })
        .await;
        match started {
            Ok(Some(started)) => Ok(WebSubscription::new(source, started)),
            Ok(None) | Err(_) => {
                source.close();
                Err(TransportError::Disconnected.into())
            }
        }
    }

    fn server_hello(&self) -> &ServerHello {
        &self.hello
    }
}

/// The scope as `GET /api/v1/events?scope=` spells it.
fn scope_text(scope: &SubscriptionScope) -> String {
    match scope {
        SubscriptionScope::All => "all".to_owned(),
        SubscriptionScope::AllWithSystemStats => "all_with_system_stats".to_owned(),
        SubscriptionScope::Management => "management".to_owned(),
        SubscriptionScope::Project { project } => format!("project:{project}"),
        SubscriptionScope::Thread { thread } => format!("thread:{thread}"),
    }
}

/// The events of one event stream, in cursor order and without duplicates.
pub struct WebSubscription<E: EventSource> {
    source: E,
    started: SubscriptionStarted,
    tracker: CursorTracker,
    end: Option<SubscriptionEnd>,
}

impl<E: EventSource> WebSubscription<E> {
    fn new(source: E, started: SubscriptionStarted) -> Self {
        Self {
            source,
            tracker: CursorTracker::new(started.high_water),
            started,
            end: None,
        }
    }

    /// The stream is over: close it now, so that the browser does not open it again by itself.
    fn finish(&mut self, end: SubscriptionEnd) {
        self.end.get_or_insert(end);
        self.source.close();
    }

    fn last(&self) -> EventCursor {
        self.tracker.last()
    }
}

impl<E: EventSource> CoreSubscription for WebSubscription<E> {
    fn started(&self) -> &SubscriptionStarted {
        &self.started
    }

    async fn next(&mut self) -> Option<EventEnvelope> {
        loop {
            if self.end.is_some() {
                return None;
            }
            let (name, data) = match self.source.next().await {
                SseItem::Message { name, data } => (name, data),
                SseItem::Failed => {
                    self.finish(SubscriptionEnd::Disconnected);
                    return None;
                }
            };
            if name != "ui_event" {
                continue;
            }
            let Ok(envelope) = serde_json::from_str::<EventEnvelope>(&data) else {
                self.finish(SubscriptionEnd::Disconnected);
                return None;
            };
            if envelope.event.ends_subscription() {
                self.finish(SubscriptionEnd::EndedByCore);
                return Some(envelope);
            }
            match self.tracker.observe(envelope.cursor) {
                CursorDecision::Duplicate => {}
                CursorDecision::Deliver => return Some(envelope),
                CursorDecision::EpochMismatch => {
                    self.finish(SubscriptionEnd::EpochChanged);
                    return Some(EventEnvelope {
                        subscription_id: self.started.subscription_id.clone(),
                        cursor: self.last(),
                        caused_by_request_id: None,
                        event: UiEvent::Projection(ProjectionEvent::ResyncRequired {
                            reason: ResyncReason::EpochChanged,
                        }),
                    });
                }
            }
        }
    }

    fn end(&self) -> Option<SubscriptionEnd> {
        self.end
    }
}
