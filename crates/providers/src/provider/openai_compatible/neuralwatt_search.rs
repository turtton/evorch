//! Neuralwatt hosted web search over `POST {base}/responses`.
//!
//! The exchange is separate from ordinary chat: it carries only the search
//! instruction and query, never conversation history, other tools or the
//! chat-only tools opt-out header.
//!
//! A response is judged in this order; the first row that applies wins.
//!
//! 1. Success: a 2xx stream whose error-free `response.completed` (status `completed` or
//!    absent) holds a completed `web_search_call` with an ID and at least one safe
//!    HTTP(S) citation.
//! 2. [`HostedWebSearchError::Unsupported`] (the caller's single hosted fallback), created in
//!    exactly two places: the completed frame in `SearchStream::interpret` when the search
//!    cannot be confirmed, and [`http_error`] for an HTTP 400 whose body (at most
//!    [`UNSUPPORTED_BODY_LIMIT`]) has `error.code == "unsupported_tool_type"`. Retryable
//!    statuses (429, 5xx) and timeouts take the existing fallback rule of the caller.
//! 3. Everything else is a provider error that never falls back: an empty, truncated or
//!    non-SSE body, a stream without `response.completed`, `response.incomplete`, and any
//!    frame or output item with a non-null `error`.
//!
//! The query is only ever sent to the fallback in the second row, so a final answer
//! obtained that way is not evidence that Neuralwatt searched.

use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};

use super::OpenAiCompatibleClient;
use crate::hosted_search_stream::{SearchDialect, SearchStream};
use crate::http::{UsageEmitter, build_http_client_without_redirects, map_request_error};
use crate::observe::AttemptObserver;
use crate::sse::SseParser;
use crate::{
    FinishReason, HostedWebSearch, HostedWebSearchError, HostedWebSearchRequest,
    HostedWebSearchResponse, ProviderAuth, ProviderError,
};

const PROVIDER_LABEL: &str = "neuralwatt";
const PROTOCOL: &str = "openai-responses";

const DIALECT: SearchDialect = SearchDialect {
    label: "Neuralwatt",
    explicit_unsupported: never_inside_a_success,
    probe_compatibility: true,
};

/// The only part of an HTTP 400 body that is read. Its other fields (the diagnostic text
/// among them) are neither kept nor inspected.
#[derive(Deserialize)]
struct RejectionBody {
    error: RejectionError,
}

#[derive(Deserialize)]
struct RejectionError {
    code: Option<String>,
}

/// How much of an HTTP 400 body is read to find its `error.code`. A longer body is an
/// ordinary rejection.
const UNSUPPORTED_BODY_LIMIT: usize = 1024 * 1024;

fn unsupported_400(body: &[u8]) -> bool {
    serde_json::from_slice::<RejectionBody>(body)
        .is_ok_and(|body| body.error.code.as_deref() == Some("unsupported_tool_type"))
}

/// An error delivered inside a response that already succeeded (an `error` or
/// `response.failed` event) is the provider's answer whatever its code: it never asks for
/// the fallback.
fn never_inside_a_success(_error: &Value) -> bool {
    false
}

fn invalid(detail: &str) -> ProviderError {
    DIALECT.invalid(detail)
}

/// Never return a server body, key or endpoint URL to tools or logs.
fn sanitize(error: ProviderError) -> ProviderError {
    match error {
        ProviderError::Http { status, .. } => ProviderError::Http {
            status,
            body: "Neuralwatt web search request was rejected".into(),
        },
        ProviderError::ResponsesScopeChanged { .. }
        | ProviderError::RateLimited { .. }
        | ProviderError::Timeout => error,
        ProviderError::InvalidSse { .. } => invalid("SSE is invalid"),
        ProviderError::InvalidJson { .. } => ProviderError::InvalidJson {
            detail: "Neuralwatt web search response JSON is invalid".into(),
        },
        ProviderError::Request(_) => {
            ProviderError::Request("Neuralwatt web search request failed".into())
        }
        ProviderError::Transport { .. } => ProviderError::Transport {
            message: "Neuralwatt web search transport failed".into(),
        },
        ProviderError::RetriesExhausted { attempts, last } => ProviderError::RetriesExhausted {
            attempts,
            last: Box::new(sanitize(*last)),
        },
    }
}

/// The body of an error response: `Ok(None)` when it exceeds [`UNSUPPORTED_BODY_LIMIT`] or
/// a read other than a timeout fails, and `Err(Timeout)` when a read times out, which the
/// caller's fallback rule treats like any other timeout.
async fn error_body(mut response: reqwest::Response) -> Result<Option<Vec<u8>>, ProviderError> {
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > UNSUPPORTED_BODY_LIMIT {
                    return Ok(None);
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(Some(body)),
            Err(error) if error.is_timeout() => return Err(ProviderError::Timeout),
            Err(_) => return Ok(None),
        }
    }
}

async fn http_error(response: reqwest::Response) -> HostedWebSearchError {
    let status = response.status().as_u16();
    if status == 429 {
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        return ProviderError::RateLimited { retry_after }.into();
    }
    // Unsupported creation point 2 of 2: only a 400 read to the end within the limit
    // can say the tool is unsupported; any other 400 is an ordinary rejection.
    if status == 400 {
        match error_body(response).await {
            Ok(Some(body)) if unsupported_400(&body) => {
                return HostedWebSearchError::Unsupported;
            }
            Ok(_) => {}
            Err(error) => return error.into(),
        }
    }
    sanitize(ProviderError::Http {
        status,
        body: String::new(),
    })
    .into()
}

