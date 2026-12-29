//! Codex subscription backend の provider client を提供します。

mod compaction;
mod rejection;
mod web_search;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use event_bus::EventBus;
use futures_util::StreamExt;
use uuid::Uuid;

use self::rejection::Rejection;
use super::siwc::{SiwcAccess, SiwcAccount, SiwcError};
use crate::auth::ProviderAuth;
use crate::client::ProviderClient;
use crate::error::ProviderError;
use crate::http::stream::adapt_sse_stream;
use crate::http::{
    UsageEmitter, build_http_client, build_http_client_with_read_timeout, map_request_error,
};
use crate::message::{ChatRequest, ChatResponse, ProviderCapabilities};
use crate::models::{CodexModelCapabilities, CodexModelInfo};
use crate::observe::AttemptObserver;
use crate::stream::{DeltaStream, StreamEvent};
use crate::wire::codex::{CodexResponsesRequest, CodexStreamInterpreter};

/// Where Codex inference and the model catalog are sent. The profile's `base_url` is never used.
pub const CODEX_API_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const COMPACTION_TIMEOUT: Duration = Duration::from_secs(600);
const COMPACTION_READ_TIMEOUT: Duration = Duration::from_secs(300);
const PROVIDER_LABEL: &str = "openai-codex";
const PROTOCOL: &str = "openai-codex-responses";
const ORIGINATOR: &str = "evorch";

/// The run an observed request belongs to; an empty ID names no run.
fn run_id_of(observation: Option<&crate::message::ObservationContext>) -> Option<&str> {
    observation
        .map(|context| context.run_id.as_str())
        .filter(|run_id| !run_id.is_empty())
}

/// The prompt-cache affinity key of a run. Run IDs are ULIDs, not UUIDs, so the UUID is a v5
/// over the run ID text: the same run always gets the same value, in every request, resend
/// and compaction, with no stored state.
pub fn run_derived_id(run_id: &str) -> String {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, run_id.as_bytes()).to_string()
}

/// A request that only names the model, for scopes of capabilities without a chat request.
fn scope_probe(model: &str) -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: model.to_owned(),
        messages: Vec::new(),
        tools: Vec::new(),
        temperature: None,
        max_tokens: None,
        reasoning_effort: None,
        service_tier: None,
        access_program: None,
        output_schema: None,
        observation: None,
    }
}

/// The resend after a recovery was rejected too: the answer is final (no further refresh or
/// resend). A refusal with a ChatGPT plan code keeps that code; any other body is reported as a
/// fixed error, never the remote text, which would reach observation and logs.
async fn reject_second_unauthorized(
    response: reqwest::Response,
    observer: &mut AttemptObserver,
) -> Result<reqwest::Response, ProviderError> {
    if response.status() != reqwest::StatusCode::UNAUTHORIZED {
        return Ok(response);
    }
    let error = match Rejection::read(response).await.subscription() {
        Some(failure) => ProviderError::Subscription(Box::new(failure)),
        None => ProviderError::Http {
            status: 401,
            body: "Codex rejected the refreshed credentials".into(),
        },
    };
    observer.emit_failed(&error);
    Err(error)
}

/// Error categories deliberately exclude remote bodies, URLs, and credentials.
fn catalog_failure(error: &ProviderError) -> String {
    if let Some(status) = error.status() {
        return format!("http_{status}");
    }
    match error {
        ProviderError::Timeout => "timeout",
        ProviderError::Transport { .. } => "transport",
        ProviderError::InvalidJson { .. } => "invalid_json",
        _ => "other",
    }
    .into()
}

/// Immutable wire snapshot. A discovery failure alone does not establish it.
#[derive(Clone)]
struct CatalogOutcome {
    models: Result<Vec<CodexModelInfo>, ProviderError>,
}

impl CatalogOutcome {
    fn capabilities(&self, model: &str) -> Option<CodexModelCapabilities> {
        self.info(model).map(|info| info.capabilities.clone())
    }

