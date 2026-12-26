//! OpenAI Chat Completions 互換 API の HTTP 送受信を提供します。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use config::ReasoningReplay;
use event_bus::EventBus;

use crate::auth::ProviderAuth;
use crate::error::ProviderError;
use crate::http::stream::{WireStreamInterpreter, adapt_sse_stream_with_errors};
use crate::http::{
    UsageEmitter, build_http_client, build_http_client_without_redirects, map_request_error,
    map_response_error, redact_gateway_error,
};
use crate::message::{ChatRequest, ChatResponse, Message};
use crate::observe::AttemptObserver;
use crate::reasoning_replay::{decide, mark};
use crate::stream::{DeltaStream, StreamEvent};
use crate::wire::openai::{
    WireChatRequest, WireChatResponse, WireUsage, from_wire_response, to_wire_request,
};
use futures_util::StreamExt as _;

const CHAT_COMPLETIONS_PROTOCOL: &str = "openai-chat-completions";
const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";
const NEURALWATT_TOOLS_OPT_OUT_HEADER: &str = "x-nw-tools-opt-out";

/// Provider-specific request headers added to ordinary chat requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChatHeaders {
    /// No extra headers.
    Generic,
    /// OpenCode Go: client identification and a per-run session.
    OpenCodeGo,
    /// Neuralwatt: keep account-side hosted tools out of ordinary chat.
    Neuralwatt,
}

impl ChatHeaders {
    fn apply(
        self,
        builder: reqwest::RequestBuilder,
        observation: Option<&crate::message::ObservationContext>,
    ) -> reqwest::RequestBuilder {
        match self {
            Self::Generic => builder,
            Self::OpenCodeGo => {
                let builder = builder.header(
                    reqwest::header::USER_AGENT,
                    concat!("evorch/", env!("CARGO_PKG_VERSION")),
                );
                // The session ID is derived from the run so every turn and retry of
                // one run shares it. Without a run there is no session to name.
                match observation
                    .map(|context| context.run_id.as_str())
                    .filter(|run_id| !run_id.is_empty())
                {
                    Some(run_id) => builder.header(
                        OPENCODE_SESSION_HEADER,
                        crate::provider::codex::run_cache_affinity(run_id),
                    ),
                    None => builder,
                }
            }
            Self::Neuralwatt => builder.header(NEURALWATT_TOOLS_OPT_OUT_HEADER, "true"),
        }
    }
}

/// Output limit parameter supported by the selected provider client.
pub(crate) enum OutputLimitField {
    MaxTokens,
    MaxCompletionTokens,
}

impl OutputLimitField {
    pub(crate) fn for_compatible_endpoint(base_url: &str) -> Self {
        if reqwest::Url::parse(base_url).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str() == Some("api.openai.com")
                && url.port_or_known_default() == Some(443)
        }) {
            Self::MaxCompletionTokens
        } else {
            Self::MaxTokens
        }
    }
}

/// Chat Completions の送受信処理を構築する内部設定。
pub(crate) struct ChatCompletionsConfig {
    pub(crate) output_limit_field: OutputLimitField,
    /// API のベース URL。
    pub(crate) base_url: String,
    /// usage イベントに記録するプロバイダ識別子。
    pub(crate) provider_label: String,
    /// 非ストリーミングリクエスト全体のタイムアウト。
    pub(crate) timeout: Duration,
    /// usage イベントの発行先。
    pub(crate) event_bus: Option<Arc<EventBus>>,
    /// 観測イベントへ記録する provider profile。
    pub(crate) profile: Option<String>,
    /// 通常 Chat に付ける provider 固有ヘッダー。
    pub(crate) headers: ChatHeaders,
    /// モデル ID ごとの `reasoning_replay` 上書き。生成した応答の印にだけ効く。
    pub(crate) reasoning_replay: BTreeMap<String, ReasoningReplay>,
}

/// OpenAI Chat Completions wire 形式の HTTP クライアント。
pub(crate) struct ChatCompletionsClient {
    headers: ChatHeaders,
    output_limit_field: OutputLimitField,
    http: reqwest::Client,
    endpoint: String,
    provider_label: String,
    timeout: Duration,
    event_bus: Option<Arc<EventBus>>,
    pub(crate) profile: Option<String>,
    pub(crate) reasoning_replay: BTreeMap<String, ReasoningReplay>,
}

