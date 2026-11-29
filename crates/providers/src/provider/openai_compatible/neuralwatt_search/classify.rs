//! The one place a Neuralwatt hosted-search response is judged.
//!
//! [`classify`] takes what was received (HTTP status, `Content-Type`, and the body or the
//! frames read from it) and returns one of four results. The rows below are evaluated
//! from the top and the first one that applies decides; nothing outside this module
//! decides whether a response is a success or asks for the caller's single hosted fallback.
//!
//! | Row | Condition | Result |
//! |---|---|---|
//! | 1 | A 2xx `text/event-stream` whose error-free `response.completed` (`status` the string `completed`, or absent; a `null` or any other status is row 5) holds a completed `web_search_call` with an ID and at least one safe HTTP(S) citation | [`Verdict::Success`] |
//! | 2 | An error-free `response.completed` arrived but the search cannot be confirmed (no qualified call, no safe citation, output that cannot be read) | [`Verdict::Unsupported`] |
//! | 3 | HTTP 400 whose body, read to the end within [`UNSUPPORTED_BODY_LIMIT`], has `error.code == "unsupported_tool_type"` | [`Verdict::Unsupported`] |
//! | 4 | 429, 5xx, or a timeout (also one before any HTTP response, and one while reading a body) | [`Verdict::Retryable`] |
//! | 5 | Anything else: an empty, truncated or non-SSE body, a `Content-Type` other than `text/event-stream` (or none), a stream without `response.completed`, `response.incomplete`, a frame or output item with a non-null `error` (found at once, whatever its event name), any other status | [`Verdict::Failed`] |
//!
//! Only rows 2 and 3 create [`Verdict::Unsupported`]. A call that is unfinished or has a
//! blank ID, and a citation that is not a safe HTTP(S) URL, are left out of row 1's
//! judgement instead of failing it.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::sse::SseFrame;
use crate::{HostedWebSearchCitation, HostedWebSearchResponse, ProviderError, Usage};

/// How much of an HTTP 400 body is read to find its `error.code`. A longer body is an
/// ordinary rejection.
pub(super) const UNSUPPORTED_BODY_LIMIT: usize = 1024 * 1024;

/// How much is held in memory while an event stream is read: the frames that matter for the
/// judgement ([`inspect`]) and the frame being assembled. It bounds memory, not the length
/// of the stream: deltas, comments and other frames that cannot change the result are not
/// held, and nothing after the completed frame is read. A single frame or a set of
/// relevant frames beyond this is not one the client can judge (row 5).
pub(super) const HELD_LIMIT: usize = 16 * 1024 * 1024;

/// What was received, as input to [`classify`].
pub(super) struct Reply<'a> {
    /// `None` when no HTTP response arrived (the request could not be sent, or timed out
    /// before the response head); `body` then says why.
    pub(super) status: Option<u16>,
    pub(super) content_type: Option<&'a str>,
    pub(super) retry_after: Option<Duration>,
    pub(super) body: Body,
    pub(super) max_results: usize,
}

/// The body as far as it was read.
pub(super) enum Body {
    /// The body was not read: its status and `Content-Type` already decide the result.
    NotRead,
    /// Frames of an event stream, up to and including the first one that is terminal
    /// ([`is_terminal`]), or to the end of the stream. A frame the stream did not
    /// terminate with a blank line is not among them.
    Frames(Vec<SseFrame>),
    /// A 400 body read to the end within [`UNSUPPORTED_BODY_LIMIT`].
    Bytes(Vec<u8>),
    /// A body longer than its limit.
    Oversized,
    /// A read that timed out.
    TimedOut,
    /// A read that failed otherwise. The error is already free of provider text.
    Unreadable(ProviderError),
}

/// The result of [`classify`].
pub(super) enum Verdict {
    Success(HostedWebSearchResponse),
    /// Asks for the caller's single hosted fallback.
    Unsupported,
    /// A 429, 5xx or timeout, which the caller's fallback rule also retries elsewhere.
    Retryable(ProviderError),
    /// Never falls back.
    Failed(ProviderError),
}

