//! Responses-style hosted web search stream shared by the Codex and Neuralwatt clients.
//!
//! Only the SSE terminal handling, merging of finalized output items and citation
//! validation are shared. Each provider supplies its own request, authentication and
//! error classification through a [`SearchDialect`].

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::sse::SseFrame;
use crate::{
    HostedWebSearchCitation, HostedWebSearchError, HostedWebSearchResponse, ProviderError, Usage,
};

/// Provider-specific behavior of a search stream.
#[derive(Clone, Copy)]
pub(crate) struct SearchDialect {
    /// Provider name used in error details.
    pub(crate) label: &'static str,
    /// Whether an error object delivered inside the stream (an `error` or
    /// `response.failed` event) explicitly rejects the search tool.
    pub(crate) explicit_unsupported: fn(&Value) -> bool,
    /// Probe an endpoint that may not implement the completion format.
    ///
    /// Only an error-free `response.completed` whose search the client cannot confirm
    /// (no completed `web_search_call` with an ID, no safe citation, or an output it
    /// cannot interpret) is reported as [`HostedWebSearchError::Unsupported`]; that is
    /// the one place this dialect creates it from a response. Anything else that is not
    /// a confirmed search is a provider error: an empty or truncated stream, a stream
    /// without `response.completed`, `response.incomplete`, a non-SSE body, and any
    /// frame (whatever its event name) or output item that carries a non-null `error`,
    /// which fails the search as soon as it is read. A missing usage block is tolerated.
    pub(crate) probe_compatibility: bool,
}

impl SearchDialect {
    pub(crate) fn invalid(self, detail: &str) -> ProviderError {
        ProviderError::InvalidSse {
            detail: format!("{} web search {detail}", self.label),
        }
    }

    /// A completed call must be identifiable. The probing dialect also refuses an ID of
    /// blanks only, which names nothing; the Codex dialect keeps its existing rule.
    fn valid_call_id(self, id: Option<&str>) -> bool {
        id.is_some_and(|id| !id.is_empty() && !(self.probe_compatibility && id.trim().is_empty()))
    }

