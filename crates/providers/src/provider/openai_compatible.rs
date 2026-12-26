//! OpenAI 互換 provider 実装を提供します。

mod catalog;
mod chat_completions;
mod neuralwatt_search;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use config::ReasoningReplay;
use event_bus::EventBus;

use crate::auth::ProviderAuth;
use crate::client::ProviderClient;
use crate::error::ProviderError;
use crate::http::stream::{FrameInterpretation, WireStreamInterpreter};
use crate::message::{ChatRequest, ChatResponse, FinishReason, ProviderCapabilities};
use crate::sse::SseFrame;
use crate::stream::DeltaStream;
use crate::wire::openai::OpenAiStreamInterpreter;
use chat_completions::{
    ChatCompletionsClient, ChatCompletionsConfig, ChatHeaders, OutputLimitField,
};

/// Hosted gateways that share the Chat Completions wire but differ in routes,
/// headers and optional capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gateway {
    OpenCodeGo,
    Neuralwatt,
}

impl Gateway {
    const fn label(self) -> &'static str {
        match self {
            Self::OpenCodeGo => "opencode-go",
            Self::Neuralwatt => "neuralwatt",
        }
    }

    const fn headers(self) -> ChatHeaders {
        match self {
            Self::OpenCodeGo => ChatHeaders::OpenCodeGo,
            Self::Neuralwatt => ChatHeaders::Neuralwatt,
        }
    }

    /// Base that `/chat/completions` is appended to.
    fn chat_base(self, base_url: &str) -> String {
        let base = base_url.trim_end_matches('/');
        match self {
            Self::OpenCodeGo => format!("{base}/openai/v1"),
            Self::Neuralwatt => base.to_owned(),
        }
    }

    fn models_url(self, base_url: &str) -> String {
        let base = base_url.trim_end_matches('/');
        match self {
            Self::OpenCodeGo => format!("{base}/v1/models"),
            Self::Neuralwatt => format!("{base}/models"),
        }
    }
}

/// OpenAI Chat Completions 互換 API を呼び出す provider クライアント。
pub struct OpenAiCompatibleClient {
    inner: ChatCompletionsClient,
    gateway: Option<Gateway>,
    base_url: String,
    event_bus: Option<Arc<EventBus>>,
}

impl OpenAiCompatibleClient {
    /// 接続先とイベント用ラベルを指定して互換クライアントを構築する。
    ///
    /// reasoning 対応は接続先に依存するため、機能フラグは既定で無効にする。
    ///
    /// # Errors
    /// HTTP クライアントを構築できない場合 [`ProviderError`] を返す。
    pub fn new(
        base_url: impl Into<String>,
        provider_label: impl Into<String>,
        timeout: Duration,
        event_bus: Option<Arc<EventBus>>,
    ) -> Result<Self, ProviderError> {
        Self::build(
            None,
            base_url.into(),
            provider_label.into(),
            timeout,
            event_bus,
        )
    }

    /// OpenCode Go の gateway ルートを指定して構築する。
    ///
    /// # Errors
    /// HTTP クライアントを構築できない場合 [`ProviderError`] を返す。
    pub fn opencode_go(
        base_url: &str,
        timeout: Duration,
        event_bus: Option<Arc<EventBus>>,
    ) -> Result<Self, ProviderError> {
        Self::gateway(Gateway::OpenCodeGo, base_url, timeout, event_bus)
    }

    /// Neuralwatt の v1 ルートを指定して構築する。
    ///
    /// # Errors
    /// HTTP クライアントを構築できない場合 [`ProviderError`] を返す。
    pub fn neuralwatt(
        base_url: &str,
        timeout: Duration,
        event_bus: Option<Arc<EventBus>>,
    ) -> Result<Self, ProviderError> {
        Self::gateway(Gateway::Neuralwatt, base_url, timeout, event_bus)
    }

    fn gateway(
        gateway: Gateway,
        base_url: &str,
        timeout: Duration,
        event_bus: Option<Arc<EventBus>>,
    ) -> Result<Self, ProviderError> {
        Self::build(
            Some(gateway),
            base_url.to_owned(),
            gateway.label().to_owned(),
            timeout,
            event_bus,
        )
    }