/// The verdict and the usage of a completed response, which is recorded once even when
/// the content was not accepted.
pub(super) struct Judged {
    pub(super) verdict: Verdict,
    pub(super) usage: Option<Usage>,
}

impl Judged {
    fn of(verdict: Verdict) -> Self {
        Self {
            verdict,
            usage: None,
        }
    }
}

fn invalid(detail: &str) -> ProviderError {
    ProviderError::InvalidSse {
        detail: format!("Neuralwatt web search {detail}"),
    }
}

fn failed(detail: &str) -> Judged {
    Judged::of(Verdict::Failed(invalid(detail)))
}

/// Whether a `Content-Type` header value is an event stream. An absent header is not.
pub(super) fn is_event_stream(content_type: Option<&str>) -> bool {
    content_type
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"))
}

/// What reading the stream should do with a frame.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Inspect {
    /// The frame cannot change the result (a delta, a comment-only keep-alive, a frame the
    /// judgement ignores): it need not be held.
    Skip,
    /// The frame is part of the judgement and is held.
    Keep,
    /// The frame decides the result whatever follows it (a completed or failed response, a
    /// frame with an error, a frame that is not JSON, the `[DONE]` marker): hold it and stop.
    Terminal,
}

/// Classify a frame for the reader. It mirrors [`judge_stream`]: a frame is `Skip` only if
/// that function would pass over it.
pub(super) fn inspect(frame: &SseFrame) -> Inspect {
    if frame.data.trim() == "[DONE]" {
        return Inspect::Terminal;
    }
    let Ok(value) = serde_json::from_str::<Value>(&frame.data) else {
        return Inspect::Terminal;
    };
    if carries_error(&value) {
        return Inspect::Terminal;
    }
    match frame.event.as_deref().or_else(|| value["type"].as_str()) {
        Some("response.completed" | "response.failed" | "response.incomplete" | "error") => {
            Inspect::Terminal
        }
        Some("response.created" | "response.output_item.done") | None => Inspect::Keep,
        Some(_) => Inspect::Skip,
    }
}

/// Judge a reply. See the module table for the rows.
pub(super) fn classify(reply: Reply<'_>) -> Judged {
    let Reply {
        status,
        content_type,
        retry_after,
        body,
        max_results,
    } = reply;

    // Row 4 (and 5): no HTTP response arrived.
    let Some(status) = status else {
        return match body {
            Body::TimedOut => Judged::of(Verdict::Retryable(ProviderError::Timeout)),
            Body::Unreadable(error) => Judged::of(Verdict::Failed(error)),
            _ => failed("no response"),
        };
    };

    // Rows 1 and 2: a 2xx event stream.
    if (200..300).contains(&status) {
        if !is_event_stream(content_type) {
            // Row 5: not an event stream (JSON, HTML, or no Content-Type at all).
            return failed("response is not an event stream");
        }
        return match body {
            Body::Frames(frames) => judge_stream(frames, max_results),
            // Row 4: a timeout.
            Body::TimedOut => Judged::of(Verdict::Retryable(ProviderError::Timeout)),
            Body::Unreadable(error) => Judged::of(Verdict::Failed(error)),
            // Row 5: too large to judge, or not read.
            Body::Oversized | Body::Bytes(_) | Body::NotRead => failed("response is not readable"),
        };
    }

    // Row 3: HTTP 400 with the explicit code, read to the end within the limit.
    if status == 400 {
        match &body {
            Body::Bytes(bytes) if unsupported_400(bytes) => {
                return Judged::of(Verdict::Unsupported);
            }
            // Row 4: the body read timed out.
            Body::TimedOut => return Judged::of(Verdict::Retryable(ProviderError::Timeout)),
            // Row 5 below: any other 400, including one too large or unreadable.
            _ => {}
        }
    }

    // Row 4: 429 and 5xx.
    if status == 429 {
        return Judged::of(Verdict::Retryable(ProviderError::RateLimited {
            retry_after,
        }));
    }
    if (500..600).contains(&status) {
        return Judged::of(Verdict::Retryable(rejected(status)));
    }

    // Row 5: every other status (401, 403, 404, a plain 400, ...).
    Judged::of(Verdict::Failed(rejected(status)))
}