impl ChatCompletionsClient {
    /// 共通設定から HTTP クライアントを構築する。
    ///
    /// # Errors
    /// reqwest クライアントの構築に失敗した場合 [`ProviderError`] を返す。
    pub(crate) fn new(config: ChatCompletionsConfig) -> Result<Self, ProviderError> {
        // A hosted gateway receives an API key it must never hand to a redirect target.
        let http = if config.headers == ChatHeaders::Generic {
            build_http_client(None)?
        } else {
            build_http_client_without_redirects(None)?
        };
        Ok(Self {
            http,
            output_limit_field: config.output_limit_field,
            endpoint: format!("{}/chat/completions", config.base_url.trim_end_matches('/')),
            provider_label: config.provider_label,
            timeout: config.timeout,
            event_bus: config.event_bus,
            profile: config.profile,
            headers: config.headers,
            reasoning_replay: config.reasoning_replay,
        })
    }

    /// Record on the reasoning of a response this client produced which model generated it and
    /// the decision in force now.
    fn mark(&self, message: &mut Message, model: &str) {
        let decision = decide(self.reasoning_replay.get(model).copied(), model);
        mark(message, model, decision);
    }

    /// An error leaving a hosted gateway's route keeps its meaning but not its text.
    fn surface(&self, error: ProviderError) -> ProviderError {
        if self.headers == ChatHeaders::Generic {
            error
        } else {
            redact_gateway_error(error)
        }
    }

    pub(crate) fn wire_request(&self, request: &ChatRequest, streaming: bool) -> WireChatRequest {
        let mut wire = to_wire_request(request, streaming);
        if matches!(
            self.output_limit_field,
            OutputLimitField::MaxCompletionTokens
        ) {
            wire.max_completion_tokens = wire.max_tokens.take();
        }
        wire
    }

    /// 非ストリーミング Chat Completions を送信する。
    ///
    /// usage は HTTP ステータス成功・ボディ読み取り・JSON パース・canonical
    /// 変換のすべてが成功した後にちょうど 1 回だけ発行する。どのエラー経路も
    /// 発行前に return するため、失敗した attempt の usage 発行件数は 0 に
    /// なる。このメソッドが非ストリーミング経路で唯一の usage 発行地点である。
    ///
    /// # Errors
    /// 送信、HTTP応答、JSON解析、canonical変換に失敗した場合 [`ProviderError`] を返す。
    pub(crate) async fn send(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        crate::message::video::check_unsupported(request)?;
        let model = request.model.clone();
        let wire_request = self.wire_request(request, false);
        let mut observer = AttemptObserver::new(
            self.event_bus.clone(),
            self.provider_label.clone(),
            self.profile.clone(),
            CHAT_COMPLETIONS_PROTOCOL,
            model.clone(),
            false,
            request.observation.clone(),
        )
        .with_service_tier(request.service_tier)
        .with_reasoning_effort(wire_request.reasoning_effort.as_deref())
        .with_cache_observation(&wire_request)
        .with_known_secret(&auth.api_key);
        let request = self
            .headers
            .apply(
                self.http.post(&self.endpoint).bearer_auth(&auth.api_key),
                request.observation.as_ref(),
            )
            .json(&wire_request)
            .timeout(self.timeout)
            .build()
            .map_err(|error| self.surface(map_request_error(error)))?;
        observer.emit_started();
        let response = self
            .http
            .execute(request)
            .await
            .map_err(|error| self.surface(map_request_error(error)))
            .inspect_err(|error| {
                observer.emit_failed(error);
            })?;
        if !response.status().is_success() {
            let error = self.surface(map_response_error(response).await);
            observer.emit_failed(&error);
            return Err(error);
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|error| self.surface(map_request_error(error)))
            .inspect_err(|error| {
                observer.emit_failed(error);
            })?;
        let wire_response: WireChatResponse = serde_json::from_slice(&bytes)
            .map_err(|error| {
                self.surface(ProviderError::InvalidJson {
                    detail: format!("OpenAI response の解析に失敗しました: {error}"),
                })
            })
            .inspect_err(|error| {
                observer.emit_failed(error);
            })?;
        // A hosted gateway (OpenCode Go, Neuralwatt) may answer without a usage block; that
        // is a success whose usage is unreported, not a failure and not a measured zero.
        let mut wire_response = wire_response;
        let unreported = self.headers != ChatHeaders::Generic && wire_response.usage.is_none();
        if unreported {
            wire_response.usage = Some(WireUsage {
                prompt_tokens: 0,
                completion_tokens: 0,
                total_tokens: None,
                prompt_tokens_details: None,
                cached_tokens: None,
                completion_tokens_details: None,
            });
        }
        let mut response = from_wire_response(&wire_response)
            .map_err(|error| self.surface(error))
            .inspect_err(|error| {
                observer.emit_failed(error);
            })?;
        response.usage_reported = !unreported;
        self.mark(&mut response.message, &model);
        if response.usage_reported {
            UsageEmitter::new(self.event_bus.clone(), self.provider_label.clone())
                .emit_usage(&model, &response.usage);
        } else {
            // Neither a usage event nor a cache observation for a placeholder usage.
            observer.mark_usage_missing();
        }
        observer.emit_completed(&response.usage, response.finish_reason.clone());
        Ok(response)
    }

