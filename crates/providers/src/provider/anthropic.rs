//! Anthropic provider 実装を提供します。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use event_bus::EventBus;
use serde::Serialize;

mod transport;
pub(super) mod web_search;
use transport::PreparedRequest;

use super::claude::{ClaudeReasoningControls, ClaudeWireProfile};
use crate::auth::ProviderAuth;
use crate::client::{ModelDisplayName, ProviderClient};
use crate::error::ProviderError;
use crate::http::stream::{
    FrameInterpretation, WireStreamInterpreter, adapt_sse_stream_with_errors,
};
use crate::http::{UsageEmitter, build_http_client_without_redirects};
use crate::message::{ChatRequest, ChatResponse, Message, ProviderCapabilities};
use crate::observe::AttemptObserver;
use crate::sse::SseFrame;
use crate::stream::DeltaStream;
use crate::wire::anthropic::{
    AnthropicStreamInterpreter, WireMessagesResponse, bind_response, discard_unbound_thinking,
    from_wire_response, prefix_hash, to_wire_request,
};

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com/v1";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const PROVIDER_LABEL: &str = "anthropic";
const ANTHROPIC_PROTOCOL: &str = "anthropic-messages";
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Anthropic Messages API クライアントの設定。
#[derive(Clone)]
pub struct AnthropicConfig {
    /// Messages API のベース URL。
    pub base_url: String,
    /// 非ストリーミングリクエスト全体のタイムアウト。
    pub timeout: Duration,
    /// usage を通知するイベントバス。未指定なら通知しない。
    pub event_bus: Option<Arc<EventBus>>,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            timeout: DEFAULT_TIMEOUT,
            event_bus: None,
        }
    }
}

/// Anthropic Messages API を canonical provider 契約へ接続するクライアント。
#[derive(Clone)]
pub struct AnthropicClient {
    http_client: reqwest::Client,
    base_url: String,
    timeout: Duration,
    event_bus: Option<Arc<EventBus>>,
    profile: Option<String>,
}

const DEFAULT_TEMPERATURE_ONLY: &str =
    "Claude thinking and this model require the default temperature";

/// Thinking needs the default temperature, and so does a model whose thinking is always on even
/// when no effort is selected. The one judgement shared by the send and
/// [`ProviderClient::generation_refusal`]; it logs nothing.
fn requires_default_temperature(model: &str, max_tokens: u64, effort: Option<&str>) -> bool {
    ClaudeWireProfile
        .reasoning(model, max_tokens, effort)
        .is_ok_and(|controls| controls.is_enabled())
        || ClaudeWireProfile.always_thinks(model)
}

#[derive(Serialize)]
struct MessagesRequest {
    #[serde(flatten)]
    wire: crate::wire::anthropic::WireMessagesRequest,
    #[serde(flatten)]
    reasoning: Option<ClaudeReasoningControls>,
}

impl MessagesRequest {
    fn reasoning_effort(&self) -> Option<&str> {
        self.reasoning
            .as_ref()
            .and_then(|controls| controls.output_config.as_ref())
            .and_then(|config| config["effort"].as_str())
    }
}

impl AnthropicClient {
    /// 設定から Anthropic クライアントを構築する。
    ///
    /// # Errors
    /// HTTP クライアントを構築できない場合 [`ProviderError`] を返す。
    pub fn new(config: AnthropicConfig) -> Result<Self, ProviderError> {
        Ok(Self {
            http_client: build_http_client_without_redirects(None)?,
            base_url: config.base_url.trim_end_matches('/').to_string(),
            timeout: config.timeout,
            event_bus: config.event_bus,
            profile: None,
        })
    }

    /// 観測イベントへ記録する provider profile を設定する。
    pub fn with_profile(mut self, profile: impl Into<String>) -> Self {
        self.profile = Some(profile.into());
        self
    }

    fn wire_request(
        &self,
        request: &ChatRequest,
        stream: bool,
    ) -> Result<MessagesRequest, ProviderError> {
        let mut wire = to_wire_request(request, stream);
        let reasoning = self.reasoning_controls(
            &request.model,
            wire.max_tokens,
            request.reasoning_effort.as_deref(),
        );
        if requires_default_temperature(
            &request.model,
            wire.max_tokens,
            request.reasoning_effort.as_deref(),
        ) {
            if wire.temperature.is_some_and(|value| value != 1.0) {
                return Err(ProviderError::Request(DEFAULT_TEMPERATURE_ONLY.into()));
            }
            wire.temperature = None;
        }
        discard_unbound_thinking(&mut wire);
        Ok(MessagesRequest { wire, reasoning })
    }

