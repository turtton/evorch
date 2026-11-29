//! Neuralwatt hosted web search over `POST {base}/responses`.
//!
//! The exchange is separate from ordinary chat: it carries only the search
//! instruction and query, never conversation history, other tools or the
//! chat-only tools opt-out header.
//!
//! This module only sends the request and reads the response. What the response means
//! (a success, the caller's single hosted fallback, or a failure) is decided in one place,
//! [`classify::classify`], whose table is the specification. The query reaches the
//! fallback only through the rows that create [`HostedWebSearchError::Unsupported`], so a
//! final answer obtained that way is not evidence that Neuralwatt searched.

mod classify;

use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};

use super::OpenAiCompatibleClient;
use crate::http::{UsageEmitter, build_http_client_without_redirects, map_request_error};
use crate::observe::AttemptObserver;
use crate::sse::SseParser;
use crate::{
    FinishReason, HostedWebSearch, HostedWebSearchError, HostedWebSearchRequest,
    HostedWebSearchResponse, ProviderAuth, ProviderError,
};
use classify::{Body, Judged, Reply, Verdict};

const PROVIDER_LABEL: &str = "neuralwatt";
const PROTOCOL: &str = "openai-responses";

fn invalid(detail: &str) -> ProviderError {
    ProviderError::InvalidSse {
        detail: format!("Neuralwatt web search {detail}"),
    }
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

/// A read error, sorted for [`classify::classify`]: a timeout stays a timeout.
fn read_failure(error: reqwest::Error) -> Body {
    if error.is_timeout() {
        Body::TimedOut
    } else {
        Body::Unreadable(sanitize(map_request_error(error)))
    }
}

/// The body of an error response up to [`classify::UNSUPPORTED_BODY_LIMIT`].
async fn read_error_body(mut response: reqwest::Response) -> Body {
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > classify::UNSUPPORTED_BODY_LIMIT {
                    return Body::Oversized;
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Body::Bytes(body),
            Err(error) => return read_failure(error),
        }
    }
}

/// The frames of an event stream that matter, up to and including the first terminal one, or
/// to the end of the stream. A frame the stream never closed with a blank line is not
/// delivered. How long the stream is does not matter: frames that cannot change the result
/// are dropped as they arrive, and only what is held (plus the frame being assembled) is
/// bounded by [`classify::HELD_LIMIT`].
async fn read_frames(response: reqwest::Response) -> Body {
    let mut stream = response.bytes_stream();
    let mut parser = SseParser::new();
    let mut frames = Vec::new();
    let mut held = 0usize;
    // Bytes of the frame being assembled, which the parser keeps until its blank line.
    let mut assembling = 0usize;
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => return read_failure(error),
        };
        for line in chunk.split_inclusive(|byte| *byte == b'\n') {
            let parsed = match parser.feed(line) {
                Ok(parsed) => parsed,
                Err(_) => return Body::Unreadable(invalid("SSE is invalid")),
            };
            assembling = if parsed.is_empty() {
                assembling.saturating_add(line.len())
            } else {
                0
            };
            if held.saturating_add(assembling) > classify::HELD_LIMIT {
                return Body::Oversized;
            }
            for frame in parsed {
                match classify::inspect(&frame) {
                    classify::Inspect::Skip => {}
                    inspected => {
                        held = held.saturating_add(frame.data.len());
                        frames.push(frame);
                        if inspected == classify::Inspect::Terminal {
                            return Body::Frames(frames);
                        }
                    }
                }
            }
        }
    }
    Body::Frames(frames)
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
        let max_results = request.max_results.unwrap_or(10).min(10) as usize;
        let judged = async {
            // Before any HTTP response: what could not be sent or timed out is judged by
            // `classify` too (no status), so a timeout is retryable there like any other.
            let no_response = |body: Body| {
                classify::classify(Reply {
                    status: None,
                    content_type: None,
                    retry_after: None,
                    body,
                    max_results,
                })
            };
            let http = match build_http_client_without_redirects(None) {
                Ok(http) => http,
                Err(error) => return no_response(Body::Unreadable(sanitize(error))),
            };
            let http_request = match http
                .post(format!("{}/responses", self.base_url.trim_end_matches('/')))
                .bearer_auth(&auth.api_key)
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .json(&wire_request(request))
                .build()
            {
                Ok(http_request) => http_request,
                Err(error) => {
                    return no_response(Body::Unreadable(sanitize(map_request_error(error))));
                }
            };
            observer.emit_started();
            let response = match http.execute(http_request).await {
                Ok(response) => response,
                Err(error) => return no_response(read_failure(error)),
            };
            let status = response.status().as_u16();
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            // Only the bodies the classifier can use are read: an event stream, and the
            // body of a 400. Whether it is a success is decided by `classify` alone.
            let body = if (200..300).contains(&status) {
                if classify::is_event_stream(content_type.as_deref()) {
                    read_frames(response).await
                } else {
                    Body::NotRead
                }
            } else if status == 400 {
                read_error_body(response).await
            } else {
                Body::NotRead
            };
            classify::classify(Reply {
                status: Some(status),
                content_type: content_type.as_deref(),
                retry_after,
                body,
                max_results,
            })
        }
        .await;
        let Judged { verdict, usage } = judged;
        // The cost of a completed response is recorded here, once, whatever the verdict.
        // There is no await between classifying and recording it, so cancellation cannot
        // discard it. Whether the search succeeded is recorded separately below.
        if let Some(usage) = usage {
            if let Some(sink) = &request.usage_sink {
                sink(usage);
            }
            emitter.emit_usage(&request.model, &usage);
        }
        let result = match verdict {
            Verdict::Success(response) => Ok(response),
            Verdict::Unsupported => Err(HostedWebSearchError::Unsupported),
            Verdict::Retryable(error) | Verdict::Failed(error) => Err(error.into()),
        };
        match &result {
            Ok(_) => match usage {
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
