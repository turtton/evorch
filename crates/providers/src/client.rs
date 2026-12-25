//! provider クライアントの共通抽象を提供します。

use async_trait::async_trait;

use crate::auth::ProviderAuth;
use crate::error::ProviderError;
use crate::message::{ChatRequest, ChatResponse, ProviderCapabilities};
use crate::stream::DeltaStream;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelDisplayName {
    pub id: String,
    pub display_name: Option<String>,
}

/// Why a client cannot serve a run until the user sets it up. A run that would use such a client
/// is refused before it starts, and the refusal is not a transient failure: nothing will change
/// until the user acts, so it is never retried and never moved to another member (a role chain
/// alone passes by such a member before anything is sent to it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupProblem {
    /// What the user is told, with what to do.
    pub reason: String,
}

/// What a side question knows of the conversation it is asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SideQuestion {
    /// The request the run last sent has been answered and adopted, so the question is about the
    /// whole conversation. Otherwise the run's turn is still going and the question is answered
    /// from the last position the run confirmed.
    pub settled: bool,
}

/// 全プロバイダ実装が従うチャット完了クライアントの抽象。
///
/// 実装は `Box<dyn ProviderClient>` として扱えるよう dyn 互換でなければ
/// ならない (コンパイル時検証は本モジュール末尾の定数アサーションが担う)。
/// 認証情報は各メソッドの引数としてリクエストごとに注入され、
/// クライアントの状態として保持しない。
/// Staging of a candidate session for a host-summary boundary (ADR 0048 b2), before the host commits
/// the checkpoint it replaces the history with.
#[async_trait]
pub trait SummaryBoundaryHost: Send + Sync {
    /// Verifies that the run's session holds exactly `before` (the host conversation before the
    /// checkpoint, without its instructions) and that `request` (the next request, carrying the
    /// conversation after the checkpoint) can be delivered to a session that holds nothing;
    /// stops the old session kill-first and confirms it gone; and starts a candidate on a new ID
    /// that holds the run's slot. Nothing is sent to the candidate. A refusal before the old
    /// session is stopped leaves it as it was.
    ///
    /// # Errors
    /// The boundary is not a compaction of this run, the old session or its record does not match
    /// `before`, or the candidate could not be started.
    async fn stage_summary_boundary(
        &self,
        request: &ChatRequest,
        before: &[crate::Message],
        boundary: &crate::sdk_boundary::SdkBoundary,
    ) -> Result<crate::provider::claude_agent_sdk::StagedCandidate, ProviderError>;

    /// [`Self::stage_summary_boundary`] for a session that waits on the results of its last tool
    /// batch: the batch is the last message of the conversation the session holds, and `before`
    /// may carry some or all of its results after it. The session is stopped kill-first (the
    /// calls are neither answered nor failed), and its record says the old copy cannot resume,
    /// so the run goes on only by completing this boundary (a restage of the same checkpoint,
    /// cut and projection). `request` carries the conversation the new session starts from,
    /// without that batch: its results reach the new session in the request that follows (B),
    /// drawn by the host, never by the provider.
    ///
    /// # Errors
    /// As [`Self::stage_summary_boundary`], and the boundary record of the run refuses it.
    async fn stage_summary_boundary_over_open_batch(
        &self,
        request: &ChatRequest,
        before: &[crate::Message],
        boundary: &crate::sdk_boundary::SdkBoundary,
    ) -> Result<crate::provider::claude_agent_sdk::StagedCandidate, ProviderError>;

    /// What the saved record of a restarted run is, before anything is staged: `Some` only for
    /// a transcript copy that is truly missing or was written by another SDK, Claude Code or
    /// Node and nothing else differing, the two findings a restart's host summary replaces (and
    /// a tool catalog that differs with nothing to prove why, when the boundary is an
    /// unactivated restore, or beside the restart's finding for a planned or cold restart).
    /// Every other judgement (resumable, refused, a live session) is `None`: the run's request
    /// delivers it as before. Nothing is started, stopped or written.
    ///
    /// # Errors
    /// The request is not a run's agent request, or another request of the run holds its slot.
    async fn restart_summary_finding(
        &self,
        _request: &ChatRequest,
        _before: &[crate::Message],
        _boundary: &crate::sdk_boundary::SdkBoundary,
    ) -> Result<Option<crate::sdk_boundary::Finding>, ProviderError> {
        Ok(None)
    }