    /// Requests carry controls only for a supported explicit effort.
    fn reasoning_controls(
        &self,
        model: &str,
        max_tokens: u64,
        effort: Option<&str>,
    ) -> Option<ClaudeReasoningControls> {
        Some(ClaudeWireProfile.api_key_reasoning(model, max_tokens, effort))
            .filter(|controls| *controls != ClaudeReasoningControls::default())
    }

    fn authenticated_request(
        &self,
        auth: &ProviderAuth,
        request: &MessagesRequest,
        timeout: Option<Duration>,
    ) -> Result<PreparedRequest, ProviderError> {
        self.authenticated_request_with_tools(auth, request, timeout, None)
    }

    fn authenticated_request_with_tools(
        &self,
        auth: &ProviderAuth,
        request: &MessagesRequest,
        timeout: Option<Duration>,
        server_tools: Option<&[serde_json::Value]>,
    ) -> Result<PreparedRequest, ProviderError> {
        let mut builder = self
            .http_client
            .post(self.messages_url())
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("x-api-key", &auth.api_key);
        builder = if let Some(tools) = server_tools {
            let mut body = serde_json::to_value(request).map_err(|_| {
                ProviderError::Request("Anthropic request serialization failed".into())
            })?;
            body["tools"] = serde_json::to_value(tools).map_err(|_| {
                ProviderError::Request("Anthropic search tools serialization failed".into())
            })?;
            builder.json(&body)
        } else {
            builder.json(request)
        };
        if let Some(timeout) = timeout {
            builder = builder.timeout(timeout);
        }
        PreparedRequest::api(builder)
    }

    fn messages_url(&self) -> String {
        format!("{}/messages", self.base_url)
    }

    fn provider_label(&self) -> &'static str {
        PROVIDER_LABEL
    }

    async fn fetch_model_display_names(
        &self,
        auth: &ProviderAuth,
    ) -> Result<Vec<ModelDisplayName>, ProviderError> {
        let mut models = Vec::new();
        let mut after_id: Option<String> = None;
        let mut seen_pages = std::collections::HashSet::new();
        loop {
            let url = format!("{}/models", self.base_url);
            let mut builder = self
                .http_client
                .get(url)
                .header("anthropic-version", ANTHROPIC_VERSION)
                .header("x-api-key", &auth.api_key)
                .timeout(self.timeout)
                .query(&[("limit", "1000")]);
            if let Some(after_id) = &after_id {
                builder = builder.query(&[("after_id", after_id)]);
            }
            let prepared = PreparedRequest::api(builder)?;
            let response = prepared.execute().await?;
            if !response.is_success() {
                return Err(response.error().await);
            }
            let body = response.bounded_json().await?;
            let data = body["data"]
                .as_array()
                .ok_or_else(|| ProviderError::InvalidJson {
                    detail: "Anthropic models data missing".into(),
                })?;
            for entry in data {
                let id = entry["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ProviderError::InvalidJson {
                        detail: "Anthropic model id missing".into(),
                    })?;
                models.push(ModelDisplayName {
                    id: id.to_owned(),
                    display_name: entry["display_name"]
                        .as_str()
                        .filter(|name| auth.api_key.is_empty() || !name.contains(&auth.api_key))
                        .map(str::to_owned),
                });
                if let Some(alias) = claude_model_alias(id) {
                    models.push(ModelDisplayName {
                        id: alias.into(),
                        display_name: None,
                    });
                }
            }
            if !body["has_more"].as_bool().unwrap_or(false) {
                break;
            }
            let last = body["last_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ProviderError::InvalidJson {
                    detail: "Anthropic pagination cursor missing".into(),
                })?
                .to_owned();
            if !seen_pages.insert(last.clone()) || seen_pages.len() > 100 {
                return Err(ProviderError::InvalidJson {
                    detail: "Anthropic model pagination did not advance".into(),
                });
            }
            after_id = Some(last);
        }
        models.sort_by(|left, right| left.id.cmp(&right.id));
        models.dedup_by(|left, right| left.id == right.id);
        Ok(models)
    }
}

#[async_trait]
impl ProviderClient for AnthropicClient {
    async fn supports_tool_choice_none(&self, _request: &ChatRequest) -> bool {
        true
    }

    fn hosted_web_search(&self) -> Option<&dyn crate::HostedWebSearch> {
        Some(self)
    }

    async fn list_models(&self, auth: &ProviderAuth) -> Result<Option<Vec<String>>, ProviderError> {
        Ok(Some(
            self.fetch_model_display_names(auth)
                .await?
                .into_iter()
                .map(|model| model.id)
                .collect(),
        ))
    }

