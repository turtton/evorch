//! Neuralwatt hosted web search over `POST {base}/responses`.
//!
//! The exchange is separate from ordinary chat: it carries only the search
//! instruction and query, never conversation history, other tools or the
//! chat-only tools opt-out header. A response is a success only when it follows the
//! Codex-compatible completion format (a completed `web_search_call` plus at least
//! one citation); any other successful response is [`HostedWebSearchError::Unsupported`]
//! so the caller's single hosted fallback runs. Explicit provider errors (auth, model,
//! other 400s) stay errors and never fall back.

use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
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
    explicit_unsupported,
    probe_compatibility: true,
};

/// Only "error.code" decides, and only when it sits inside an "error" object; a "code"
/// at the top level of a body or event, and the message text, are never inspected.
fn explicit_unsupported(error: &Value, nested: bool) -> bool {
    nested && error.get("code").and_then(Value::as_str) == Some("unsupported_tool_type")
}

/// An "error" object delivered with a success status (as a JSON body or as an event
/// without a type): an unsupported tool asks for the fallback, every other error
/// (authentication, model, quota) is the provider's answer and stays an error.
fn error_in_success(value: &Value) -> Option<HostedWebSearchError> {
    let Some(error) = value.get("error").filter(|error| error.is_object()) else {
        // An error written flat ("code" and "message" at the top level) is still the
        // provider's answer; only a nested unsupported code asks for the fallback.
        return (value["code"].is_string() && value["message"].is_string())
            .then(|| invalid("request failed").into());
    };
    Some(if explicit_unsupported(error, true) {
        HostedWebSearchError::Unsupported
    } else {
        invalid("request failed").into()
    })
}

/// An event that carries an "error" object but no type of its own.
fn typeless_error(frame: &crate::sse::SseFrame) -> Option<HostedWebSearchError> {
    if frame.event.is_some() {
        return None;
    }
    let value: Value = serde_json::from_str(&frame.data).ok()?;
    if value.get("type").is_some() {
        return None;
    }
    error_in_success(&value)
}

/// How much of a body is kept to recognise a JSON error delivered with a success status.
const ERROR_BODY_LIMIT: usize = 64 * 1024;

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
    if status == 400
        && let Ok(body) = response.json::<Value>().await
        && body
            .get("error")
            .is_some_and(|error| explicit_unsupported(error, true))
    {
        return HostedWebSearchError::Unsupported;
    }
    sanitize(ProviderError::Http {
        status,
        body: String::new(),
    })
    .into()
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
        let mut body = Vec::new();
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
            // A transport failure is not a format mismatch. A response is judged on the
            // frames read so far and abandoned at the first one that is not a compatible
            // search, so a disconnect after that point is not observed.
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(map_request_error).map_err(sanitize)?;
                let room = ERROR_BODY_LIMIT.saturating_sub(body.len());
                body.extend_from_slice(&chunk[..chunk.len().min(room)]);
                // Dispatch complete frames before looking at later bytes so a corrupt
                // trailing frame in the same chunk cannot hide completed usage.
                for line in chunk.split_inclusive(|byte| *byte == b'\n') {
                    for frame in parser
                        .feed(line)
                        .map_err(|_| DIALECT.incompatible("SSE is invalid"))?
                    {
                        if let Some(error) = typeless_error(&frame) {
                            return Err(error);
                        }
                        if let Some(result) = search.interpret(frame, &mut on_usage)? {
                            return Ok(result);
                        }
                    }
                }
            }
            for frame in parser
                .finish()
                .map_err(|_| DIALECT.incompatible("SSE ending is invalid"))?
            {
                if let Some(error) = typeless_error(&frame) {
                    return Err(error);
                }
                if let Some(result) = search.interpret(frame, &mut on_usage)? {
                    return Ok(result);
                }
            }
            Err(DIALECT.incompatible("ended without completion"))
        }
        .await;
        // A body that is one JSON error object is the provider's answer, not a format
        // mismatch, whatever the parser made of it.
        let result = match result {
            Err(HostedWebSearchError::Unsupported) => serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|value| error_in_success(&value))
                .map_or(Err(HostedWebSearchError::Unsupported), Err),
            other => other,
        };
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
                "response is not a compatible completed search or the tool is unsupported",
            )),
        }
        result
    }
}