    /// Whether a role-chain member switch of the run is one a summary follows: `request` is the
    /// next request, routed to the member `boundary` names, and `before` the host conversation
    /// (without its instructions) as the run holds it. True only when the run's last ordinary
    /// request was refused for certain by this process (nothing of an answer was seen) and its
    /// session was then confirmed gone, so that the SDK's copy holds input the host never
    /// confirmed and the model did nothing for it; everything else a resume is judged on holds.
    /// False means there is no evidence of such a refusal, and the switch goes on as it did: in
    /// place on a completed copy, or refused. Nothing is started, stopped or written.
    ///
    /// # Errors
    /// The request is not a run's agent request, the boundary is another run's, or another request
    /// of the run is in flight; or this process did see the run's request refused for certain and
    /// its session gone, but the old copy cannot take a summary (it is not the confirmed position
    /// without an answer the host did not receive, or its record is not the one the refusal left):
    /// the run stops with that reason and its old session is never resumed.
    async fn member_summary_grounded(
        &self,
        request: &ChatRequest,
        before: &[crate::Message],
        boundary: &crate::sdk_boundary::SdkBoundary,
    ) -> Result<bool, ProviderError>;
}

/// What a provider hands out to hold a launch: the proof that a request was prepared for one (a
/// marker of the run), and the place a launch takes. The caller can only keep them and give them
/// back to the client that made them; dropping one gives it back.
#[doc(hidden)]
pub struct LaunchPart(Box<dyn std::any::Any + Send + Sync>);

impl LaunchPart {
    /// Wraps what the provider holds. Providers and tests only.
    #[doc(hidden)]
    pub fn new<T: std::any::Any + Send + Sync>(value: T) -> Self {
        Self(Box::new(value))
    }

    /// The value this was made from, or `self` when it is another type.
    ///
    /// # Errors
    /// The part holds another type.
    #[doc(hidden)]
    pub fn into_inner<T: std::any::Any + Send + Sync>(self) -> Result<T, Self> {
        self.0.downcast::<T>().map(|value| *value).map_err(Self)
    }
}

impl std::fmt::Debug for LaunchPart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LaunchPart")
    }
}

/// The proof that a request was prepared for a launch: it keeps every other take of the run's
/// session out until it is used or dropped.
pub type PrepareGuard = LaunchPart;
/// A place a launch takes.
pub type LaunchPlace = LaunchPart;

/// A prepared request together with the place it launches on.
#[derive(Debug)]
pub struct PreparedLaunch {
    pub guard: PrepareGuard,
    pub place: LaunchPlace,
}

/// A queued launch: it waits for its place, and leaves the queue when it is withdrawn or dropped.
#[doc(hidden)]
pub trait QueuedLaunch: Send {
    /// Waits for the place.
    ///
    /// # Errors
    /// The reason the queue gave up on the request (a stall). The text is shown to the user.
    fn wait(&mut self) -> futures_core::future::BoxFuture<'_, Result<LaunchPlace, String>>;

    /// Leaves the queue if the place was not granted yet: true. A granted place stays this
    /// launch's and gives false; the next [`Self::wait`] returns it.
    fn withdraw(&mut self) -> bool;
}

/// A place in the line for a resident SDK session.
pub struct LaunchTicket(Box<dyn QueuedLaunch>);

impl LaunchTicket {
    #[doc(hidden)]
    pub fn new(queued: impl QueuedLaunch + 'static) -> Self {
        Self(Box::new(queued))
    }

    /// Waits for the place.
    ///
    /// # Errors
    /// The reason the queue gave up on the request.
    pub async fn wait(&mut self) -> Result<LaunchPlace, String> {
        self.0.wait().await
    }

    /// Leaves the line while the place was not granted: true. False once it was granted.
    pub fn withdraw(&mut self) -> bool {
        self.0.withdraw()
    }
}

impl std::fmt::Debug for LaunchTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LaunchTicket")
    }
}

/// What a client decided for a run's request that needs a new or resumed session.
#[derive(Debug)]
pub enum LaunchAdmission {
    /// A place was free and nobody waited.
    Admitted(LaunchPlace),
    /// The table is full: the request waits in line.
    Queued(LaunchTicket),
}