    fn info(&self, model: &str) -> Option<&CodexModelInfo> {
        self.models
            .as_ref()
            .ok()?
            .iter()
            .find(|info| info.slug == model)
    }
}

#[derive(Clone, Copy)]
enum ResponseMode {
    Streaming,
    NonStreaming,
    Compaction,
}

/// The responses endpoint under `base_url`.
fn resolve_endpoint(base_url: &str) -> String {
    format!("{}/responses", base_url.trim_end_matches('/'))
}

/// Codex subscription backend client の設定。
#[derive(Clone)]
pub struct CodexConfig {
    /// Where requests go. Only tests change it; the factory never reads it from a profile.
    pub base_url: String,
    /// 通常の非ストリーミング生成と web search のリクエスト全体のタイムアウト。
    pub timeout: Duration,
    /// usage と attempt 観測イベントの発行先。
    pub event_bus: Option<Arc<EventBus>>,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            base_url: CODEX_API_BASE_URL.to_string(),
            timeout: DEFAULT_TIMEOUT,
            event_bus: None,
        }
    }
}

/// Codex subscription backend を canonical provider 契約へ接続します。
pub struct CodexClient {
    http_client: reqwest::Client,
    /// Compaction は通常生成より長い無応答期限と、本文受信までの全体期限を使う。
    compaction_http_client: reqwest::Client,
    endpoint: String,
    /// The base URL shared with `endpoint`; catalog discovery appends `/models` to it.
    catalog_base_url: String,
    timeout: Duration,
    event_bus: Option<Arc<EventBus>>,
    profile: Option<String>,
    account: Arc<SiwcAccount>,
    /// Once established, wire capabilities never change under a sent prefix.
    catalog: std::sync::OnceLock<Arc<CatalogOutcome>>,
    /// First nonempty listing, including recovery after wire fixed legacy fallback.
    discovery: std::sync::OnceLock<Arc<CatalogOutcome>>,
    catalog_gate: tokio::sync::Mutex<()>,
    catalog_cache: Arc<crate::CodexCatalogCache>,
    /// Test-only: bounds what this client may send. Never set in a product build.
    #[cfg(feature = "test-support")]
    live_send_limit: Option<Arc<super::live_send_limit::LiveSendLimit>>,
}

impl CodexClient {
    /// 設定と SIWC アカウントから client を構築します。
    ///
    /// # Errors
    /// HTTP client を構築できない場合に返します。
    pub fn new(config: CodexConfig, account: Arc<SiwcAccount>) -> Result<Self, ProviderError> {
        crate::responses_replay::validate_endpoint(&config.base_url)?;
        let endpoint = resolve_endpoint(&config.base_url);
        Ok(Self {
            http_client: build_http_client(None)?,
            compaction_http_client: build_http_client_with_read_timeout(
                Some(COMPACTION_TIMEOUT),
                COMPACTION_READ_TIMEOUT,
            )?,
            catalog_base_url: config.base_url.trim_end_matches('/').to_owned(),
            endpoint,
            timeout: config.timeout,
            event_bus: config.event_bus,
            profile: None,
            account,
            catalog: std::sync::OnceLock::new(),
            discovery: std::sync::OnceLock::new(),
            catalog_gate: tokio::sync::Mutex::new(()),
            catalog_cache: crate::default_codex_catalog_cache(),
            #[cfg(feature = "test-support")]
            live_send_limit: None,
        })
    }

