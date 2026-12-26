//! Shared Cursor Run framing, message handling, and attempt lifetime.
use super::{
    CursorClient,
    connections::ObservedHttp,
    history::{self, Conversation},
    wire::{self, Proto},
};
use crate::http::{UsageEmitter, map_request_error};
use crate::observe::{AttemptObserver, CursorTelemetry};
use crate::{
    ChatRequest, ChatResponse, ContentBlock, DeltaStream, FinishReason, Message, ProviderError,
    Role, StreamEvent, Usage,
};
use bytes::Bytes;
use event_bus::CursorRunSseReason;
use futures_core::Stream;
use futures_util::StreamExt;
use std::{
    collections::{HashSet, VecDeque},
    pin::Pin,
    time::Duration,
};
mod arguments;
mod diagnostics;
mod handlers;
mod http1;
pub(super) mod http2;
mod outbound;
mod selection;

use outbound::Outbound;
pub(super) use selection::Selection;
use selection::{FailureAction, Lease};

type H1Bytes = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

enum Inbound {
    H1(H1Bytes),
    H2 {
        body: Box<http2::Body>,
        _lease: Lease,
    },
}

impl Inbound {
    async fn next(&mut self) -> Result<Option<Bytes>, ProviderError> {
        match self {
            Self::H1(body) => body.next().await.transpose().map_err(map_request_error),
            Self::H2 { body, .. } => body.next().await,
        }
    }