fn rejected(status: u16) -> ProviderError {
    ProviderError::Http {
        status,
        body: "Neuralwatt web search request was rejected".into(),
    }
}

/// The only part of an HTTP 400 body that is read; its diagnostic text is neither kept
/// nor inspected.
#[derive(Deserialize)]
struct RejectionBody {
    error: RejectionError,
}

#[derive(Deserialize)]
struct RejectionError {
    code: Option<String>,
}

fn unsupported_400(body: &[u8]) -> bool {
    serde_json::from_slice::<RejectionBody>(body)
        .is_ok_and(|body| body.error.code.as_deref() == Some("unsupported_tool_type"))
}

/// A frame that reports an error wherever a provider puts one: on the frame, on its
/// response, or on an output item. `null` is absent.
fn carries_error(value: &Value) -> bool {
    let set = |error: &Value| !error.is_null();
    set(&value["error"])
        || set(&value["response"]["error"])
        || set(&value["item"]["error"])
        || value["response"]["output"]
            .as_array()
            .is_some_and(|output| output.iter().any(|item| set(&item["error"])))
}

/// Rows 1, 2 and 5 for the frames of a 2xx event stream, in order.
fn judge_stream(frames: Vec<SseFrame>, max_results: usize) -> Judged {
    let mut done: BTreeMap<u64, Value> = BTreeMap::new();
    let mut created_id = None;
    for frame in frames {
        if frame.data.trim() == "[DONE]" {
            return failed("ended without completion");
        }
        let Ok(value) = serde_json::from_str::<Value>(&frame.data) else {
            // Row 5: not a JSON event.
            return failed("event JSON is invalid");
        };
        // Row 5: a frame with a non-null error fails the search as soon as it is read,
        // whatever its event name, and whatever follows it.
        if carries_error(&value) {
            return failed("request failed");
        }
        let Some(event) = frame.event.as_deref().or_else(|| value["type"].as_str()) else {
            return failed("event type is missing");
        };
        match event {
            "response.created" => {
                created_id = value["response"]["id"].as_str().map(str::to_owned);
            }
            "response.output_item.done" => {
                let Some(index) = value["output_index"].as_u64() else {
                    return failed("output index is invalid");
                };
                done.insert(index, value["item"].clone());
            }
            "response.completed" => {
                return judge_completed(&value["response"], &done, created_id, max_results);
            }
            // Row 5: a response that failed or did not finish.
            "response.failed" | "response.incomplete" | "error" => {
                return failed("request failed");
            }
            // Added items, deltas and reasoning events are not completed results.
            _ => {}
        }
    }
    // Row 5: the stream ended without `response.completed`.
    failed("ended without completion")
}

/// Rows 1 and 2 for an error-free `response.completed` frame.
fn judge_completed(
    response: &Value,
    done: &BTreeMap<u64, Value>,
    created_id: Option<String>,
    max_results: usize,
) -> Judged {
    // Usage is independent of the content and of the status, and is kept whatever the
    // verdict. A response without a valid usage block reports none, not zero.
    let usage = serde_json::from_value::<ResponseUsage>(response["usage"].clone())
        .ok()
        .map(Usage::from);
    // Row 5: a status that is present must be the string `completed`; `null` is not absent.
    if response
        .get("status")
        .is_some_and(|status| status != "completed")
    {
        return Judged {
            verdict: Verdict::Failed(invalid("response is not completed")),
            usage,
        };
    }
    let verdict = match confirmed_search(response, done, max_results) {
        Some((text, citations)) => Verdict::Success(HostedWebSearchResponse {
            response_id: response["id"].as_str().map(str::to_owned).or(created_id),
            text,
            citations,
            usage,
        }),
        // Row 2: completed without a search the client can confirm.
        None => Verdict::Unsupported,
    };
    Judged { verdict, usage }
}