    fn build(
        gateway: Option<Gateway>,
        base_url: String,
        provider_label: String,
        timeout: Duration,
        event_bus: Option<Arc<EventBus>>,
    ) -> Result<Self, ProviderError> {
        let chat_base = gateway.map_or_else(|| base_url.clone(), |g| g.chat_base(&base_url));
        let output_limit_field = OutputLimitField::for_compatible_endpoint(&chat_base);
        Ok(Self {
            inner: ChatCompletionsClient::new(ChatCompletionsConfig {
                base_url: chat_base,
                provider_label,
                timeout,
                event_bus: event_bus.clone(),
                profile: None,
                output_limit_field,
                headers: gateway.map_or(ChatHeaders::Generic, Gateway::headers),
                reasoning_replay: BTreeMap::new(),
            })?,
            gateway,
            base_url,
            event_bus,
        })
    }

    /// 観測イベントへ記録する provider profile を設定する。
    pub fn with_profile(mut self, profile: impl Into<String>) -> Self {
        self.inner.profile = Some(profile.into());
        self
    }

    /// Set the per-model `reasoning_replay` overrides. They decide what the reasoning this client
    /// produces is marked with, and never change how existing reasoning is sent.
    #[must_use]
    pub fn with_reasoning_replay(mut self, overrides: BTreeMap<String, ReasoningReplay>) -> Self {
        self.inner.reasoning_replay = overrides;
        self
    }
}

#[cfg(test)]
#[path = "openai_compatible/output_limit_tests.rs"]
mod output_limit_tests;

#[async_trait]
impl ProviderClient for OpenAiCompatibleClient {
    async fn supports_tool_choice_none(&self, _request: &ChatRequest) -> bool {
        true
    }

    fn supports_structured_output(&self) -> bool {
        true
    }

    async fn list_models(&self, auth: &ProviderAuth) -> Result<Option<Vec<String>>, ProviderError> {
        match self.gateway {
            Some(gateway) => catalog::list_chat_models(gateway, &self.base_url, auth)
                .await
                .map(Some),
            None => Ok(None),
        }
    }

    fn hosted_web_search(&self) -> Option<&dyn crate::HostedWebSearch> {
        (self.gateway == Some(Gateway::Neuralwatt)).then_some(self as &dyn crate::HostedWebSearch)
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            streaming: true,
            tool_use: true,
            reasoning: false,
        }
    }

    async fn send(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        self.inner.send(auth, request).await
    }

    async fn stream(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        self.inner
            .stream(
                auth,
                request,
                OpenAiCompatibleInterpreterAdapter::new(self.gateway.is_some()),
            )
            .await
    }
}

struct OpenAiCompatibleInterpreterAdapter {
    interpreter: OpenAiStreamInterpreter,
    /// Set for OpenCode Go and Neuralwatt. A gateway that sent no usage chunk has not
    /// measured zero tokens, so the pump records the usage as missing instead of emitting
    /// and observing a zero; and its error text never leaves the route. The other
    /// compatible endpoints keep their existing handling.
    gateway: bool,
    reported: bool,
}

impl OpenAiCompatibleInterpreterAdapter {
    fn new(gateway: bool) -> Self {
        Self {
            interpreter: OpenAiStreamInterpreter::new(),
            gateway,
            reported: true,
        }
    }
}

impl WireStreamInterpreter for OpenAiCompatibleInterpreterAdapter {
    fn interpret(&mut self, frame: SseFrame) -> Result<FrameInterpretation, ProviderError> {
        // The stream's own error text is the gateway's: it never leaves this route.
        let events = self.interpreter.interpret(&frame).map_err(|error| {
            if self.gateway {
                crate::http::redact_gateway_error(error)
            } else {
                error
            }
        })?;
        let completion = if self.interpreter.is_done() {
            let (usage, reason) = self.interpreter.take_result();
            self.reported = usage.is_some() || !self.gateway;
            Some((
                usage.unwrap_or_default(),
                reason.unwrap_or(FinishReason::Stop),
            ))
        } else {
            None
        };
        Ok(FrameInterpretation {
            events,
            completion,
            generation_excluded: false,
        })
    }

    fn finish(&mut self) -> Result<FrameInterpretation, ProviderError> {
        Ok(FrameInterpretation::default())
    }

    fn usage_reported(&self) -> bool {
        self.reported
    }
}