/// The resident SDK backend's admission of a run's request that has to start or resume a
/// session. `None` from [`ProviderClient::resident_launch_host`] for every other provider.
#[async_trait]
pub trait ResidentLaunchHost: Send + Sync {
    /// Marks the run as being prepared for a launch, when it has no session slot of its own and
    /// none is being prepared or ended: then every other take of the run is refused until the
    /// guard is used or dropped. `None` for a run that is idle, busy, stopping or deleted, or
    /// that holds a handed-over place; the request then takes today's path (a single try).
    fn prepare_launch(&self, run_id: &str) -> Option<PrepareGuard>;

    /// Takes a place for `run_id` or queues it, in one step.
    fn admit_or_queue(&self, run_id: &str) -> LaunchAdmission;

    /// [`Self::admit_or_queue`] for a restart summary (EX-1): a queued entry never stalls. It
    /// leaves the line with a place, or when it is withdrawn or dropped. The default is
    /// [`Self::admit_or_queue`].
    #[doc(hidden)]
    fn admit_or_queue_unbounded(&self, run_id: &str) -> LaunchAdmission {
        self.admit_or_queue(run_id)
    }

    /// [`SummaryBoundaryHost::stage_summary_boundary`] for a restart summary that was prepared and
    /// has its place: the candidate launches on `launch`'s place instead of a single try, and
    /// only a boundary that carries a restart fact of the same run is accepted. A refusal gives
    /// the place back. The default refuses.
    ///
    /// # Errors
    /// As [`SummaryBoundaryHost::stage_summary_boundary`], and the launch was prepared for
    /// another run or by another client, or the boundary carries no restart fact.
    #[doc(hidden)]
    async fn stage_summary_placed(
        &self,
        _request: &ChatRequest,
        _before: &[crate::Message],
        _boundary: &crate::sdk_boundary::SdkBoundary,
        launch: PreparedLaunch,
    ) -> Result<crate::provider::claude_agent_sdk::StagedCandidate, ProviderError> {
        drop(launch);
        Err(ProviderError::Request(
            "this client does not stage a restart summary on a granted place".to_owned(),
        ))
    }

    /// [`ProviderClient::stream`] for a request that was prepared and has its place.
    ///
    /// # Errors
    /// As [`ProviderClient::stream`], and the launch was prepared for another run or by another
    /// client.
    async fn stream_placed(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
        launch: PreparedLaunch,
    ) -> Result<DeltaStream, ProviderError>;
}

#[async_trait]
pub trait ProviderClient: Send + Sync {
    /// Resolve a candidate scope. Send validates again against its own auth lease.
    async fn resolve_responses_scope(
        &self,
        _auth: &ProviderAuth,
        _request: &ChatRequest,
    ) -> Result<Option<crate::ResolvedResponsesScope>, ProviderError> {
        Ok(None)
    }
    /// Why the speed and Daybreak `request` names cannot be sent to this provider, judged from
    /// the wire's own catalog snapshot before any inference HTTP. `None` means they can be
    /// sent, including when the catalog says nothing about them. A provider with no catalog
    /// of these attributes never refuses.
    async fn attribute_refusal(
        &self,
        _auth: &ProviderAuth,
        _request: &ChatRequest,
    ) -> Result<Option<String>, ProviderError> {
        Ok(None)
    }
    /// Why this client would refuse `request` before sending anything because it cannot honour
    /// the model or generation settings, or `None`. Reads only `model`, `temperature`,
    /// `max_tokens` and `reasoning_effort` (and, for the Claude API-key backend, what it has
    /// already learnt of the model and the run's pin carried by `observation`); starts, reads
    /// and sends nothing, so the model's capabilities are only judged once fetched. The reason is the
    /// client's own text (never upstream content) and is shown to the user. It is exactly what
    /// the send refuses for these fields: a client answering `None` sends them as it does today.
    fn generation_refusal(&self, _request: &ChatRequest) -> Option<String> {
        None
    }
    /// Whether this client is set up to serve a run at all. A client that is not (the resident
    /// SDK backend of a profile that has no launch material) says why, so that the run is refused
    /// before anything is sent instead of failing as a request. Judged on every call and never
    /// kept: setting up changes the answer. Reads no credential and starts nothing.
    ///
    /// # Errors
    /// The user has to set the client up first.
    fn setup_readiness(&self) -> Result<(), SetupProblem> {
        Ok(())
    }