    async fn finish(self, outbound: &mut Outbound, end: ResponseEnd) -> Result<(), ProviderError> {
        match self {
            Self::H1(body) => {
                drop(body);
                outbound.finish().await
            }
            Self::H2 { body, _lease } => {
                let start = tokio::time::Instant::now();
                outbound.finish().await?;
                body.finish(end, outbound::DRAIN_TIMEOUT.saturating_sub(start.elapsed()))
                    .await
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResponseEnd {
    Connect,
    Eof,
}

fn run_rpc(
    http: &reqwest::Client,
    base: &str,
    token: &str,
    path: &str,
    request_id: &str,
) -> reqwest::RequestBuilder {
    super::rpc(http, base, token, path, "application/connect+proto")
        .header("x-request-id", request_id)
        .header("connect-accept-encoding", "identity")
}

async fn open(
    client: &CursorClient,
    token: String,
    body: Proto,
    telemetry: &CursorTelemetry,
) -> Result<(Inbound, Outbound), ProviderError> {
    let reason = match &client.run_transport {
        Selection::H1(reason) => *reason,
        Selection::H2(target) => match target.acquire() {
            Err(reason) => reason,
            Ok(mut lease) => {
                telemetry.select_transport(None);
                let tls = None;
                #[cfg(test)]
                let tls = client.h2_tls.clone().or(tls);
                match http2::start(
                    &client.http,
                    target,
                    &mut lease,
                    &token,
                    &body,
                    telemetry,
                    tls,
                )
                .await
                {
                    Ok((body, outbound)) => {
                        return Ok((
                            Inbound::H2 {
                                body: Box::new(body),
                                _lease: lease,
                            },
                            outbound,
                        ));
                    }
                    Err(failure) => {
                        let fallback = failure.action() == FailureAction::Fallback;
                        let error = target.fail(failure);
                        if !fallback {
                            return Err(error);
                        }
                        CursorRunSseReason::Unsupported
                    }
                }
            }
        },
    };
    // There is no transition back into `open`: reuse the original build_run
    // output and the existing H1 start, once, with the same attempt observer.
    telemetry.select_transport(Some(reason));
    let http = ObservedHttp {
        client: client.http.clone(),
        connections: client.connections.clone(),
    };
    let (response, outbound) =
        http1::start(http, client.config.base_url.clone(), token, body, telemetry).await?;
    Ok((Inbound::H1(Box::pin(response.bytes_stream())), outbound))
}

struct Run {
    outbound: Outbound,
    telemetry: CursorTelemetry,
    inbound: Option<Inbound>,
    buffer: Vec<u8>,
    events: VecDeque<StreamEvent>,
    request: ChatRequest,
    conversation: tokio::sync::OwnedMutexGuard<Conversation>,
    heartbeat: tokio::time::Interval,
    content: Vec<ContentBlock>,
    usage: Usage,
    turn_ended: bool,
    ended: Option<ResponseEnd>,
    completed: bool,
    arguments_finalized: bool,
    seen_execs: HashSet<u64>,
    tool_ids: HashSet<String>,
    mcp_arguments: arguments::McpArguments,
    diagnostics: diagnostics::ToolObservation,
    observer: AttemptObserver,
    emitter: UsageEmitter,
}
pub(super) async fn start(
    client: &CursorClient,
    credentials: super::CursorTokenBundle,
    request: ChatRequest,
    mut conversation: tokio::sync::OwnedMutexGuard<Conversation>,
    route: super::models::ModelRoute,
) -> Result<DeltaStream, ProviderError> {
    let bus = &client.config.event_bus;
    let diagnostics = diagnostics::ToolObservation::new(bus.clone(), &request, &credentials);
    let token = credentials.access_token;
    let body = history::build_run(&request, &mut conversation, &route)?;
    let telemetry = CursorTelemetry::default();
    let mut observer = AttemptObserver::new(
        bus.clone(),
        "cursor",
        client.profile.clone(),
        "cursor-agent",
        &request.model,
        true,
        request.observation.clone(),
    )
    .with_known_secret(&token)
    .with_cursor_transport(telemetry.clone())
    // The effort actually on the wire, which a fixed model variant may override.
    .with_reasoning_effort(route.reasoning());
    let emitter = UsageEmitter::new(bus.clone(), "cursor");
    observer.emit_started();
    let (inbound, outbound) = match open(client, token, body, &telemetry).await {
        Ok(transport) => transport,
        Err(error) => {
            observer.emit_failed(&error);
            return Err(error);
        }
    };
    let period = Duration::from_secs(5);
    let mut heartbeat = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let run = Run {
        outbound,
        telemetry,
        inbound: Some(inbound),
        buffer: Vec::new(),
        events: VecDeque::new(),
        request,
        conversation,
        heartbeat,
        content: Vec::new(),
        usage: Usage::default(),
        turn_ended: false,
        ended: None,
        completed: false,
        arguments_finalized: false,
        seen_execs: HashSet::new(),
        tool_ids: HashSet::new(),
        mcp_arguments: arguments::McpArguments::default(),
        diagnostics,
        observer,
        emitter,
    };
    Ok(Box::pin(futures_util::stream::try_unfold(
        run,
        |mut run| async move {
            let event = match run.next().await {
                Ok(event) => event,
                Err(error) => {
                    run.outbound.cancel();
                    run.observer.emit_failed(&error);
                    return Err(error);
                }
            };
            Ok(event.map(|event| (event, run)))
        },
    )))
}
impl Run {
    async fn next(&mut self) -> Result<Option<StreamEvent>, ProviderError> {
        loop {
            self.outbound.check()?;
            if let Some(event) = self.events.pop_front() {
                self.observer.note_delta(&event);
                return Ok(Some(event));
            }
            if self.completed {
                return Ok(None);
            }
            if let Some(end) = self.ended {
                if !self.turn_ended {
                    return Err(protocol_error("Cursor stream ended before turnEnded"));
                }
                if !self.arguments_finalized {
                    for (index, block) in self
                        .content
                        .iter_mut()
                        .filter(|block| matches!(block, ContentBlock::ToolUse { .. }))
                        .enumerate()
                    {
                        if let ContentBlock::ToolUse { id, input, .. } = block {
                            *input = self.mcp_arguments.finish(id)?;
                            self.events.push_back(StreamEvent::ToolCallDelta {
                                index,
                                id: None,
                                name: None,
                                arguments_delta: input.to_string(),
                            });
                        }
                    }
                    self.inbound
                        .take()
                        .expect("finish once")
                        .finish(&mut self.outbound, end)
                        .await?;
                    self.arguments_finalized = true;
                    if !self.events.is_empty() {
                        continue;
                    }
                }
                self.diagnostics.finish(&self.content);
                self.completed = true;
                // A call written out as text with no structured call is not a finished
                // answer: end it as a failed model stop. Nothing is executed or retried.
                let finish_reason = if !self.tool_ids.is_empty() {
                    FinishReason::ToolUse
                } else if diagnostics::serialized_default_api_call(&self.content) {
                    FinishReason::Other(super::SERIALIZED_CALL_FINISH_REASON.into())
                } else {
                    FinishReason::Stop
                };
                let response = ChatResponse {
                    usage_reported: true,
                    message: Message {
                        role: Role::Assistant,
                        content: std::mem::take(&mut self.content),
                    },
                    usage: self.usage,
                    finish_reason,
                };
                self.observer
                    .emit_completed(&self.usage, response.finish_reason.clone());
                self.emitter.emit_usage(&self.request.model, &self.usage);
                return Ok(Some(StreamEvent::Completed { response }));
            }
            if self.buffer.len() >= 5 {
                let length =
                    u32::from_be_bytes(self.buffer[1..5].try_into().expect("length")) as usize;
                if length > wire::MAX_FRAME {
                    return Err(protocol_error("Cursor frame exceeds size limit"));
                }
                if self.buffer.len() >= length + 5 {
                    let flags = self.buffer[0];
                    let payload = self.buffer[5..5 + length].to_vec();
                    self.buffer.drain(..5 + length);
                    if flags == 2 {
                        let end: serde_json::Value = serde_json::from_slice(&payload)
                            .map_err(|_| protocol_error("Invalid Cursor Connect end frame"))?;
                        if let Some(error) = end.get("error").filter(|error| !error.is_null()) {
                            return Err(super::connect_error::connect_error(error));
                        }
                        if !self.buffer.is_empty() {
                            return Err(protocol_error("Cursor data after Connect end frame"));
                        }
                        self.ended = Some(ResponseEnd::Connect);
                    } else if flags == 0 {
                        self.message(&payload).await?;
                    } else {
                        return Err(protocol_error("Unsupported Cursor Connect frame flags"));
                    }
                    continue;
                }
            }
            tokio::select! {
                biased;
                error = self.outbound.failure() => return Err(error),
                bytes = self.inbound.as_mut().expect("body available before end").next() => match bytes? {
                    Some(bytes) => {
                        self.telemetry.note_body_chunk(bytes.len());
                        if self.buffer.len().saturating_add(bytes.len()) > wire::MAX_FRAME * 2 { return Err(protocol_error("Cursor stream buffer exceeds size limit")); }
                        // One received chunk of bytes is one receive unit for the generation observation.
                        self.observer.begin_generation_batch();
                        self.buffer.extend_from_slice(&bytes);
                    }
                    None => { if !self.buffer.is_empty() { return Err(protocol_error("Truncated Cursor Connect frame")); } self.ended = Some(ResponseEnd::Eof); }
                },
                _ = self.heartbeat.tick() => self.outbound.heartbeat(),
            }
        }
    }
    async fn message(&mut self, message: &[u8]) -> Result<(), ProviderError> {
        for field in wire::fields(message)?.into_iter().filter(|f| f.wire == 2) {
            match field.number {
                1 => self.interaction(field.data)?,
                2 => self.exec(field.data).await?,
                3 => {
                    wire::fields(field.data)?;
                    self.conversation.checkpoint = Proto(field.data.to_vec());
                    // tokenDetails.usedTokens is the conversation's occupancy. The turn's
                    // reported input sums every model call of the turn, so only this one
                    // measures the context (OMP handleConversationCheckpointUpdate).
                    if let Some(tokens) = wire::nested(field.data, 5)? {
                        let used = wire::integer(tokens, 1)?.unwrap_or(0);
                        if used > 0 {
                            self.usage.context_tokens = Some(used);
                            self.telemetry.note_context_tokens(used);
                        }
                        if self.usage.input_tokens == 0 {
                            self.usage.input_tokens = used;
                        }
                    }
                }
                4 => self.kv(field.data).await?,
                5 => {} // No local executions run, so there is nothing to abort.
                7 => self.query(field.data).await?,
                // Protobuf extensions must be skipped, as in the reference client.
                // Known RPCs still require their explicit handlers above; unknown data
                // never executes locally and cannot substitute for turnEnded.
                _ => {}
            }
        }
        Ok(())
    }
    fn interaction(&mut self, update: &[u8]) -> Result<(), ProviderError> {
        for field in wire::fields(update)?.into_iter().filter(|f| f.wire == 2) {
            match field.number {
                1 | 4 => {
                    let text = wire::string(field.data, 1)?;
                    if !text.is_empty() {
                        let reasoning = field.number == 4;
                        if reasoning {
                            self.telemetry.note_reasoning();
                        }
                        match self.content.last_mut() {
                            Some(ContentBlock::Reasoning { text: previous, .. }) if reasoning => {
                                previous.push_str(&text)
                            }
                            Some(ContentBlock::Text { text: previous }) if !reasoning => {
                                previous.push_str(&text)
                            }
                            _ => self.content.push(if reasoning {
                                ContentBlock::Reasoning {
                                    text: text.clone(),
                                    replay: None,
                                }
                            } else {
                                ContentBlock::Text { text: text.clone() }
                            }),
                        }
                        let event = if reasoning {
                            StreamEvent::ReasoningDelta { text }
                        } else {
                            StreamEvent::TextDelta { text }
                        };
                        self.observer.note_generation(&event);
                        self.events.push_back(event);
                    }
                }
                2 | 3 | 7 => {
                    self.mcp_arguments.observe(field.number, field.data)?;
                    self.diagnostics.interaction(field.number, field.data);
                }
                15 => self.diagnostics.interaction(field.number, field.data),
                8 => {
                    self.usage.output_tokens = self
                        .usage
                        .output_tokens
                        .saturating_add(wire::integer(field.data, 1)?.unwrap_or(0));
                }
                14 => {
                    self.turn_ended = true;
                    if let Some(n) = wire::integer(field.data, 1)? {
                        self.usage.input_tokens = n;
                    }
                    if let Some(n) = wire::integer(field.data, 2)? {
                        self.usage.output_tokens = n;
                    }
                    self.usage.cache_read_tokens = wire::integer(field.data, 3)?.unwrap_or(0);
                    self.usage.cache_write_tokens = wire::integer(field.data, 4)?.unwrap_or(0);
                    self.usage.reasoning_tokens = wire::integer(field.data, 5)?;
                }
                _ => {} // UI-only step/tool status, summary, and heartbeat events.
            }
        }
        Ok(())
    }
}
fn protocol_error(detail: &str) -> ProviderError {
    ProviderError::InvalidSse {
        detail: detail.into(),
    }
}