/// Whether the response is a `text/event-stream` or declares no Content-Type at all.
fn is_event_stream(headers: &reqwest::header::HeaderMap) -> bool {
    let Some(value) = headers.get(reqwest::header::CONTENT_TYPE) else {
        return true;
    };
    value.to_str().is_ok_and(|value| {
        value
            .split(';')
            .next()
            .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"))
    })
}

/// The first non-blank byte of a body with no Content-Type. An event stream starts with a
/// field name or a comment, never with markup or a JSON value, so a body that does is a
/// document and is refused before the SSE parser (which skips lines it cannot read) can
/// find frames inside it.
fn looks_like_document(first: u8) -> bool {
    matches!(first, b'<' | b'{' | b'[')
}

fn wire_request(request: &HostedWebSearchRequest) -> Value {
    json!({
        "model": request.model,
        "instructions": "Use the web_search tool to search the web for the user's query. Return a concise answer grounded in retrieved sources with URL citations. You must perform web search before answering.",
        "input": [{
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": request.query}]
        }],
        "tools": [{"type": "web_search"}],
        "tool_choice": "required",
        "store": false,
        "stream": true
    })
}

#[async_trait]
impl HostedWebSearch for OpenAiCompatibleClient {
    fn provider_name(&self) -> &'static str {
        PROVIDER_LABEL
    }

    async fn search(
        &self,
        auth: &ProviderAuth,
        request: &HostedWebSearchRequest,
    ) -> Result<HostedWebSearchResponse, HostedWebSearchError> {
        // Search must not replace the conversation's cache diagnostic baseline, so no
        // cache observation is attached to this attempt.
        let mut observer = AttemptObserver::new(
            self.event_bus.clone(),
            PROVIDER_LABEL,
            self.inner.profile.clone(),
            PROTOCOL,
            request.model.clone(),
            true,
            request.observation.clone(),
        )
        .with_purpose(event_bus::RequestPurpose::WebSearch)
        .with_known_secret(&auth.api_key);
        let emitter = UsageEmitter::new(self.event_bus.clone(), PROVIDER_LABEL);
        let mut completed_usage = None;
        let result = async {
            let http = build_http_client_without_redirects(None).map_err(sanitize)?;
            let http_request = http
                .post(format!("{}/responses", self.base_url.trim_end_matches('/')))
                .bearer_auth(&auth.api_key)
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .json(&wire_request(request))
                .build()
                .map_err(map_request_error)
                .map_err(sanitize)?;
            observer.emit_started();
            let response = http
                .execute(http_request)
                .await
                .map_err(map_request_error)
                .map_err(sanitize)?;
            if !response.status().is_success() {
                return Err(http_error(response).await);
            }
            // Only an event stream is judged as one: a JSON or HTML body (even one that
            // contains SSE-looking lines) is not a search response. A response without a
            // Content-Type is not refused for that, as the endpoint's own streams may omit
            // it, but its body is looked at before any frame is read (see `looks_like_document`).
            if !is_event_stream(response.headers()) {
                return Err(DIALECT.incompatible("response is not an event stream"));
            }
            let mut undeclared = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .is_none();
            let mut stream = response.bytes_stream();
            let mut parser = SseParser::new();
            let mut search = SearchStream::new(request.max_results, DIALECT);
            let mut on_usage = |usage| {
                // No await between observing usage and recording it: cancellation
                // or invalid final content cannot discard a completed call's cost.
                if let Some(sink) = &request.usage_sink {
                    sink(usage);
                }
                emitter.emit_usage(&request.model, &usage);
                // Cost is counted here, once. Whether the search succeeded is recorded
                // separately below, once the content has been judged.
                completed_usage = Some(usage);
            };
            // A transport failure, like any stream that ends without a completed
            // response, is a provider error and never a request for the fallback.
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(map_request_error).map_err(sanitize)?;
                if undeclared && let Some(first) = chunk.iter().find(|b| !b.is_ascii_whitespace()) {
                    if looks_like_document(*first) {
                        return Err(DIALECT.incompatible("response is not an event stream"));
                    }
                    undeclared = false;
                }
                // Dispatch complete frames before looking at later bytes so a corrupt
                // trailing frame in the same chunk cannot hide completed usage.
                for line in chunk.split_inclusive(|byte| *byte == b'\n') {
                    for frame in parser
                        .feed(line)
                        .map_err(|_| DIALECT.incompatible("SSE is invalid"))?
                    {
                        if let Some(result) = search.interpret(frame, &mut on_usage)? {
                            return Ok(result);
                        }
                    }
                }
            }
            // A frame the stream never terminated with a blank line was not confirmed: it
            // is not read (`SseParser::finish` would deliver it), so a response that ends
            // right after `response.completed` is an ended response.
            Err(DIALECT.incompatible("ended without completion"))
        }
        .await;
        match &result {
            Ok(_) => match completed_usage {
                Some(usage) => observer.emit_completed(&usage, FinishReason::Stop),
                None => {
                    observer.mark_usage_missing();
                    observer.emit_completed(&crate::Usage::default(), FinishReason::Stop);
                }
            },
            Err(HostedWebSearchError::Provider(error)) => observer.emit_failed(error),
            Err(HostedWebSearchError::Unsupported) => observer.emit_failed(&invalid(
                "search was not confirmed or the tool is unsupported",
            )),
        }
        result
    }
}