    async fn list_models_with_display_names(
        &self,
        auth: &ProviderAuth,
    ) -> Result<Option<Vec<ModelDisplayName>>, ProviderError> {
        Ok(Some(self.fetch_model_display_names(auth).await?))
    }
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            streaming: true,
            tool_use: true,
            reasoning: true,
        }
    }

    fn generation_refusal(&self, request: &ChatRequest) -> Option<String> {
        let max_tokens = request
            .max_tokens
            .unwrap_or(crate::wire::anthropic::DEFAULT_MAX_TOKENS);
        (request.temperature.is_some_and(|value| value != 1.0)
            && requires_default_temperature(
                &request.model,
                max_tokens,
                request.reasoning_effort.as_deref(),
            ))
        .then(|| DEFAULT_TEMPERATURE_ONLY.to_owned())
    }

    async fn send(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        crate::message::video::check_unsupported(request)?;
        let wire_request = self.wire_request(request, false)?;
        let response_prefix = prefix_hash(&wire_request.wire, wire_request.wire.messages.len());
        let mut observer = AttemptObserver::new(
            self.event_bus.clone(),
            self.provider_label(),
            self.profile.clone(),
            ANTHROPIC_PROTOCOL,
            request.model.clone(),
            false,
            request.observation.clone(),
        )
        .with_reasoning_effort(wire_request.reasoning_effort())
        .with_cache_observation(&wire_request)
        .with_known_secret(&auth.api_key);
        let http_request = self.authenticated_request(auth, &wire_request, Some(self.timeout))?;
        observer.emit_started();
        let response = http_request.execute().await.inspect_err(|error| {
            observer.emit_failed(error);
        })?;
        if !response.is_success() {
            let error = response.error().await;
            observer.emit_failed(&error);
            return Err(error);
        }
        let wire = response
            .json::<WireMessagesResponse>()
            .await
            .inspect_err(|error| {
                observer.emit_failed(error);
            })?;
        let mut response = from_wire_response(wire);
        bind_response(&mut response.message, &response_prefix);
        UsageEmitter::new(self.event_bus.clone(), self.provider_label())
            .emit_usage(&request.model, &response.usage);
        observer.emit_completed(&response.usage, response.finish_reason.clone());
        Ok(response)
    }

    async fn stream(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        crate::message::video::check_unsupported(request)?;
        let wire_request = self.wire_request(request, true)?;
        let response_prefix = prefix_hash(&wire_request.wire, wire_request.wire.messages.len());
        let mut observer = AttemptObserver::new(
            self.event_bus.clone(),
            self.provider_label(),
            self.profile.clone(),
            ANTHROPIC_PROTOCOL,
            request.model.clone(),
            true,
            request.observation.clone(),
        )
        .with_reasoning_effort(wire_request.reasoning_effort())
        .with_cache_observation(&wire_request)
        .with_known_secret(&auth.api_key);
        let http_request = self.authenticated_request(auth, &wire_request, None)?;
        observer.emit_started();
        let response = http_request.execute().await.inspect_err(|error| {
            observer.emit_failed(error);
        })?;
        if !response.is_success() {
            let error = response.error().await;
            observer.emit_failed(&error);
            return Err(error);
        }
        Ok(adapt_sse_stream_with_errors(
            response.bytes_stream(),
            AnthropicInterpreterAdapter {
                inner: AnthropicStreamInterpreter::new(),
                response_prefix,
            },
            UsageEmitter::new(self.event_bus.clone(), self.provider_label()),
            request.model.clone(),
            observer,
        ))
    }
}

struct AnthropicInterpreterAdapter {
    inner: AnthropicStreamInterpreter,
    response_prefix: String,
}

/// New Claude family/version IDs have a stable alias for their dated snapshot.
/// Older `claude-3-5-sonnet-*` aliases use different naming and are not inferred.
fn claude_model_alias(id: &str) -> Option<&str> {
    let (alias, date) = id.rsplit_once('-')?;
    if date.len() != 8
        || !date.bytes().all(|b| b.is_ascii_digit())
        || chrono::NaiveDate::parse_from_str(date, "%Y%m%d").is_err()
    {
        return None;
    }
    let parts: Vec<_> = alias.split('-').collect();
    if let ["claude", "sonnet" | "opus" | "haiku", major, minor] = parts.as_slice()
        && [major, minor]
            .iter()
            .all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
    {
        Some(alias)
    } else {
        None
    }
}

impl WireStreamInterpreter for AnthropicInterpreterAdapter {
    fn interpret(&mut self, frame: SseFrame) -> Result<FrameInterpretation, ProviderError> {
        let events = self.inner.interpret(&frame)?;
        let completion = self.inner.is_done().then(|| self.inner.take_result());
        Ok(FrameInterpretation {
            events,
            completion,
            generation_excluded: false,
        })
    }

    fn finish(&mut self) -> Result<FrameInterpretation, ProviderError> {
        Ok(FrameInterpretation::default())
    }

    fn take_message(&mut self) -> Option<Message> {
        let mut message = self.inner.take_message();
        bind_response(&mut message, &self.response_prefix);
        Some(message)
    }
}
