//! Anthropic provider 実装を提供します。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use event_bus::EventBus;
use serde::Serialize;

mod transport;
pub(super) mod web_search;
use transport::PreparedRequest;

use super::claude::{
    ApiKeyInput, ApiKeyResolution, CapabilityMap, ClaudeReasoningControls, fetch_failure,
    models_api_error, resolve_api_key,
};
use crate::auth::ProviderAuth;
use crate::client::{ModelDisplayName, ProviderClient};
use crate::error::ProviderError;
use crate::http::stream::{
    FrameInterpretation, WireStreamInterpreter, adapt_sse_stream_with_errors,
};
use crate::http::{UsageEmitter, build_http_client_without_redirects};
use crate::message::{ChatRequest, ChatResponse, Message, ProviderCapabilities};
use crate::observe::AttemptObserver;
use crate::reasoning_pin::{ReasoningPin, ReasoningPinCell};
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
    /// What the Models API says each model supports, kept for the life of the composition.
    /// Set by the first successful listing (the composition's verification, or a request that
    /// needs it); a failed fetch is never kept. Clones of the client share it.
    capabilities: Arc<tokio::sync::OnceCell<Arc<CapabilityMap>>>,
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

/// A request decided for sending, with the pin to record once it is sent.
struct Prepared {
    request: MessagesRequest,
    pin: Option<(ReasoningPinCell, ReasoningPin)>,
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
            capabilities: Arc::new(tokio::sync::OnceCell::new()),
        })
    }

    /// 観測イベントへ記録する provider profile を設定する。
    pub fn with_profile(mut self, profile: impl Into<String>) -> Self {
        self.profile = Some(profile.into());
        self
    }

    /// The request as it is sent, and what the run's pin records once it is sent.
    async fn wire_request(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
        stream: bool,
    ) -> Result<Prepared, ProviderError> {
        let mut wire = to_wire_request(request, stream);
        let cell = request
            .observation
            .as_ref()
            .and_then(|observation| observation.reasoning_pin.clone());
        let resolved = self
            .resolution(
                auth,
                &request.model,
                wire.max_tokens,
                request.reasoning_effort.as_deref(),
                wire.temperature,
                cell.as_ref(),
            )
            .await?;
        if resolved.default_temperature {
            wire.temperature = None;
        }
        discard_unbound_thinking(&mut wire);
        let reasoning = Some(resolved.controls)
            .filter(|controls| *controls != ClaudeReasoningControls::default());
        Ok(Prepared {
            request: MessagesRequest { wire, reasoning },
            pin: cell.zip(resolved.pin),
        })
    }

    /// The listing's capabilities, fetched once: a failure is returned and kept by nobody.
    async fn capability_map(
        &self,
        auth: &ProviderAuth,
    ) -> Result<Arc<CapabilityMap>, ProviderError> {
        self.capabilities
            .get_or_try_init(|| async {
                let (_, capabilities) = self.fetch_models(auth).await.map_err(models_api_error)?;
                Ok(Arc::new(capabilities))
            })
            .await
            .cloned()
    }

    /// What a request carries, fetching the capabilities only when its effort or temperature
    /// needs them. A refusal is a [`ProviderError::Request`] with the reason.
    async fn resolution(
        &self,
        auth: &ProviderAuth,
        model: &str,
        max_tokens: u64,
        effort: Option<&str>,
        temperature: Option<f64>,
        cell: Option<&ReasoningPinCell>,
    ) -> Result<ApiKeyResolution, ProviderError> {
        let capabilities = if effort.is_some() || temperature.is_some() {
            Some(self.capability_map(auth).await)
        } else {
            // Nothing is fetched for a request that asks for nothing, but a snapshot that is
            // already there is used: clearing the effort is then recorded in the run's pin as
            // a new key, so that selecting the old effort again is derived afresh.
            self.capabilities.get().map(|map| Ok(Arc::clone(map)))
        };
        self.decide(
            model,
            max_tokens,
            effort,
            temperature,
            cell,
            capabilities.as_ref(),
        )
        .map_err(ProviderError::Request)
    }

    /// The one judgement the send and [`ProviderClient::generation_refusal`] share: it reads the
    /// pin and the capabilities already fetched, does no I/O, and logs nothing. A refusal that
    /// comes from a saved record that cannot be read blocks the key in the run's pin, so that it
    /// stays refused also after a restart.
    fn decide(
        &self,
        model: &str,
        max_tokens: u64,
        effort: Option<&str>,
        temperature: Option<f64>,
        cell: Option<&ReasoningPinCell>,
        capabilities: Option<&Result<Arc<CapabilityMap>, ProviderError>>,
    ) -> Result<ApiKeyResolution, String> {
        let pin = cell.map(ReasoningPinCell::state).unwrap_or_default();
        let capabilities = match capabilities {
            Some(Ok(map)) => map.lookup(model),
            Some(Err(error)) => Err(fetch_failure(error)),
            None => Err("not looked up".to_owned()),
        };
        resolve_api_key(&ApiKeyInput {
            profile: self.profile.as_deref().unwrap_or_default(),
            model,
            max_tokens,
            effort,
            temperature,
            capabilities,
            pin: &pin,
        })
        .map_err(|refusal| {
            if let (Some(key), Some(cell)) = (refusal.block, cell) {
                cell.block(key);
            }
            refusal.text
        })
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

    /// The listing as the verification and the model pickers read it. Its failure is reduced to
    /// its kind: nothing the upstream said reaches a refusal, a diagnostic or a log.
    async fn fetch_model_display_names(
        &self,
        auth: &ProviderAuth,
    ) -> Result<Vec<ModelDisplayName>, ProviderError> {
        let (models, capabilities) = self.fetch_models(auth).await.map_err(models_api_error)?;
        let _ = self.capabilities.set(Arc::new(capabilities));
        Ok(models)
    }

    async fn fetch_models(
        &self,
        auth: &ProviderAuth,
    ) -> Result<(Vec<ModelDisplayName>, CapabilityMap), ProviderError> {
        let mut models = Vec::new();
        let mut capabilities = CapabilityMap::default();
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
                capabilities.insert(id, claude_model_alias(id), entry);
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
        Ok((models, capabilities))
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
        let effort = request.reasoning_effort.as_deref();
        // Judged from what is already known: a model whose capabilities are not fetched yet is
        // judged by the send, which fetches them.
        let capabilities = self.capabilities.get().map(|map| Ok(Arc::clone(map)));
        if (effort.is_some() || request.temperature.is_some()) && capabilities.is_none() {
            return None;
        }
        let cell = request
            .observation
            .as_ref()
            .and_then(|observation| observation.reasoning_pin.as_ref());
        self.decide(
            &request.model,
            max_tokens,
            effort,
            request.temperature,
            cell,
            capabilities.as_ref(),
        )
        .err()
    }

    async fn send(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        crate::message::video::check_unsupported(request)?;
        let Prepared {
            request: wire_request,
            pin,
        } = self.wire_request(auth, request, false).await?;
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
        // Recorded just before the request leaves, so a run that sent nothing pinned nothing.
        if let Some((cell, pin)) = pin {
            cell.set(pin);
        }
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
        let Prepared {
            request: wire_request,
            pin,
        } = self.wire_request(auth, request, true).await?;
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
        // Recorded just before the request leaves, so a run that sent nothing pinned nothing.
        if let Some((cell, pin)) = pin {
            cell.set(pin);
        }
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