    /// Sends every Responses request through `limit`'s single-use slots.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn with_live_send_limit(
        mut self,
        limit: Arc<super::live_send_limit::LiveSendLimit>,
    ) -> Self {
        self.live_send_limit = Some(limit);
        self
    }

    /// Associates telemetry with the configured profile without changing the wire request.
    pub fn with_profile(mut self, profile: impl Into<String>) -> Self {
        self.profile = Some(profile.into());
        self
    }

    /// Selects an independent cache without changing configuration or the wire contract.
    pub fn with_catalog_cache(mut self, cache: Arc<crate::CodexCatalogCache>) -> Self {
        self.catalog_cache = cache;
        self
    }

    /// The cache identity; inspecting it does not read or mutate saved catalogs.
    pub fn catalog_cache(&self) -> &Arc<crate::CodexCatalogCache> {
        &self.catalog_cache
    }

    fn observer(&self, request: &ChatRequest, streaming: bool) -> AttemptObserver {
        AttemptObserver::new(
            self.event_bus.clone(),
            PROVIDER_LABEL,
            self.profile.clone(),
            PROTOCOL,
            request.model.clone(),
            streaming,
            request.observation.clone(),
        )
        .with_service_tier(request.service_tier)
        .with_access_program(request.access_program)
    }

    async fn execute(
        &self,
        request: &ChatRequest,
        streaming: bool,
    ) -> Result<DeltaStream, ProviderError> {
        crate::message::video::check_unsupported(request)?;
        if let Some(reason) = kimi_refusal(&request.model) {
            return Err(ProviderError::Request(reason.into()));
        }
        let token = self.authorize(request, streaming).await?;
        let scope = self.responses_scope(request, &token);
        let wire_request = self.scoped_wire_request(request, &scope).await?;
        let mut observer = self
            .observer(request, streaming)
            .with_reasoning_effort(wire_request.reasoning_effort())
            .with_cache_observation(&wire_request);
        let response = self
            .send_response(
                request,
                &wire_request,
                &token,
                if streaming {
                    ResponseMode::Streaming
                } else {
                    ResponseMode::NonStreaming
                },
                &mut observer,
            )
            .await?;
        // Pass the shared interpreter itself: a forwarding wrapper silently drops
        // defaulted hooks such as take_message/finalize_message.
        Ok(adapt_sse_stream(
            response.bytes_stream(),
            CodexStreamInterpreter::with_origin(scope),
            UsageEmitter::new(self.event_bus.clone(), PROVIDER_LABEL),
            request.model.clone(),
            observer,
        ))
    }

    fn responses_scope(
        &self,
        request: &ChatRequest,
        token: &SiwcAccess,
    ) -> crate::ResolvedResponsesScope {
        crate::ResolvedResponsesScope::resolve(
            request,
            crate::ResponsesDialect::Codex,
            self.profile.as_deref(),
            &self.endpoint,
            crate::ResponsesAccount::Codex {
                identity: token.scope_identity().to_owned(),
            },
        )
    }

    /// A token for one request. A stored record that cannot serve requests is reported as
    /// [`ProviderError::SignInRequired`] (and closed as a failed attempt so a person sees it).
    async fn authorize(
        &self,
        request: &ChatRequest,
        streaming: bool,
    ) -> Result<SiwcAccess, ProviderError> {
        match self.account_access().await {
            Ok(access) => Ok(access),
            Err(error) => {
                self.observer(request, streaming).emit_failed(&error);
                Err(error)
            }
        }
    }

    /// [`SiwcAccount::authorize`] with its failures mapped to provider errors.
    async fn account_access(&self) -> Result<SiwcAccess, ProviderError> {
        self.account
            .authorize()
            .await
            .map_err(|error| self.siwc_failure(&error))
    }

    /// A SIWC failure as the error a request reports. Nothing of the response is carried.
    fn siwc_failure(&self, error: &SiwcError) -> ProviderError {
        match error {
            SiwcError::ReauthRequired(_) => ProviderError::SignInRequired {
                profile: self.profile.clone(),
            },
            SiwcError::Timeout | SiwcError::LockTimeout => ProviderError::Timeout,
            SiwcError::StoreUnavailable | SiwcError::LockUnavailable | SiwcError::Superseded => {
                ProviderError::Transport {
                    message: "the credential store is unavailable; nothing was changed".into(),
                }
            }
            SiwcError::Transport => ProviderError::Transport {
                message: "the ChatGPT sign-in service could not be reached".into(),
            },
            SiwcError::Token { status, .. } => ProviderError::Http {
                status: *status,
                body: "the ChatGPT sign-in service refused the token refresh".into(),
            },
            _ => ProviderError::Request("the ChatGPT sign-in could not be refreshed".into()),
        }
    }

    /// The wire body of one request. The model's catalog capabilities decide its shape
    /// (Responses Lite, reasoning, verbosity, service tier); the immutable wire snapshot
    /// keeps that shape stable under an established prompt-cache prefix.
    async fn scoped_wire_request(
        &self,
        request: &ChatRequest,
        scope: &crate::ResolvedResponsesScope,
    ) -> Result<CodexResponsesRequest, ProviderError> {
        // A mismatched scope is refused before the catalog is read.
        crate::wire::responses::check_scope(request, crate::ResponsesDialect::Codex, scope)?;
        let codex_model = self.ensure_catalog().await?.capabilities(&request.model);
        crate::wire::responses::to_wire_request_with_scope(
            request,
            &crate::wire::responses::ResponsesRequestOptions {
                dialect: crate::ResponsesDialect::Codex,
                // One stable affinity key
                // per run, so every request of the run shares a cache namespace.
                prompt_cache_key: run_id_of(request.observation.as_ref()).map(run_derived_id),
                codex_model,
            },
            scope,
        )
    }

    /// Discovery retries failures/empty lists. Wire use freezes any outcome, including
    /// legacy fallback, while the first nonempty discovery also freezes capabilities.
    async fn catalog_outcome(&self, for_wire: bool) -> Result<Arc<CatalogOutcome>, ProviderError> {
        let _gate = self.catalog_gate.lock().await;
        let snapshot = if for_wire {
            self.catalog.get()
        } else {
            self.discovery.get()
        };
        if let Some(outcome) = snapshot {
            if !for_wire && outcome.models.is_ok() {
                self.emit_catalog_diagnostic(outcome, true, Duration::ZERO);
            }
            return Ok(outcome.clone());
        }
        // A missing session is not a catalog outcome and never establishes a snapshot.
        let token = self.account_access().await?;
        let started = std::time::Instant::now();
        let (models, cache_hit) = self
            .catalog_cache
            .fetch(
                &self.catalog_base_url,
                &ProviderAuth::new(token.bearer().to_owned()),
                token.scope_identity(),
            )
            .await;
        let outcome = Arc::new(CatalogOutcome { models });
        if !for_wire || outcome.models.is_err() {
            self.emit_catalog_diagnostic(&outcome, cache_hit, started.elapsed());
        }
        let nonempty = outcome.models.as_ref().is_ok_and(|m| !m.is_empty());
        if nonempty {
            let _ = self.discovery.set(outcome.clone());
        }
        if for_wire || nonempty {
            let _ = self.catalog.set(outcome.clone());
        }
        Ok(outcome)
    }

    async fn ensure_catalog(&self) -> Result<Arc<CatalogOutcome>, ProviderError> {
        self.catalog_outcome(true).await
    }

    fn emit_catalog_diagnostic(
        &self,
        outcome: &CatalogOutcome,
        cache_hit: bool,
        elapsed: Duration,
    ) {
        let Some(bus) = &self.event_bus else {
            return;
        };
        let failure = outcome.models.as_ref().err().map(catalog_failure);
        let count = outcome.models.as_ref().ok().map(Vec::len);
        bus.emit(event_bus::Event::new(event_bus::DiagnosticEvent {
            source: "providers::codex::catalog".into(),
            severity: if failure.is_some() {
                event_bus::DiagnosticSeverity::Warning
            } else {
                event_bus::DiagnosticSeverity::Info
            },
            code: event_bus::event::diagnostic_codes::PROVIDER_CATALOG_FETCH.into(),
            detail: format!(
                "profile={} catalog_cache_hit={cache_hit} catalog_result={} model_count={} elapsed_ms={}",
                self.profile.as_deref().unwrap_or("unknown"),
                failure.as_deref().unwrap_or("ok"),
                count.map_or_else(|| "unknown".into(), |n| n.to_string()),
                elapsed.as_millis(),
            ),
            run_id: None,
            thread_id: None,
            call_id: None,
        }));
    }
    /// 通常生成と公式 compaction の HTTP エラー処理。
    ///
    /// 401 は、本文の code を先に読む。ChatGPT plan の code を持つ拒否は回復せず、そのまま
    /// 返す。それ以外の 401 だけ、1 回 token を回復して同一 body で再送する。回復で登録が
    /// 変わった場合は、別 scope で送らず [`ProviderError::ResponsesScopeChanged`] を返す。
    async fn send_response(
        &self,
        request: &ChatRequest,
        wire_request: &CodexResponsesRequest,
        token: &SiwcAccess,
        mode: ResponseMode,
        observer: &mut AttemptObserver,
    ) -> Result<reqwest::Response, ProviderError> {
        let response = self
            .post_response_with_token(request, wire_request, token, mode, observer)
            .await?;
        if !response.status().is_success() {
            let error = Rejection::read(response).await.into_error();
            observer.emit_failed(&error);
            return Err(error);
        }
        Ok(response)
    }

    /// All Responses paths share the selected account, refresh manager and headers.
    /// Status interpretation belongs to the caller (hosted search sanitizes errors).
    async fn post_response(
        &self,
        scope_request: &ChatRequest,
        wire_request: &impl serde::Serialize,
        mode: ResponseMode,
        observer: &mut AttemptObserver,
    ) -> Result<reqwest::Response, ProviderError> {
        let token = self.account_access().await?;
        self.post_response_with_token(scope_request, wire_request, &token, mode, observer)
            .await
    }

    /// Sends once. A 401 is read first: a refusal that carries a ChatGPT plan code is final
    /// (no refresh, no resend, nothing erased); any other 401 triggers one recovery and a
    /// resend of the same wire body. A second 401 becomes a fixed error that carries no
    /// remote text.
    async fn post_response_with_token(
        &self,
        scope_request: &ChatRequest,
        wire_request: &impl serde::Serialize,
        token: &SiwcAccess,
        mode: ResponseMode,
        observer: &mut AttemptObserver,
    ) -> Result<reqwest::Response, ProviderError> {
        let session = run_id_of(scope_request.observation.as_ref()).map(run_derived_id);
        let response = self
            .post_response_once(wire_request, token, mode, session.as_deref(), observer)
            .await?;
        if response.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        let rejection = Rejection::read(response).await;
        if let Some(failure) = rejection.subscription() {
            let error = ProviderError::Subscription(Box::new(failure));
            observer.emit_failed(&error);
            return Err(error);
        }
        drop(rejection);
        let fresh = self
            .recover_unauthorized(scope_request, token, observer)
            .await?;
        let response = self
            .post_response_once(wire_request, &fresh, mode, session.as_deref(), observer)
            .await?;
        reject_second_unauthorized(response, observer).await
    }

    /// Closes the rejected attempt as an auth failure, recovers credentials, refuses
    /// a changed registration and opens the next attempt. Errors are returned without a
    /// second terminal event.
    async fn recover_unauthorized(
        &self,
        scope_request: &ChatRequest,
        rejected_token: &SiwcAccess,
        observer: &mut AttemptObserver,
    ) -> Result<SiwcAccess, ProviderError> {
        observer.emit_failed_auth(&ProviderError::Http {
            status: 401,
            body: "unauthorized; recovering credentials".into(),
        });
        let fresh = self
            .account
            .recover_unauthorized(rejected_token)
            .await
            .map_err(|error| self.siwc_failure(&error))?;
        if fresh.scope_identity() != rejected_token.scope_identity() {
            return Err(ProviderError::ResponsesScopeChanged {
                actual: Box::new(self.responses_scope(scope_request, &fresh)),
            });
        }
        observer.restart_attempt();
        Ok(fresh)
    }

    async fn post_response_once(
        &self,
        wire_request: &impl serde::Serialize,
        token: &SiwcAccess,
        mode: ResponseMode,
        session: Option<&str>,
        observer: &mut AttemptObserver,
    ) -> Result<reqwest::Response, ProviderError> {
        let http_client = match mode {
            ResponseMode::Compaction => &self.compaction_http_client,
            ResponseMode::Streaming | ResponseMode::NonStreaming => &self.http_client,
        };
        let mut builder = self
            .authenticated_request_with_token(http_client, &self.endpoint, token)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&wire_request);
        // The backend reads its prompt cache only when these two headers accompany the body's
        // `prompt_cache_key`. They carry the run's cache affinity value, so they are the same in
        // every request, resend and compaction of a run; a request that belongs to no run
        // carries neither.
        if let Some(session) = session {
            builder = builder
                .header("session-id", session)
                .header("thread-id", session);
        }
        if matches!(mode, ResponseMode::NonStreaming) {
            builder = builder.timeout(self.timeout);
        }
        let http_request = builder.build().map_err(map_request_error)?;
        #[cfg(feature = "test-support")]
        if let Some(limit) = &self.live_send_limit {
            return super::live_send_limit::send(limit, http_request, observer).await;
        }
        observer.emit_started();
        let response = http_client
            .execute(http_request)
            .await
            .map_err(map_request_error)
            .inspect_err(|error| observer.emit_failed(error))?;
        Ok(response)
    }

    /// The headers every Responses request carries. `x-client-request-id` is new for each
    /// HTTP request; the cache affinity key travels in the body (`prompt_cache_key`).
    fn authenticated_request_with_token(
        &self,
        http: &reqwest::Client,
        endpoint: &str,
        token: &SiwcAccess,
    ) -> reqwest::RequestBuilder {
        http.post(endpoint)
            .bearer_auth(token.bearer())
            .header("originator", ORIGINATOR)
            .header(
                reqwest::header::USER_AGENT,
                concat!("evorch/", env!("CARGO_PKG_VERSION")),
            )
            .header("x-client-request-id", Uuid::new_v4().to_string())
    }
}