    /// Why this client, which failed to be built for its profile (a stand-in for one that could
    /// not start), refuses every request, or `None` when it is real or only needs the user to set
    /// it up (that is [`Self::setup_readiness`]). Judged before anything is sent so that a role
    /// chain can pass by the member; reads no credential and starts nothing. The text is the
    /// client's own, never upstream content.
    fn unavailable_reason(&self) -> Option<String> {
        None
    }

    /// Native authenticated discovery. `None` uses the legacy catalog adapter.
    async fn list_models(
        &self,
        _auth: &ProviderAuth,
    ) -> Result<Option<Vec<String>>, ProviderError> {
        Ok(None)
    }

    /// Native model discovery with optional display names. `None` falls back to
    /// [`Self::list_models`], for providers that advertise ids only.
    async fn list_models_with_display_names(
        &self,
        _auth: &ProviderAuth,
    ) -> Result<Option<Vec<ModelDisplayName>>, ProviderError> {
        Ok(None)
    }

    /// The same discovery as [`Self::list_models`], with what the catalog says about each
    /// model. `None` for a provider whose catalog carries nothing beyond ids.
    async fn list_model_catalog(
        &self,
        _auth: &ProviderAuth,
    ) -> Result<Option<Vec<crate::CodexModelInfo>>, ProviderError> {
        Ok(None)
    }

    /// Session-backed hosted web search, when the provider offers it.
    fn hosted_web_search(&self) -> Option<&dyn crate::HostedWebSearch> {
        None
    }

    /// Image generation/editing, separate from chat and its cache state.
    fn image_generation(&self) -> Option<&dyn crate::ImageGeneration> {
        None
    }

    /// 公式 compaction が利用可能な場合に専用境界を返します。
    fn compactor(&self) -> Option<&dyn crate::Compactor> {
        None
    }

    /// 公式 compaction の結果 ([`crate::ContentBlock::Compaction`]) を履歴として再送できるか。
    ///
    /// 既定では自前の [`ProviderClient::compactor`] を持つ wire だけが再送できる。
    /// それ以外の wire はこのブロックを捨てるかエラーにするため、送る前に要約し直す。
    fn replays_compaction(&self) -> bool {
        self.compactor().is_some()
    }

    /// The resident SDK backend's staging of a session for a host-summary boundary. `None` for every other
    /// provider: only a request actually served by that backend can have its history replaced once
    /// by a host checkpoint.
    fn summary_boundary_host(&self) -> Option<&dyn SummaryBoundaryHost> {
        None
    }

    /// The resident SDK backend's admission of a request that has to start or resume a session.
    /// `None` for every other provider.
    fn resident_launch_host(&self) -> Option<&dyn ResidentLaunchHost> {
        None
    }

    /// このクライアントが対応する機能フラグを返す。
    fn capabilities(&self) -> ProviderCapabilities;

    /// JSON Schema を wire に送信できるか。接続先・モデルの対応保証ではない。
    /// 未対応のサーバー応答は呼び出し元が判定して通常形式へ切り替える。
    fn supports_structured_output(&self) -> bool {
        false
    }

    /// Whether `ToolChoice::None` is honoured on the wire while the tool
    /// definitions stay in the request. A client that cannot promise this must
    /// not serve a request that forbids tool calls.
    async fn supports_tool_choice_none(&self, _request: &ChatRequest) -> bool {
        false
    }

    /// Whether a side question (`/btw`) is answered by [`Self::answer_side_question`]: a fork of
    /// the run's own session instead of a request that forbids tool calls. Only the SDK backend
    /// does (ADR 0048 §1).
    fn answers_side_questions_by_fork(&self) -> bool {
        false
    }

    /// Answers the last user message of `request` as a side question of the conversation before
    /// it, from a fork of the session that holds that conversation. The fork runs no tool and
    /// changes nothing of the run; a tool it asks for ends the question as a response that
    /// carries the call, which the caller refuses.
    ///
    /// # Errors
    /// The client does not answer side questions this way, or the conversation is not the one
    /// the session confirmed, or the fork could not be run.
    async fn answer_side_question(
        &self,
        _auth: &ProviderAuth,
        _request: &ChatRequest,
        _side: SideQuestion,
    ) -> Result<ChatResponse, ProviderError> {
        Err(ProviderError::Request(
            "this client does not answer side questions by a fork".to_owned(),
        ))
    }

    /// transport 系失敗の bounded retry 方針 (issue #108、retry 責務は provider 層)。
    fn retry_policy(&self) -> crate::retry::RetryPolicy {
        crate::retry::RetryPolicy::default()
    }