    /// Chat Completions SSE を canonical 差分ストリームへ変換する。
    ///
    /// ストリーミングの usage 発行は SSE 完了ポンプ ([`adapt_sse_stream`]) が
    /// 担う。このメソッド自体は usage を発行せず、Err を返した場合はその
    /// attempt の usage 発行件数は 0 になる。
    ///
    /// # Errors
    /// リクエスト送信またはHTTP応答に失敗した場合 [`ProviderError`] を返す。
    pub(crate) async fn stream<I>(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
        interpreter: I,
    ) -> Result<DeltaStream, ProviderError>
    where
        I: WireStreamInterpreter + 'static,
    {
        crate::message::video::check_unsupported(request)?;
        let model = request.model.clone();
        let wire_request = self.wire_request(request, true);
        let mut observer = AttemptObserver::new(
            self.event_bus.clone(),
            self.provider_label.clone(),
            self.profile.clone(),
            CHAT_COMPLETIONS_PROTOCOL,
            model.clone(),
            true,
            request.observation.clone(),
        )
        .with_service_tier(request.service_tier)
        .with_reasoning_effort(wire_request.reasoning_effort.as_deref())
        .with_cache_observation(&wire_request)
        .with_known_secret(&auth.api_key);
        let request = self
            .headers
            .apply(
                self.http.post(&self.endpoint).bearer_auth(&auth.api_key),
                request.observation.as_ref(),
            )
            .json(&wire_request)
            .build()
            .map_err(|error| self.surface(map_request_error(error)))?;
        observer.emit_started();
        let response = self
            .http
            .execute(request)
            .await
            .map_err(|error| self.surface(map_request_error(error)))
            .inspect_err(|error| {
                observer.emit_failed(error);
            })?;
        if !response.status().is_success() {
            let error = self.surface(map_response_error(response).await);
            observer.emit_failed(&error);
            return Err(error);
        }
        let gateway = self.headers != ChatHeaders::Generic;
        let decision = decide(self.reasoning_replay.get(&model).copied(), &model);
        let marked_model = model.clone();
        let stream = adapt_sse_stream_with_errors(
            response.bytes_stream().map(move |chunk| {
                chunk.map_err(map_request_error).map_err(|error| {
                    if gateway {
                        redact_gateway_error(error)
                    } else {
                        error
                    }
                })
            }),
            interpreter,
            UsageEmitter::new(self.event_bus.clone(), self.provider_label.clone()),
            model,
            observer,
        );
        Ok(Box::pin(stream.map(move |event| {
            event.map(|mut event| {
                if let StreamEvent::Completed { response } = &mut event {
                    mark(&mut response.message, &marked_model, decision);
                }
                event
            })
        })))
    }
}