/// The answer text and citations when the output holds a qualified call (completed, with a
/// non-blank ID) and at least one safe citation; otherwise `None`.
fn confirmed_search(
    response: &Value,
    done: &BTreeMap<u64, Value>,
    max_results: usize,
) -> Option<(String, Vec<HostedWebSearchCitation>)> {
    // Streamed items and the terminal output are merged: a terminal item replaces the
    // streamed one with the same ID, because some responses omit streamed items from
    // the terminal output.
    let mut items: Vec<&Value> = done.values().collect();
    match response.get("output") {
        None | Some(Value::Null) => {}
        Some(Value::Array(output)) => {
            for item in output {
                let matching = items.iter_mut().find(|existing| {
                    item["id"].as_str().is_some_and(|id| existing["id"] == id) || **existing == item
                });
                if let Some(existing) = matching {
                    *existing = item;
                } else {
                    items.push(item);
                }
            }
        }
        // An output that cannot be read cannot confirm a search.
        Some(_) => return None,
    }

    let mut qualified = false;
    let mut text = Vec::new();
    let mut cited = Vec::new();
    let mut sources = Vec::new();
    for item in items {
        match item["type"].as_str() {
            Some("web_search_call") => {
                let named = item["id"].as_str().is_some_and(|id| !id.trim().is_empty());
                if item["status"] != "completed" || !named {
                    // Left out with its sources; it neither confirms nor spoils a search.
                    continue;
                }
                qualified = true;
                if let Some(list) = item["action"]["sources"].as_array() {
                    sources.extend(list.iter().filter_map(safe_citation));
                }
            }
            Some("message") => {
                for content in item["content"].as_array().into_iter().flatten() {
                    if content["type"] != "output_text" {
                        continue;
                    }
                    if let Some(answer) = content["text"].as_str() {
                        text.push(answer);
                    }
                    for annotation in content["annotations"].as_array().into_iter().flatten() {
                        if annotation["type"] == "url_citation"
                            && let Some(citation) = safe_citation(annotation)
                        {
                            cited.push(citation);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    // Final-message citations come first (their titles and order), then consulted URLs.
    let mut citations: Vec<HostedWebSearchCitation> = Vec::new();
    for citation in cited.into_iter().chain(sources) {
        if let Some(existing) = citations.iter_mut().find(|item| item.url == citation.url) {
            if existing.title == existing.url && citation.title != citation.url {
                existing.title = citation.title;
            }
        } else if citations.len() < max_results {
            citations.push(citation);
        }
    }
    (qualified && !citations.is_empty()).then(|| (text.join("\n\n"), citations))
}

/// A citation whose URL is an HTTP(S) URL with a host and no credentials.
fn safe_citation(value: &Value) -> Option<HostedWebSearchCitation> {
    let url = value["url"].as_str().filter(|url| !url.is_empty())?;
    let parsed = reqwest::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    Some(HostedWebSearchCitation {
        url: url.to_owned(),
        title: value["title"]
            .as_str()
            .filter(|title| !title.is_empty())
            .unwrap_or(url)
            .to_owned(),
    })
}

#[derive(Deserialize)]
struct ResponseUsage {
    input_tokens: u64,
    output_tokens: u64,
    #[serde(default)]
    input_tokens_details: InputTokenDetails,
    #[serde(default)]
    output_tokens_details: OutputTokenDetails,
}

#[derive(Deserialize, Default)]
struct InputTokenDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[derive(Deserialize, Default)]
struct OutputTokenDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

impl From<ResponseUsage> for Usage {
    fn from(value: ResponseUsage) -> Self {
        Self {
            context_tokens: None,
            input_tokens: value.input_tokens,
            output_tokens: value.output_tokens,
            cache_read_tokens: value.input_tokens_details.cached_tokens,
            cache_write_tokens: 0,
            reasoning_tokens: value.output_tokens_details.reasoning_tokens,
        }
    }
}