    /// 非ストリーミングのチャット完了を送信する。
    ///
    /// # Errors
    /// リクエスト送信または応答解析に失敗した場合 [`ProviderError`] を返す。
    async fn send(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<ChatResponse, ProviderError>;

    /// ストリーミングのチャット完了を開始し、差分イベント列を返す。
    ///
    /// # Errors
    /// リクエスト送信に失敗した場合 [`ProviderError`] を返す。
    /// ストリーム途中の失敗は [`DeltaStream`] のアイテムとして通知される。
    async fn stream(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
    ) -> Result<DeltaStream, ProviderError>;

    /// Delivers text/reasoning deltas live and returns the provider's accumulated response.
    /// Non-streaming clients retain their `send` behavior; premature EOF is an error.
    /// transport 系失敗・過負荷・早期 EOF は既定で計3回まで指数 backoff で再試行する。
    /// 認証系は即失敗し、再試行対象の連敗時は `RetriesExhausted` を返す。
    async fn send_streaming(
        &self,
        auth: &ProviderAuth,
        request: &ChatRequest,
        bus: &event_bus::EventBus,
    ) -> Result<ChatResponse, ProviderError> {
        use crate::stream::StreamEvent;
        use event_bus::{Event, MessageEvent};
        use futures_util::StreamExt;

        if !self.capabilities().streaming {
            return self.send(auth, request).await;
        }
        let policy = self.retry_policy();
        // 状態は全てローカルに保持し、agent_loop が future を drop すれば待機・再試行も停止する。
        let mut dedup = crate::dedup::ReplayDeduper::new();
        let mut attempts_used = 0;
        loop {
            attempts_used += 1;
            let (error, premature_eof) = match self.stream(auth, request).await {
                Err(error) => (error, false),
                Ok(mut stream) => loop {
                    let event = match stream.next().await {
                        Some(Ok(event)) => event,
                        Some(Err(error)) => break (error, false),
                        None => {
                            break (
                                ProviderError::Request(
                                    "stream ended without completion signal".to_owned(),
                                ),
                                true,
                            );
                        }
                    };
                    let run_id = request
                        .observation
                        .as_ref()
                        .map(|context| context.run_id.clone());
                    match event {
                        StreamEvent::TextDelta { text } => {
                            if let Some(delta) = dedup.filter_text(&text) {
                                bus.emit(Event::new(MessageEvent::MessageDelta { delta, run_id }));
                            }
                        }
                        StreamEvent::ReasoningDelta { text } => {
                            if let Some(delta) = dedup.filter_reasoning(&text) {
                                bus.emit(Event::new(MessageEvent::ReasoningDelta {
                                    delta,
                                    run_id,
                                }));
                            }
                        }
                        // Display only: Completed stays the sole source of the tool calls.
                        // A retry replays tool calls from the start, so StreamRetried tells
                        // consumers to drop the failed attempt's drafts.
                        StreamEvent::ToolCallDelta {
                            index,
                            id,
                            name,
                            arguments_delta,
                        } => {
                            bus.emit(Event::new(MessageEvent::ToolCallDelta {
                                run_id,
                                index,
                                call_id: id,
                                tool_name: name,
                                arguments_delta,
                            }));
                        }
                        StreamEvent::Completed { response } => return Ok(response),
                    }
                },
            };
            if !premature_eof && !crate::retry::is_retryable(&error) {
                return Err(error);
            }
            if attempts_used >= policy.max_attempts {
                return Err(ProviderError::RetriesExhausted {
                    attempts: attempts_used,
                    last: Box::new(error),
                });
            }
            dedup.on_new_attempt();
            bus.emit(Event::new(MessageEvent::StreamRetried {
                run_id: request
                    .observation
                    .as_ref()
                    .map(|context| context.run_id.clone()),
            }));
            tokio::time::sleep(policy.backoff_for(attempts_used - 1)).await;
        }
    }
}

// dyn 互換性 (object safety) のコンパイル時検証。
// ProviderClient が dyn 互換でなくなった場合、`dyn ProviderClient` 型の
// 構築自体がコンパイルエラーとなる。
const _: () = {
    fn assert_dyn_compatible(_: &dyn ProviderClient) {}
    let _ = assert_dyn_compatible as fn(&dyn ProviderClient);
};

#[cfg(test)]
mod tests {
    mod divergence;
    mod overload;