/// Why a Kimi or Moonshot model cannot be served by Codex reasoning summaries, shared by the
/// send and [`ProviderClient::generation_refusal`].
fn kimi_refusal(model: &str) -> Option<&'static str> {
    let model_name = model.rsplit('/').next().unwrap_or_default();
    ["kimi", "moonshot"]
        .iter()
        .any(|prefix| {
            model_name
                .get(..prefix.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        })
        .then_some(
            "Kimi full thinking requires an openai-compatible or kimi-subscription provider using openai-completions, not Codex reasoning summaries",
        )
}

/// `ProviderAuth` は使用せず、セッションの token bundle から認証します。
#[async_trait]
impl ProviderClient for CodexClient {
    fn generation_refusal(&self, request: &ChatRequest) -> Option<String> {
        kimi_refusal(&request.model).map(str::to_owned)
    }

    /// A Responses Lite model moves its tools into the input and the server's handling of
    /// `tool_choice: none` there is unverified, so such a model cannot serve a request that
    /// forbids tool calls.
    async fn supports_tool_choice_none(&self, request: &ChatRequest) -> bool {
        match self.ensure_catalog().await {
            Ok(catalog) => !catalog
                .capabilities(&request.model)
                .is_some_and(|capabilities| capabilities.use_responses_lite),
            Err(_) => true,
        }
    }