    /// An unsafe citation fails the output, except for the probing dialect: its success
    /// needs at least one safe citation, so an unsafe one is only dropped.
    fn keep(
        self,
        citation: Result<HostedWebSearchCitation, ProviderError>,
    ) -> Result<Option<HostedWebSearchCitation>, ProviderError> {
        match citation {
            Ok(citation) => Ok(Some(citation)),
            Err(_) if self.probe_compatibility => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// A failure to understand a successful response: a provider error in both dialects.
    pub(crate) fn incompatible(self, detail: &str) -> HostedWebSearchError {
        self.invalid(detail).into()
    }
}

/// Retain finalized items, not text deltas: completed output and done events
/// often repeat identical messages and citations.
pub(crate) struct SearchStream {
    items: BTreeMap<u64, Value>,
    response_id: Option<String>,
    max_results: usize,
    dialect: SearchDialect,
}

impl SearchStream {
    pub(crate) fn new(max_results: Option<u32>, dialect: SearchDialect) -> Self {
        Self {
            items: BTreeMap::new(),
            response_id: None,
            max_results: max_results.unwrap_or(10).min(10) as usize,
            dialect,
        }
    }

    pub(crate) fn interpret(
        &mut self,
        frame: SseFrame,
        on_usage: &mut impl FnMut(Usage),
    ) -> Result<Option<HostedWebSearchResponse>, HostedWebSearchError> {
        let dialect = self.dialect;
        if frame.data.trim() == "[DONE]" {
            return Err(dialect.incompatible("ended without completion"));
        }
        let value: Value = serde_json::from_str(&frame.data)
            .map_err(|_| dialect.incompatible("event JSON is invalid"))?;
        if dialect.probe_compatibility && carries_error(&value) {
            return Err(dialect.invalid("request failed").into());
        }
        let event = frame
            .event
            .as_deref()
            .or_else(|| value["type"].as_str())
            .ok_or_else(|| dialect.incompatible("event type is missing"))?;
        match event {
            "response.created" => {
                self.response_id = value["response"]["id"].as_str().map(str::to_owned);
            }
            "response.output_item.done" => {
                let index = value["output_index"]
                    .as_u64()
                    .ok_or_else(|| dialect.incompatible("output index is invalid"))?;
                self.items.insert(index, value["item"].clone());
            }
            "response.completed" => {
                let response = &value["response"];
                // Usage is independent of the content decoder and must survive
                // missing calls, malformed output, or a downstream formatting error.
                let usage = match serde_json::from_value::<ResponseUsage>(response["usage"].clone())
                {
                    Ok(usage) => {
                        let usage = Usage::from(usage);
                        on_usage(usage);
                        usage
                    }
                    Err(_) if dialect.probe_compatibility => Usage::default(),
                    Err(_) => return Err(dialect.invalid("usage is invalid").into()),
                };
                if let Some(status) = response.get("status")
                    && status != "completed"
                {
                    return Err(dialect.incompatible("response is not completed"));
                }
                let (text, citations) = match self.decode_completed(response) {
                    Ok(decoded) => decoded,
                    // The one place a response asks for the fallback: it completed
                    // without an error but the search cannot be confirmed.
                    Err(_) if dialect.probe_compatibility => {
                        return Err(HostedWebSearchError::Unsupported);
                    }
                    Err(error) => return Err(error.into()),
                };
                return Ok(Some(HostedWebSearchResponse {
                    response_id: response["id"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| self.response_id.clone()),
                    text,
                    citations,
                    usage,
                }));
            }
            "response.failed" | "error" => {
                let error = if event == "response.failed" {
                    &value["response"]["error"]
                } else {
                    value.get("error").unwrap_or(&value)
                };
                let status = value
                    .get("status")
                    .or_else(|| value.get("status_code"))
                    .and_then(Value::as_u64);
                if status.is_none_or(|status| status == 400)
                    && (dialect.explicit_unsupported)(error)
                {
                    return Err(HostedWebSearchError::Unsupported);
                }
                // An explicit provider error is never a "format mismatch".
                return Err(dialect.invalid("request failed").into());
            }
            "response.incomplete" => {
                return Err(dialect.incompatible("response is incomplete"));
            }
            // created/added/delta and reasoning events are not completed results.
            _ => {}
        }
        Ok(None)
    }
}

impl SearchStream {
    /// Merge streamed items with the terminal output and decode them.
    ///
    /// Some subscription responses omit streamed items from the terminal output, so all
    /// done items are kept, matching IDs replaced by their final snapshots.
    fn decode_completed(
        &self,
        response: &Value,
    ) -> Result<(String, Vec<HostedWebSearchCitation>), ProviderError> {
        let dialect = self.dialect;
        let mut items: Vec<_> = self.items.values().collect();
        if let Some(output) = response.get("output") {
            for item in output
                .as_array()
                .ok_or_else(|| dialect.invalid("output is invalid"))?
            {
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
        decode_output(items, self.max_results, dialect)
    }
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

fn decode_output(
    items: Vec<&Value>,
    max_results: usize,
    dialect: SearchDialect,
) -> Result<(String, Vec<HostedWebSearchCitation>), ProviderError> {
    let mut text = Vec::new();
    let mut citations = Vec::new();
    let mut sources = Vec::new();
    let mut searched = false;
    for item in items {
        match item["type"].as_str() {
            Some("web_search_call") => {
                if item["status"] != "completed" || !dialect.valid_call_id(item["id"].as_str()) {
                    // The probing dialect needs one eligible call, so another call that is
                    // unfinished or unnamed is left out (with its sources) and cannot be
                    // the basis of a success. Codex rejects the whole output.
                    if dialect.probe_compatibility {
                        continue;
                    }
                    return Err(dialect.invalid("call is not completed"));
                }
                searched = true;
                if let Some(value) = item["action"].get("sources") {
                    for source in value
                        .as_array()
                        .ok_or_else(|| dialect.invalid("sources are invalid"))?
                    {
                        // Non-URL sources (e.g. provider feeds) cannot be link citations.
                        if source.get("url").is_some()
                            && let Some(source) = dialect.keep(citation(source, dialect))?
                        {
                            sources.push(source);
                        }
                    }
                }
            }
            Some("message") => {
                for content in item["content"]
                    .as_array()
                    .ok_or_else(|| dialect.invalid("message is invalid"))?
                {
                    match content["type"].as_str() {
                        Some("output_text") => {
                            text.push(
                                content["text"]
                                    .as_str()
                                    .ok_or_else(|| dialect.invalid("text is invalid"))?,
                            );
                            if let Some(annotations) = content.get("annotations") {
                                for annotation in annotations
                                    .as_array()
                                    .ok_or_else(|| dialect.invalid("annotations are invalid"))?
                                {
                                    if annotation["type"] == "url_citation"
                                        && let Some(annotation) =
                                            dialect.keep(citation(annotation, dialect))?
                                    {
                                        citations.push(annotation);
                                    }
                                }
                            }
                        }
                        Some("refusal") => {
                            return Err(dialect.invalid("was refused"));
                        }
                        _ => {}
                    }
                }
            }
            Some("reasoning") => {}
            // Hosted search cannot silently succeed with an unrelated tool call.
            _ => return Err(dialect.invalid("output item is invalid")),
        }
    }
    if !searched {
        return Err(dialect.invalid("response did not perform a search"));
    }
    let mut deduplicated: Vec<HostedWebSearchCitation> = Vec::new();
    // Prefer final-message citation titles/order, then add consulted URLs.
    for source in citations.into_iter().chain(sources) {
        if let Some(existing) = deduplicated.iter_mut().find(|item| item.url == source.url) {
            if existing.title == existing.url && source.title != source.url {
                existing.title = source.title;
            }
        } else if deduplicated.len() < max_results {
            deduplicated.push(source);
        }
    }
    if dialect.probe_compatibility && deduplicated.is_empty() {
        return Err(dialect.invalid("response has no citations"));
    }
    Ok((text.join("\n\n"), deduplicated))
}

fn citation(
    value: &Value,
    dialect: SearchDialect,
) -> Result<HostedWebSearchCitation, ProviderError> {
    let url = value["url"]
        .as_str()
        .filter(|url| !url.is_empty())
        .ok_or_else(|| dialect.invalid("citation URL is invalid"))?;
    let parsed =
        reqwest::Url::parse(url).map_err(|_| dialect.invalid("citation URL is invalid"))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(dialect.invalid("citation URL is invalid"));
    }
    Ok(HostedWebSearchCitation {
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