    use super::*;
    use crate::message::{ContentBlock, FinishReason, Message, Role, Usage};
    use crate::stream::StreamEvent;
    use event_bus::{EventBus, EventKind, EventReceiver, MessageEvent};
    use futures_util::{FutureExt, StreamExt};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    type Attempt = Result<Vec<Result<StreamEvent, ProviderError>>, ProviderError>;

    struct ScriptedClient {
        scripts: Vec<Attempt>,
        attempts: AtomicUsize,
        policy: crate::retry::RetryPolicy,
    }

    impl ScriptedClient {
        fn new(scripts: Vec<Attempt>) -> Self {
            Self {
                scripts,
                attempts: AtomicUsize::new(0),
                policy: crate::retry::RetryPolicy {
                    max_attempts: 3,
                    initial_delay: Duration::ZERO,
                    backoff_factor: 1,
                    max_delay: Duration::ZERO,
                },
            }
        }
    }

    #[async_trait]
    impl ProviderClient for ScriptedClient {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                streaming: true,
                tool_use: false,
                reasoning: true,
            }
        }

        fn retry_policy(&self) -> crate::retry::RetryPolicy {
            self.policy.clone()
        }

        async fn send(
            &self,
            _: &ProviderAuth,
            _: &ChatRequest,
        ) -> Result<ChatResponse, ProviderError> {
            unreachable!("streaming クライアントは send を使わない")
        }