    async fn attribute_refusal(
        &self,
        _: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<Option<String>, ProviderError> {
        if request.service_tier.is_none() && request.access_program.is_none() {
            return Ok(None);
        }
        let catalog = self.ensure_catalog().await?;
        Ok(catalog
            .info(&request.model)
            .and_then(|info| info.attribute_refusal(request.service_tier, request.access_program)))
    }

    async fn resolve_responses_scope(
        &self,
        _: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<Option<crate::ResolvedResponsesScope>, ProviderError> {
        let token = self.account_access().await?;
        Ok(Some(self.responses_scope(request, &token)))
    }
    /// Discovery goes through the request session so an idle profile refreshes its token,
    /// and uses the client version its requests send.
    async fn list_models(&self, auth: &ProviderAuth) -> Result<Option<Vec<String>>, ProviderError> {
        Ok(self.list_model_catalog(auth).await?.map(|models| {
            models
                .into_iter()
                .filter(|model| model.listed)
                .map(|model| model.slug)
                .collect::<Vec<_>>()
        }))
    }

    /// The same listing as `list_models`, through the same session, cache and snapshot.
    async fn list_model_catalog(
        &self,
        _: &ProviderAuth,
    ) -> Result<Option<Vec<crate::CodexModelInfo>>, ProviderError> {
        let outcome = self.catalog_outcome(false).await?;
        outcome
            .models
            .as_ref()
            .map(|models| Some(models.clone()))
            .map_err(|error| match error.clone() {
                ProviderError::Http { status, .. } => ProviderError::Http {
                    status,
                    body: "catalog verification failed".into(),
                },
                ProviderError::Request(_) | ProviderError::Transport { .. } => {
                    ProviderError::Request("catalog verification failed (transport/auth)".into())
                }
                ProviderError::InvalidJson { .. } => ProviderError::InvalidJson {
                    detail: "catalog verification failed".into(),
                },
                other => other,
            })
    }

    fn hosted_web_search(&self) -> Option<&dyn crate::HostedWebSearch> {
        Some(self)
    }

    fn compactor(&self) -> Option<&dyn crate::Compactor> {
        Some(self)
    }

    fn supports_structured_output(&self) -> bool {
        true
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            streaming: true,
            tool_use: true,
            reasoning: true,
        }
    }

    async fn send(
        &self,
        _auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError> {
        let mut stream = self.execute(request, false).await?;
        while let Some(event) = stream.next().await {
            if let StreamEvent::Completed { response } = event? {
                return Ok(response);
            }
        }
        Err(ProviderError::Request(
            "codex response ended without completion".to_string(),
        ))
    }

    async fn stream(
        &self,
        _auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError> {
        self.execute(request, true).await
    }
}

#[cfg(test)]
mod tests {
    use super::{CODEX_API_BASE_URL, kimi_refusal, resolve_endpoint};

    // Frozen copy of the refusal as it was before the capability table (#1992).
    fn legacy_kimi_refusal(model: &str) -> Option<&'static str> {
        let model_name = model.rsplit('/').next().unwrap_or_default();
        ["kimi", "moonshot"]
            .iter()
            .any(|prefix| {
                model_name
                    .get(..prefix.len())
                    .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
            })
            .then_some(
                "Kimi full thinking requires an openai-compatible or kimi-subscription provider using openai-completions, not Codex reasoning summaries",
            )
    }

    #[test]
    fn codex_refuses_the_models_the_frozen_rule_refused() {
        for model in crate::model_id_corpus::model_ids() {
            assert_eq!(kimi_refusal(model), legacy_kimi_refusal(model), "{model:?}");
        }
    }

    // Given: the fixed base / When: the endpoint is resolved / Then: it is the OpenAI API responses URL
    #[test]
    fn the_fixed_base_resolves_to_the_responses_endpoint() {
        assert_eq!(
            resolve_endpoint(CODEX_API_BASE_URL),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            resolve_endpoint("http://127.0.0.1:1/v1/"),
            "http://127.0.0.1:1/v1/responses"
        );
    }
}