        async fn stream(
            &self,
            _: &ProviderAuth,
            _: &ChatRequest,
        ) -> Result<DeltaStream, ProviderError> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            let events = self
                .scripts
                .get(attempt)
                .expect("試行上限を越えない")
                .clone()?;
            Ok(Box::pin(futures_util::stream::iter(events)))
        }
    }

    fn text(text: &str) -> Result<StreamEvent, ProviderError> {
        Ok(StreamEvent::TextDelta { text: text.into() })
    }

    fn completed() -> Result<StreamEvent, ProviderError> {
        Ok(StreamEvent::Completed {
            response: sample_response(),
        })
    }

    fn text_deltas(receiver: &mut EventReceiver) -> Vec<String> {
        let mut deltas = Vec::new();
        while let Some(event) = receiver.recv().now_or_never() {
            let event = event.expect("イベントを受信できる");
            match event.kind {
                EventKind::Message(MessageEvent::MessageDelta { delta, run_id }) => {
                    assert_eq!(run_id, None);
                    deltas.push(delta);
                }
                EventKind::Message(MessageEvent::StreamRetried { .. }) => {}
                other => panic!("想定外のイベント: {other:?}"),
            }
        }
        deltas
    }

    #[tokio::test]
    async fn streaming_recovers_when_start_times_out() {
        // Given: 初回は Timeout、二回目は完全な応答。
        let client = ScriptedClient::new(vec![
            Err(ProviderError::Timeout),
            Ok(vec![text("hi"), completed()]),
        ]);
        let bus = EventBus::new(16);
        let mut receiver = bus.subscribe();
        // When: 共通のストリーミング経路で送信する。
        let result = client
            .send_streaming(&ProviderAuth::new("key"), &sample_request(), &bus)
            .await;
        // Then: 二回目の確定応答を返し、hi は一度だけ表示する。
        assert_eq!(result, Ok(sample_response()));
        assert_eq!(text_deltas(&mut receiver), ["hi"]);
        assert_eq!(client.attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn streaming_deduplicates_when_premature_eof_is_replayed() {
        // Given: Hello 表示後に EOF、二回目は接頭辞から再生する。
        let client = ScriptedClient::new(vec![
            Ok(vec![text("Hello")]),
            Ok(vec![text("Hello"), text(" world"), completed()]),
        ]);
        let bus = EventBus::new(16);
        let mut receiver = bus.subscribe();
        // When: 共通のストリーミング経路で送信する。
        let result = client
            .send_streaming(&ProviderAuth::new("key"), &sample_request(), &bus)
            .await;
        // Then: 部分表示を撤回せず、再生された接頭辞だけ吸収する。
        assert_eq!(result, Ok(sample_response()));
        let deltas = text_deltas(&mut receiver);
        assert_eq!(deltas.concat(), "Hello world");
        assert_eq!(deltas, ["Hello", " world"]);
        assert_eq!(client.attempts.load(Ordering::SeqCst), 2);
    }

    fn tool_delta(
        index: usize,
        id: Option<&str>,
        name: Option<&str>,
        arguments: &str,
    ) -> Result<StreamEvent, ProviderError> {
        Ok(StreamEvent::ToolCallDelta {
            index,
            id: id.map(Into::into),
            name: name.map(Into::into),
            arguments_delta: arguments.into(),
        })
    }

    #[tokio::test]
    async fn streaming_publishes_tool_call_drafts_and_announces_each_retry() {
        // Given: 最初の試行は引数の途中で EOF になり、二回目はテキストだけを返す。
        let client = ScriptedClient::new(vec![
            Ok(vec![tool_delta(0, Some("call-1"), Some("write"), "{\"pa")]),
            Ok(vec![text("retried"), completed()]),
        ]);
        let bus = EventBus::new(16);
        let mut receiver = bus.subscribe();
        // When: 共通のストリーミング経路で送信する。
        let result = client
            .send_streaming(&ProviderAuth::new("key"), &sample_request(), &bus)
            .await;
        // Then: 確定応答は Completed のまま、再試行の境界が tool 断片の有無に依らず通知される。
        assert_eq!(result, Ok(sample_response()));
        let mut kinds = Vec::new();
        while let Some(event) = receiver.recv().now_or_never() {
            kinds.push(match event.expect("イベントを受信できる").kind {
                EventKind::Message(MessageEvent::ToolCallDelta {
                    call_id,
                    tool_name,
                    arguments_delta,
                    ..
                }) => format!("tool {call_id:?} {tool_name:?} {arguments_delta}"),
                EventKind::Message(MessageEvent::StreamRetried { run_id }) => {
                    format!("retried {run_id:?}")
                }
                EventKind::Message(MessageEvent::MessageDelta { delta, .. }) => {
                    format!("text {delta}")
                }
                other => panic!("想定外のイベント: {other:?}"),
            });
        }
        assert_eq!(
            kinds,
            [
                "tool Some(\"call-1\") Some(\"write\") {\"pa",
                "retried None",
                "text retried",
            ]
        );
    }

    #[tokio::test]
    async fn streaming_exhausts_when_every_attempt_times_out() {
        // Given: 全三回が Timeout。
        let client = ScriptedClient::new(vec![Err(ProviderError::Timeout); 3]);
        // When: 共通のストリーミング経路で送信する。
        let result = client
            .send_streaming(
                &ProviderAuth::new("key"),
                &sample_request(),
                &EventBus::new(16),
            )
            .await;
        // Then: 三回で停止し、最後の原因を保持する。
        assert_eq!(
            result,
            Err(ProviderError::RetriesExhausted {
                attempts: 3,
                last: Box::new(ProviderError::Timeout)
            })
        );
        assert_eq!(client.attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn streaming_exhaustion_display_contains_attempts_and_cause() {
        // Given: 全三回が Timeout。
        let client = ScriptedClient::new(vec![Err(ProviderError::Timeout); 3]);
        // When: 実際に返されたエラーを GUI 向けに文字列化する。
        let error = client
            .send_streaming(
                &ProviderAuth::new("key"),
                &sample_request(),
                &EventBus::new(16),
            )
            .await
            .expect_err("連敗する");
        // Then: 試行回数と最終原因が含まれる。
        assert!(error.to_string().contains('3'), "{error}");
        assert!(
            error
                .to_string()
                .contains(&ProviderError::Timeout.to_string())
        );
    }

    #[tokio::test]
    async fn streaming_returns_original_error_when_auth_is_rejected() {
        // Given: 初回が認証エラー。
        let error = ProviderError::Http {
            status: 401,
            body: "unauthorized".into(),
        };
        let client = ScriptedClient::new(vec![Err(error.clone())]);
        // When: 共通のストリーミング経路で送信する。
        let result = client
            .send_streaming(
                &ProviderAuth::new("key"),
                &sample_request(),
                &EventBus::new(16),
            )
            .await;
        // Then: ラップも再試行もせず元のエラーを返す。
        assert_eq!(result, Err(error));
        assert_eq!(client.attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn streaming_returns_original_error_when_item_is_invalid_json() {
        // Given: ストリーム内で JSON 解析エラーを受信する。
        let error = ProviderError::InvalidJson {
            detail: "invalid item".into(),
        };
        let client = ScriptedClient::new(vec![Ok(vec![Err(error.clone())])]);
        // When: 共通のストリーミング経路で送信する。
        let result = client
            .send_streaming(
                &ProviderAuth::new("key"),
                &sample_request(),
                &EventBus::new(16),
            )
            .await;
        // Then: ラップも再試行もせず元のエラーを返す。
        assert_eq!(result, Err(error));
        assert_eq!(client.attempts.load(Ordering::SeqCst), 1);
    }

    /// 常に固定応答を返す偽クライアント。
    struct FakeClient {
        fail: bool,
    }

    impl FakeClient {
        fn succeeding() -> Self {
            Self { fail: false }
        }

        fn failing() -> Self {
            Self { fail: true }
        }
    }

    fn sample_response() -> ChatResponse {
        ChatResponse {
            usage_reported: true,
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "応答".to_string(),
                }],
            },
            usage: Usage::default(),
            finish_reason: FinishReason::Stop,
        }
    }

    fn sample_request() -> ChatRequest {
        ChatRequest {
            sdk_boundary: None,
            tool_choice: None,
            responses_replay: None,
            model: "test-model".to_string(),
            messages: vec![Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "こんにちは".to_string(),
                }],
            }],
            tools: Vec::new(),
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            service_tier: None,
            output_schema: None,
            observation: None,
            access_program: None,
        }
    }

    #[async_trait]
    impl ProviderClient for FakeClient {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                streaming: true,
                tool_use: false,
                reasoning: false,
            }
        }

        async fn send(
            &self,
            _auth: &ProviderAuth,
            _request: &ChatRequest,
        ) -> Result<ChatResponse, ProviderError> {
            if self.fail {
                Err(ProviderError::Timeout)
            } else {
                Ok(sample_response())
            }
        }

        async fn stream(
            &self,
            _auth: &ProviderAuth,
            _request: &ChatRequest,
        ) -> Result<DeltaStream, ProviderError> {
            let events: Vec<Result<StreamEvent, ProviderError>> = vec![
                Ok(StreamEvent::TextDelta {
                    text: "こ".to_string(),
                }),
                Ok(StreamEvent::Completed {
                    response: sample_response(),
                }),
            ];
            Ok(Box::pin(futures_util::stream::iter(events)))
        }
    }

    // Given: dyn ProviderClient として格納した偽クライアント / When: capabilities を呼ぶ / Then: 実装の値が動的ディスパッチで返る
    #[test]
    fn trait_object_dispatches_capabilities() {
        let client: Box<dyn ProviderClient> = Box::new(FakeClient::succeeding());
        assert!(!client.supports_structured_output());
        assert!(client.hosted_web_search().is_none());

        assert_eq!(
            client.capabilities(),
            ProviderCapabilities {
                streaming: true,
                tool_use: false,
                reasoning: false
            }
        );
    }

    // Given: dyn ProviderClient / When: send を呼ぶ / Then: 固定応答が返る
    #[tokio::test]
    async fn trait_object_sends_chat_request() {
        let client: Box<dyn ProviderClient> = Box::new(FakeClient::succeeding());
        let auth = ProviderAuth::new("sk-test");

        let response = client
            .send(&auth, &sample_request())
            .await
            .expect("send は成功する");

        assert_eq!(response, sample_response());
    }

    // Given: 失敗する偽クライアント / When: send を呼ぶ / Then: エラーがそのまま伝播する
    #[tokio::test]
    async fn send_error_propagates_through_trait_object() {
        let client: Box<dyn ProviderClient> = Box::new(FakeClient::failing());
        let auth = ProviderAuth::new("sk-test");

        let err = client
            .send(&auth, &sample_request())
            .await
            .expect_err("send は失敗する");

        assert_eq!(err, ProviderError::Timeout);
    }

    // Given: dyn ProviderClient / When: stream を呼んで 1 イベント受信 / Then: 差分イベント列が得られる
    #[tokio::test]
    async fn trait_object_streams_delta_events() {
        let client: Box<dyn ProviderClient> = Box::new(FakeClient::succeeding());
        let auth = ProviderAuth::new("sk-test");
        let mut stream = client
            .stream(&auth, &sample_request())
            .await
            .expect("stream は成功する");

        let first = stream
            .next()
            .await
            .expect("イベントを受信できる")
            .expect("イベントは Ok");

        assert_eq!(
            first,
            StreamEvent::TextDelta {
                text: "こ".to_string()
            }
        );
    }
}
