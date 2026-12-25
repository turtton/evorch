//! プロバイダリクエスト attempt の観測イベントを発行する。
// allow: SIZE_OK — observer 本体と指定された単体契約テストを同一モジュールに集約する。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use event_bus::{
    DiagnosticEvent, DiagnosticSeverity, Event, EventBus, ProviderEvent, ProviderFailureKind,
    REQUEST_FAILED_DETAIL_MAX_BYTES, ServiceTier,
};

use crate::error::ProviderError;
use crate::message::{
    AttemptLog, AttemptOutcome, AttemptRecord, FinishReason, ObservationContext, Usage,
};
use crate::stream::StreamEvent;

mod cache;
#[cfg(test)]
mod cache_agent_diagnosis_tests;
#[cfg(test)]
mod cache_tests;
mod cursor_telemetry;
mod tool_arguments;

pub(crate) use cursor_telemetry::CursorTelemetry;

/// プロセス内で一意な request ID を生成する。
pub(crate) fn next_request_id() -> String {
    static PROCESS_STARTED_AT_MS: LazyLock<u128> = LazyLock::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    });
    static NEXT_REQUEST_NUMBER: AtomicU64 = AtomicU64::new(1);

    let request_number = NEXT_REQUEST_NUMBER.fetch_add(1, Ordering::Relaxed);
    format!("req-{}-{request_number}", *PROCESS_STARTED_AT_MS)
}

/// 1 回のプロバイダリクエスト attempt を観測する。
pub(crate) struct AttemptObserver {
    bus: Option<Arc<EventBus>>,
    request_id: String,
    provider: String,
    profile: Option<String>,
    protocol: &'static str,
    model: String,
    streaming: bool,
    observation: Option<ObservationContext>,
    purpose_override: Option<event_bus::RequestPurpose>,
    service_tier: Option<ServiceTier>,
    access_program: Option<&'static str>,
    reasoning_effort: Option<String>,
    started_at: tokio::time::Instant,
    started_emitted: bool,
    first_token_emitted: bool,
    terminal_emitted: bool,
    /// Receive-unit counter for the streamed generation observation. Bumped once per
    /// unit of bytes/frames the provider hands the observer, so deltas interpreted from
    /// one unit never count as time-separated observations of each other.
    generation_batch: u64,
    /// Time from the attempt start to the first observed generation delta.
    generation_first_ms: Option<u64>,
    /// The receive unit the first generation delta was observed in.
    generation_first_batch: u64,
    /// A further nonempty generation delta was observed in a later unit, at a later
    /// millisecond than `generation_first_ms`.
    generation_span_usable: bool,
    /// At least one nonempty reasoning delta was observed in this attempt.
    generation_reasoning_seen: bool,
    /// provider が終端で usage を報告しなかった。ゼロを実測として cache 観測へ流さない。
    usage_missing: bool,
    cache: Option<cache::CacheObservation>,
    /// Fingerprints of the wire request, kept as digests until the attempt starts. Agent only.
    cache_input_candidate: Option<crate::cache_observation::InputCandidate>,
    /// The input diagnosis made when this attempt started. Agent only.
    cache_input_diagnosis: Option<event_bus::CacheInputDiagnosis>,
    /// 失敗詳細から伏せる、この attempt の credential。
    known_secret: Option<String>,
    /// Cursor attempt の通信計測。終端イベントへ一度だけ写す。
    cursor_transport: Option<CursorTelemetry>,
}

impl AttemptObserver {
    /// attempt の観測器を生成する。
    pub(crate) fn new(
        bus: Option<Arc<EventBus>>,
        provider: impl Into<String>,
        profile: Option<String>,
        protocol: &'static str,
        model: impl Into<String>,
        streaming: bool,
        observation: Option<ObservationContext>,
    ) -> Self {
        Self {
            bus,
            request_id: next_request_id(),
            provider: provider.into(),
            profile,
            protocol,
            model: model.into(),
            streaming,
            observation,
            purpose_override: None,
            service_tier: None,
            access_program: None,
            reasoning_effort: None,
            started_at: tokio::time::Instant::now(),
            started_emitted: false,
            first_token_emitted: false,
            terminal_emitted: false,
            generation_batch: 0,
            generation_first_ms: None,
            generation_first_batch: 0,
            generation_span_usable: false,
            generation_reasoning_seen: false,
            usage_missing: false,
            cache: None,
            cache_input_candidate: None,
            cache_input_diagnosis: None,
            known_secret: None,
            cursor_transport: None,
        }
    }

    /// Dedicated capabilities attest their purpose even without a run context.
    pub(crate) fn with_purpose(mut self, purpose: event_bus::RequestPurpose) -> Self {
        self.purpose_override = Some(purpose);
        self
    }

    /// 失敗詳細から伏せる credential を登録する。空文字列は無視する。
    pub(crate) fn with_known_secret(mut self, secret: &str) -> Self {
        self.known_secret = (!secret.is_empty()).then(|| secret.to_owned());
        self
    }

    /// wire へ実際に載せるサービス階層を完了イベントへ記録する。
    pub(crate) fn with_service_tier(mut self, service_tier: Option<ServiceTier>) -> Self {
        self.service_tier = service_tier;
        self
    }

    /// wire へ実際に載せる Daybreak を完了イベントへ記録する。
    pub(crate) fn with_access_program(mut self, program: Option<crate::DaybreakProgram>) -> Self {
        self.access_program = program.map(crate::DaybreakProgram::wire_value);
        self
    }

    /// wire へ実際に載せる reasoning effort を開始イベントへ記録する。
    pub(crate) fn with_reasoning_effort(mut self, effort: Option<&str>) -> Self {
        self.reasoning_effort = effort.map(str::to_owned);
        self
    }

    /// Cursor attempt の通信計測を終端イベントへ載せる。
    pub(crate) fn with_cursor_transport(mut self, telemetry: CursorTelemetry) -> Self {
        self.cursor_transport = Some(telemetry);
        self
    }

    pub(crate) fn with_cache_observation(mut self, wire_request: &impl serde::Serialize) -> Self {
        self.cache = self.observe_cache_request(wire_request);
        if self.agent_cache_observation().is_some() {
            self.cache_input_candidate =
                crate::cache_observation::InputCandidate::new(wire_request, self.protocol);
        }
        self
    }

    /// The ID of the attempt being made, as its events and its attempt-log record carry it.
    #[cfg(feature = "test-support")]
    pub(crate) fn request_id(&self) -> &str {
        &self.request_id
    }

    /// Whether this attempt's start has been emitted.
    pub(crate) const fn started(&self) -> bool {
        self.started_emitted
    }

    /// Emits the attempt's start unless it was already emitted (a caller that starts later than
    /// the first look at the attempt, once it knows the attempt can go on).
    pub(crate) fn ensure_started(&mut self) {
        if !self.started_emitted {
            self.emit_started();
        }
    }

    /// attempt 開始を発行し、計測時計をこの時点へ合わせる。
    ///
    /// 呼び出し時点が「HTTP 送信直前」の開始点になるため、呼び出し元は
    /// ワイヤーリクエストの構築に成功した直後・送信直前に呼ぶこと。
    pub(crate) fn emit_started(&mut self) {
        self.started_at = tokio::time::Instant::now();
        self.started_emitted = true;
        self.cache_input_diagnosis = self.agent_cache_observation().map(|handle| {
            handle.begin_attempt(
                crate::cache_observation::AttemptIdentity {
                    request_id: &self.request_id,
                    provider: &self.provider,
                    profile: self.profile.as_deref(),
                    protocol: self.protocol,
                    model: &self.model,
                    member: handle.member(),
                },
                self.cache_input_candidate.as_ref(),
            )
        });
        if let Some(log) = self.attempt_log() {
            log.started(AttemptRecord {
                request_id: self.request_id.clone(),
                provider: self.provider.clone(),
                profile: self.profile.clone(),
                protocol: self.protocol.to_string(),
                model: self.model.clone(),
                streaming: self.streaming,
                outcome: AttemptOutcome::Pending,
            });
        }
        self.emit(ProviderEvent::RequestStarted {
            request_id: self.request_id.clone(),
            provider: self.provider.clone(),
            profile: self.profile.clone(),
            protocol: self.protocol.to_string(),
            model: self.model.clone(),
            streaming: self.streaming,
            run_id: self.observation_run_id(),
            reasoning_effort: self.reasoning_effort.clone(),
            purpose: self.observation_purpose(),
            cache_input: self.cache_input_diagnosis.clone(),
        });
    }

    /// Start a new receive unit of the streamed generation observation. Every canonical
    /// delta interpreted from the bytes that follow belongs to this one unit; a delta of
    /// another unit is a separate observation in time.
    pub(crate) fn begin_generation_batch(&mut self) {
        self.generation_batch = self.generation_batch.wrapping_add(1);
    }

    /// Record a canonical delta for the streamed generation observation.
    ///
    /// Independent of [`Self::note_delta`]: the old TTFT fires once and returns, while this
    /// keeps watching for a later delta and for reasoning until its evidence is complete.
    /// Counts only nonempty reasoning and text deltas and tool-call deltas that carry a
    /// nonempty name or argument fragment; the clock is read only while evidence is still
    /// missing.
    pub(crate) fn note_generation(&mut self, event: &StreamEvent) {
        if !self.streaming {
            return;
        }
        let (nonempty, reasoning) = match event {
            StreamEvent::ReasoningDelta { text } => (!text.is_empty(), true),
            StreamEvent::TextDelta { text } => (!text.is_empty(), false),
            StreamEvent::ToolCallDelta {
                name,
                arguments_delta,
                ..
            } => (
                name.as_deref().is_some_and(|name| !name.is_empty()) || !arguments_delta.is_empty(),
                false,
            ),
            StreamEvent::Completed { .. } => return,
        };
        if !nonempty {
            return;
        }
        if reasoning {
            self.generation_reasoning_seen = true;
        }
        match self.generation_first_ms {
            None => {
                self.generation_first_ms = Some(self.elapsed_ms());
                self.generation_first_batch = self.generation_batch;
            }
            Some(first) if !self.generation_span_usable => {
                if self.generation_batch != self.generation_first_batch {
                    let now = self.elapsed_ms();
                    // Equal milliseconds cannot be told apart at this precision.
                    if now > first {
                        self.generation_span_usable = true;
                    }
                }
            }
            Some(_) => {}
        }
    }

    /// canonical 差分を TTFT 観測へ反映する。
    pub(crate) fn note_delta(&mut self, event: &StreamEvent) {
        if !self.streaming || self.first_token_emitted {
            return;
        }
        let is_first_token = match event {
            StreamEvent::TextDelta { text } => !text.is_empty(),
            StreamEvent::ToolCallDelta { .. } => true,
            StreamEvent::ReasoningDelta { .. } | StreamEvent::Completed { .. } => false,
        };
        if !is_first_token {
            return;
        }

        self.emit(ProviderEvent::FirstTokenObserved {
            request_id: self.request_id.clone(),
            provider: self.provider.clone(),
            profile: self.profile.clone(),
            protocol: self.protocol.to_string(),
            model: self.model.clone(),
            ttft_ms: self.elapsed_ms(),
            run_id: self.observation_run_id(),
        });
        self.first_token_emitted = true;
    }

    /// attempt 正常終了を発行する。
    pub(crate) fn emit_completed(&mut self, usage: &Usage, finish_reason: FinishReason) {
        if self.terminal_emitted {
            return;
        }
        if self.usage_missing {
            self.emit_usage_missing();
        } else {
            self.record_cache(usage);
        }
        // 観測には canonical ラベルだけを出す。`Other` は応答由来の任意文字列で、
        // 鍵の形をしているとは限らず redactor では伏せられないため、原文を載せず
        // 固定の `other` にする。呼び出し側へ返す `ChatResponse` の原文は変えない。
        let finish_reason = match finish_reason {
            FinishReason::Stop => "stop".to_string(),
            FinishReason::Length => "length".to_string(),
            FinishReason::ToolUse => "tool_use".to_string(),
            FinishReason::ContentFilter => "content_filter".to_string(),
            FinishReason::Other(_) => "other".to_string(),
        };
        let finish_reason_label = finish_reason.clone();
        // The reasoning breakdown is only known here: a request that reports reasoning
        // tokens whose deltas never reached us was not observed generating them, so its
        // span cannot be used to rate the visible output.
        let generation = self.generation_first_ms.map(|first_ms| {
            let unobserved_reasoning = usage.reasoning_tokens.is_some_and(|tokens| tokens > 0)
                && !self.generation_reasoning_seen;
            event_bus::GenerationObservation {
                first_ms,
                usable_span: self.generation_span_usable && !unobserved_reasoning,
            }
        });
        self.emit(ProviderEvent::RequestCompleted {
            generation,
            request_id: self.request_id.clone(),
            provider: self.provider.clone(),
            profile: self.profile.clone(),
            protocol: self.protocol.to_string(),
            model: self.model.clone(),
            streaming: self.streaming,
            duration_ms: self.elapsed_ms(),
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            finish_reason,
            run_id: self.observation_run_id(),
            reasoning_tokens: usage.reasoning_tokens,
            purpose: self.observation_purpose(),
            service_tier: self.service_tier,
            access_program: self.access_program.map(str::to_owned),
            usage_reported: !self.usage_missing,
            cursor_transport: self.cursor_transport_snapshot(),
        });
        self.terminal_emitted = true;
        if let Some(log) = self.attempt_log() {
            log.finished(
                &self.request_id,
                AttemptOutcome::Completed {
                    finish_reason: finish_reason_label,
                },
            );
        }
    }

    /// 次の [`Self::emit_completed`] の usage は provider 未報告の代替値であると記録する。
    ///
    /// 完了時に cache 観測 (`CacheReuseObserved`) を抑止し、診断を 1 件発行する。
    pub(crate) fn mark_usage_missing(&mut self) {
        self.usage_missing = true;
    }

    fn emit_usage_missing(&self) {
        tracing::warn!(
            request_id = %self.request_id,
            provider = %self.provider,
            model = %self.model,
            "provider did not report usage; usage and cache observation skipped"
        );
        let Some(bus) = self.bus.as_ref() else {
            return;
        };
        bus.emit(Event::new(DiagnosticEvent {
            source: "providers.usage".into(),
            severity: DiagnosticSeverity::Warning,
            code: event_bus::event::diagnostic_codes::PROVIDER_USAGE_MISSING.into(),
            detail: format!(
                "provider={} profile={:?} protocol={} model={} streaming={}: the terminal response carried no usage; token usage was not recorded and context size falls back to the serialized estimate",
                self.provider, self.profile, self.protocol, self.model, self.streaming,
            ),
            run_id: self.observation_run_id(),
            thread_id: None,
            call_id: Some(self.request_id.clone()),
        }));
    }

    /// attempt 異常終了を発行する。
    pub(crate) fn emit_failed(&mut self, error: &ProviderError) {
        if self.terminal_emitted {
            return;
        }
        let detail = failure_detail(error, self.known_secret.as_deref());
        self.emit_failed_kind(failure_kind(error), detail);
    }

    /// 401 で拒否された attempt を `Auth` 失敗として閉じる。
    pub(crate) fn emit_failed_auth(&mut self, error: &ProviderError) {
        if self.terminal_emitted {
            return;
        }
        let detail = failure_detail(error, self.known_secret.as_deref());
        self.emit_failed_kind(ProviderFailureKind::Auth, detail);
    }

    /// 閉じた attempt の後に同じ呼び出しの再送 attempt を始める。
    ///
    /// 新しい request_id を採番し、計測時計と終端・開始状態を初期化する。
    /// 呼び出し元は再送の直前に [`Self::emit_started`] を呼ぶこと。
    pub(crate) fn restart_attempt(&mut self) {
        self.request_id = next_request_id();
        self.started_at = tokio::time::Instant::now();
        self.started_emitted = false;
        self.first_token_emitted = false;
        self.terminal_emitted = false;
        self.usage_missing = false;
        self.generation_batch = 0;
        self.generation_first_ms = None;
        self.generation_first_batch = 0;
        self.generation_span_usable = false;
        self.generation_reasoning_seen = false;
    }

    fn emit_failed_kind(&mut self, failure: ProviderFailureKind, detail: Option<String>) {
        self.emit(ProviderEvent::RequestFailed {
            request_id: self.request_id.clone(),
            provider: self.provider.clone(),
            profile: self.profile.clone(),
            protocol: self.protocol.to_string(),
            model: self.model.clone(),
            streaming: self.streaming,
            duration_ms: self.elapsed_ms(),
            failure,
            run_id: self.observation_run_id(),
            purpose: self.observation_purpose(),
            detail,
            cursor_transport: self.cursor_transport_snapshot(),
        });
        self.terminal_emitted = true;
        if let Some(log) = self.attempt_log() {
            log.finished(&self.request_id, AttemptOutcome::Failed { failure });
        }
    }

    /// The run-owned handle, only for Agent requests: auxiliary purposes never touch it.
    fn agent_cache_observation(&self) -> Option<&crate::cache_observation::AgentCacheObservation> {
        (self.observation_purpose() == Some(event_bus::RequestPurpose::Agent))
            .then(|| {
                self.observation
                    .as_ref()
                    .and_then(|context| context.cache_observation.as_ref())
            })
            .flatten()
    }

    /// 開始済みの Cursor attempt だけ、終端の時点までの計測を返す。
    fn cursor_transport_snapshot(&self) -> Option<event_bus::CursorTransportObservation> {
        self.cursor_transport
            .as_ref()
            .filter(|_| self.started_emitted)
            .map(|telemetry| telemetry.snapshot(self.started_at))
    }

    fn attempt_log(&self) -> Option<&AttemptLog> {
        self.observation
            .as_ref()
            .and_then(|context| context.attempts.as_ref())
    }

    fn elapsed_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    /// 観測相関用の run ID を observation context から写す。
    ///
    /// context 未設定の構築経路 (routing 未接続の直接利用等) では
    /// `None` を許容する。
    fn observation_run_id(&self) -> Option<String> {
        let run_id = self
            .observation
            .as_ref()
            .map(|context| context.run_id.clone());
        debug_assert!(
            self.observation.is_none() || run_id.is_some(),
            "observation context が設定されている場合、emit される全 attempt イベントに run_id を載せる"
        );
        run_id
    }

    fn observation_purpose(&self) -> Option<event_bus::RequestPurpose> {
        self.purpose_override
            .or_else(|| self.observation.as_ref().map(|context| context.purpose))
    }

    fn emit(&self, event: ProviderEvent) {
        if let Some(bus) = self.bus.as_ref() {
            bus.emit(Event::new(event));
        }
    }
}

/// 失敗の表示文字列を、credential を伏せて [`REQUEST_FAILED_DETAIL_MAX_BYTES`] 以下に切り詰める。
fn failure_detail(error: &ProviderError, known_secret: Option<&str>) -> Option<String> {
    let mut text = error.to_string();
    if let Some(secret) = known_secret {
        text = text.replace(secret, "***");
    }
    let text = secret_guard::SecretRedactor::from_env().redact(&text).text;
    let mut end = text.len().min(REQUEST_FAILED_DETAIL_MAX_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let detail = text[..end].trim();
    (!detail.is_empty()).then(|| detail.to_owned())
}

/// プロバイダエラーを観測イベント用の障害種別へ分類する。
fn failure_kind(error: &ProviderError) -> ProviderFailureKind {
    match error {
        ProviderError::RateLimited { .. } => ProviderFailureKind::RateLimited,
        ProviderError::Http { status, .. } => ProviderFailureKind::Http { status: *status },
        ProviderError::Timeout => ProviderFailureKind::Timeout,
        ProviderError::InvalidSse { .. } | ProviderError::InvalidJson { .. } => {
            ProviderFailureKind::InvalidResponse
        }
        ProviderError::Subscription(failure) => match failure.code {
            crate::SubscriptionCode::UsageLimitExceeded => ProviderFailureKind::Quota,
            crate::SubscriptionCode::UsageUnavailable
            | crate::SubscriptionCode::UserUnavailable => ProviderFailureKind::Server,
            crate::SubscriptionCode::UnsupportedCapability => ProviderFailureKind::Other,
            _ => ProviderFailureKind::Auth,
        },
        ProviderError::SignInRequired { .. } => ProviderFailureKind::Auth,
        ProviderError::CapabilityRefused { .. } => ProviderFailureKind::Other,
        ProviderError::ResponsesScopeChanged { .. }
        | ProviderError::Request(_)
        | ProviderError::Transport { .. } => ProviderFailureKind::Transport,
        ProviderError::RetriesExhausted { last, .. } => failure_kind(last),
    }
}

impl Drop for AttemptObserver {
    fn drop(&mut self) {
        if self.started_emitted
            && !self.terminal_emitted
            && (self.bus.is_some() || self.attempt_log().is_some())
        {
            self.emit_failed_kind(ProviderFailureKind::Other, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use event_bus::{EventKind, ProviderEvent, ProviderFailureKind};

    use super::*;

    fn observer(bus: Option<Arc<EventBus>>, streaming: bool) -> AttemptObserver {
        AttemptObserver::new(
            bus,
            "provider-a",
            Some("profile-a".to_string()),
            "protocol-a",
            "model-a",
            streaming,
            None,
        )
    }

    async fn next_provider_event(rx: &mut event_bus::EventReceiver) -> ProviderEvent {
        let event = rx.recv().await.expect("観測イベントを受信できる");
        match event.kind {
            EventKind::Provider(event) => event,
            other => panic!("Provider 以外のイベントを受信しました: {other:?}"),
        }
    }

    // Given: 他スレッドも採番する同一プロセス / When: request ID を生成 / Then: req prefix と呼出元ごとの単調増加・全体の一意性を保つ
    #[test]
    fn request_id_has_prefix_and_unique_increasing_counter() {
        let first = next_request_id();
        let second = next_request_id();

        let first_parts = first.split('-').collect::<Vec<_>>();
        let second_parts = second.split('-').collect::<Vec<_>>();
        assert_eq!(first_parts.len(), 3);
        assert_eq!(first_parts[0], "req");
        assert_eq!(first_parts[1], second_parts[1]);
        // Other callers may allocate IDs between these two calls.
        assert!(
            first_parts[2].parse::<u64>().expect("counter は数値")
                < second_parts[2].parse::<u64>().expect("counter は数値")
        );
        let batches = std::thread::scope(|scope| {
            let threads = (0..8)
                .map(|_| scope.spawn(|| (0..64).map(|_| next_request_id()).collect::<Vec<_>>()))
                .collect::<Vec<_>>();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect::<Vec<_>>()
        });
        let mut unique = std::collections::HashSet::from([first.clone(), second.clone()]);
        for batch in batches {
            let mut previous = second_parts[2].parse::<u64>().unwrap();
            for id in batch {
                let parts = id.split('-').collect::<Vec<_>>();
                assert_eq!(parts.len(), 3);
                assert_eq!(parts[0], "req");
                assert_eq!(parts[1], first_parts[1]);
                let current = parts[2].parse::<u64>().expect("counter は数値");
                assert!(current > previous, "each caller's IDs must increase");
                assert!(
                    unique.insert(id),
                    "concurrent callers must never share an ID"
                );
                previous = current;
            }
        }
        assert_eq!(unique.len(), 2 + 8 * 64);
    }

    // Given: ProviderError の全 variant / When: attempt 失敗を発行 / Then: 観測用 failure 分類へ写像される
    #[tokio::test]
    async fn provider_errors_map_to_failure_kinds() {
        let cases = [
            (
                ProviderError::RateLimited { retry_after: None },
                ProviderFailureKind::RateLimited,
            ),
            (
                ProviderError::Http {
                    status: 503,
                    body: String::new(),
                },
                ProviderFailureKind::Http { status: 503 },
            ),
            (ProviderError::Timeout, ProviderFailureKind::Timeout),
            (
                ProviderError::InvalidSse {
                    detail: String::new(),
                },
                ProviderFailureKind::InvalidResponse,
            ),
            (
                ProviderError::InvalidJson {
                    detail: String::new(),
                },
                ProviderFailureKind::InvalidResponse,
            ),
            (
                ProviderError::Request("reset".to_string()),
                ProviderFailureKind::Transport,
            ),
            (
                ProviderError::CapabilityRefused {
                    detail: "unsupported".to_string(),
                },
                ProviderFailureKind::Other,
            ),
            (
                ProviderError::Transport {
                    message: "reset".to_string(),
                },
                ProviderFailureKind::Transport,
            ),
            (
                ProviderError::RetriesExhausted {
                    attempts: 3,
                    last: Box::new(ProviderError::Timeout),
                },
                ProviderFailureKind::Timeout,
            ),
        ];

        for (error, expected) in cases {
            let bus = Arc::new(EventBus::new(4));
            let mut rx = bus.subscribe();
            let mut observer = observer(Some(bus), false);
            observer.emit_started();
            let _ = next_provider_event(&mut rx).await;

            observer.emit_failed(&error);

            assert!(matches!(
                next_provider_event(&mut rx).await,
                ProviderEvent::RequestFailed { failure, .. } if failure == expected
            ));
        }
    }

    // Given: an attempt that has not started / When: it is asked to start twice / Then: its start is
    // emitted once, and an attempt that never started emits nothing when it is dropped
    #[tokio::test]
    async fn a_late_start_is_emitted_once_and_an_unstarted_attempt_leaves_nothing() {
        let bus = Arc::new(EventBus::new(8));
        let mut rx = bus.subscribe();
        let mut late = observer(Some(bus.clone()), false);
        assert!(!late.started());
        late.ensure_started();
        late.ensure_started();
        assert!(late.started());
        late.emit_completed(&Usage::default(), crate::FinishReason::Stop);
        drop(late);
        assert!(matches!(
            next_provider_event(&mut rx).await,
            ProviderEvent::RequestStarted { .. }
        ));
        assert!(matches!(
            next_provider_event(&mut rx).await,
            ProviderEvent::RequestCompleted { .. }
        ));
        drop(observer(Some(bus), false));
        assert!(rx.drain_pending_snapshot().is_empty());
    }

    // Given: credential を含む長い多バイトの HTTP エラー本文 / When: attempt 失敗を発行 / Then: detail は credential を伏せ、UTF-8 境界で上限以下に切り詰められる
    #[tokio::test]
    async fn failure_detail_hides_credential_and_fits_limit() {
        let secret = "profile-secret-value-1234";
        let body = format!("quota exceeded for key {secret}; {}", "上限".repeat(600));
        let bus = Arc::new(EventBus::new(4));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), false).with_known_secret(secret);
        observer.emit_started();
        let _ = next_provider_event(&mut rx).await;

        observer.emit_failed(&ProviderError::Http { status: 403, body });

        let ProviderEvent::RequestFailed {
            detail: Some(detail),
            ..
        } = next_provider_event(&mut rx).await
        else {
            panic!("RequestFailed に detail が載る");
        };
        assert!(detail.starts_with("http error (status 403): quota exceeded for key ***"));
        assert!(!detail.contains(secret));
        assert!(detail.len() <= REQUEST_FAILED_DETAIL_MAX_BYTES);
    }

    // Given: Claude 経路の type・message 付き拒否 / When: attempt 失敗を発行 / Then: detail に原因が載り、使用中 credential は二重防御で伏せられる
    #[tokio::test]
    async fn failure_detail_keeps_claude_rejection_cause() {
        let secret = "oauth-in-use-0123";
        let bus = Arc::new(EventBus::new(4));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), false).with_known_secret(secret);
        observer.emit_started();
        let _ = next_provider_event(&mut rx).await;

        observer.emit_failed(&ProviderError::Http {
            status: 400,
            body: format!(
                "Claude request rejected: invalid_request_error: tool_use.input: Input should be an object {secret}"
            ),
        });

        let ProviderEvent::RequestFailed {
            detail: Some(detail),
            ..
        } = next_provider_event(&mut rx).await
        else {
            panic!("RequestFailed に detail が載る");
        };
        assert!(
            detail.contains("invalid_request_error: tool_use.input: Input should be an object ***")
        );
        assert!(!detail.contains(secret));
    }

    #[test]
    fn diagnostics_keep_text_after_an_escape_for_an_ascii_word_character() {
        let suffix = ["gh", "p_", &"P".repeat(36)].concat();
        let error = ProviderError::Http {
            status: 400,
            body: format!(r#"{{"label":"\u0041{suffix}"}}"#),
        };
        let detail = failure_detail(&error, None);
        assert!(detail.is_some_and(|text| text == error.to_string()));
    }

    // Given: paused time 上の streaming attempt / When: reasoning・空 text・有効 text を時間を進めながら記録 / Then: 有効 text 到達時だけ累積時間で TTFT を発行する
    #[tokio::test(start_paused = true)]
    async fn first_token_uses_tokio_elapsed_and_ignores_non_visible_deltas() {
        let bus = Arc::new(EventBus::new(8));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), true);
        observer.emit_started();
        let _ = next_provider_event(&mut rx).await;
        tokio::time::advance(Duration::from_millis(7)).await;
        observer.note_delta(&StreamEvent::ReasoningDelta {
            text: "考察".to_string(),
        });
        observer.note_delta(&StreamEvent::TextDelta {
            text: String::new(),
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(1), rx.recv())
                .await
                .is_err()
        );
        tokio::time::advance(Duration::from_millis(5)).await;

        observer.note_delta(&StreamEvent::TextDelta {
            text: "答え".to_string(),
        });

        assert!(matches!(
            next_provider_event(&mut rx).await,
            ProviderEvent::FirstTokenObserved { ttft_ms: 13, .. }
        ));
    }

    // Given: tool call delta が複数届く attempt / When: 全 delta を記録 / Then: FirstTokenObserved は最初の1回だけ発行する
    #[tokio::test]
    async fn tool_delta_emits_first_token_only_once() {
        let bus = Arc::new(EventBus::new(8));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), true);
        observer.emit_started();
        let _ = next_provider_event(&mut rx).await;
        let delta = StreamEvent::ToolCallDelta {
            index: 0,
            id: Some("call-1".to_string()),
            name: Some("tool".to_string()),
            arguments_delta: String::new(),
        };

        observer.note_delta(&delta);
        observer.note_delta(&delta);

        assert!(matches!(
            next_provider_event(&mut rx).await,
            ProviderEvent::FirstTokenObserved { .. }
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), rx.recv())
                .await
                .is_err()
        );
    }

    // Given: paused time 上の attempt / When: 完了を二度発行 / Then: 最初の duration・usage・finish reason だけが終端イベントになる
    #[tokio::test(start_paused = true)]
    async fn completed_is_terminal_and_emitted_once() {
        let bus = Arc::new(EventBus::new(8));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), false);
        let usage = Usage {
            context_tokens: None,
            input_tokens: 2,
            output_tokens: 3,
            cache_read_tokens: 4,
            cache_write_tokens: 5,
            reasoning_tokens: None,
        };
        observer.emit_started();
        let started = next_provider_event(&mut rx).await;
        tokio::time::advance(Duration::from_millis(21)).await;

        observer.emit_completed(&usage, FinishReason::ToolUse);
        observer.emit_failed(&ProviderError::Timeout);

        let ProviderEvent::RequestStarted { request_id, .. } = started else {
            panic!("started を期待")
        };
        assert!(matches!(
            next_provider_event(&mut rx).await,
            ProviderEvent::RequestCompleted {
                request_id: completed_id,
                duration_ms: 21,
                input_tokens: 2,
                output_tokens: 3,
                cache_read_tokens: 4,
                cache_write_tokens: 5,
                finish_reason,
                ..
            } if completed_id == request_id && finish_reason == "tool_use"
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), rx.recv())
                .await
                .is_err()
        );
    }

    // Given: 観測器を生成したが attempt 開始を発行していない / When: observer を drop / Then: 終端イベントを発行しない
    #[tokio::test]
    async fn drop_without_started_emits_nothing() {
        let bus = Arc::new(EventBus::new(8));
        let mut rx = bus.subscribe();
        let observer = observer(Some(bus), false);

        drop(observer);

        assert!(
            tokio::time::timeout(Duration::from_millis(10), rx.recv())
                .await
                .is_err()
        );
    }

    // Given: started 後に終端を発行しない attempt / When: observer を drop / Then: Other の失敗を1件発行する
    #[tokio::test]
    async fn drop_without_terminal_emits_other_failure() {
        let bus = Arc::new(EventBus::new(8));
        let mut rx = bus.subscribe();
        let started = {
            let mut observer = observer(Some(bus), true);
            observer.emit_started();
            let started = next_provider_event(&mut rx).await;
            drop(observer);
            started
        };

        let ProviderEvent::RequestStarted { request_id, .. } = started else {
            panic!("started を期待")
        };
        assert!(matches!(
            next_provider_event(&mut rx).await,
            ProviderEvent::RequestFailed { request_id: failed_id, failure: ProviderFailureKind::Other, .. }
                if failed_id == request_id
        ));
    }

    // Given: 正常完了済み attempt / When: observer を drop / Then: 追加の終端イベントを発行しない
    #[tokio::test]
    async fn drop_after_completed_emits_nothing_more() {
        let bus = Arc::new(EventBus::new(8));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), false);
        observer.emit_started();
        let _ = next_provider_event(&mut rx).await;
        observer.emit_completed(&Usage::default(), FinishReason::Stop);
        let _ = next_provider_event(&mut rx).await;

        drop(observer);

        assert!(
            tokio::time::timeout(Duration::from_millis(10), rx.recv())
                .await
                .is_err()
        );
    }

    // Given: EventBus 未設定の attempt / When: 全観測操作と drop / Then: panic せず no-op になる
    #[test]
    fn observer_without_bus_is_noop() {
        let mut observer = observer(None, true);
        observer.emit_started();
        observer.note_delta(&StreamEvent::TextDelta {
            text: "x".to_string(),
        });
        observer.note_generation(&StreamEvent::TextDelta {
            text: "x".to_string(),
        });
        observer.emit_failed(&ProviderError::Timeout);
    }

    fn reasoning(text: &str) -> StreamEvent {
        StreamEvent::ReasoningDelta {
            text: text.to_string(),
        }
    }

    fn text(text: &str) -> StreamEvent {
        StreamEvent::TextDelta {
            text: text.to_string(),
        }
    }

    fn usage(output_tokens: u64, reasoning_tokens: Option<u64>) -> Usage {
        Usage {
            context_tokens: None,
            input_tokens: 10,
            output_tokens,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens,
        }
    }

    fn completed_generation(event: &ProviderEvent) -> Option<event_bus::GenerationObservation> {
        match event {
            ProviderEvent::RequestCompleted { generation, .. } => *generation,
            other => panic!("RequestCompleted を期待: {other:?}"),
        }
    }

    /// Drains the attempt events up to and including `RequestCompleted`.
    async fn next_completed(rx: &mut event_bus::EventReceiver) -> ProviderEvent {
        loop {
            match rx.recv().await.expect("観測イベントを受信できる").kind {
                EventKind::Provider(event @ ProviderEvent::RequestCompleted { .. }) => {
                    return event;
                }
                EventKind::Provider(_) | EventKind::Diagnostic(_) => continue,
                other => panic!("attempt 以外のイベントを受信しました: {other:?}"),
            }
        }
    }

    // Given: paused time 上の streaming attempt で reasoning が先に届き text が後から届く
    // When: 各受信単位を分けて記録し完了する
    // Then: 新 TTFT は reasoning 到達時点、従来 TTFT は text 到達時点で、別々に観測される
    #[tokio::test(start_paused = true)]
    async fn generation_ttft_counts_reasoning_while_the_old_ttft_waits_for_visible_text() {
        let bus = Arc::new(EventBus::new(16));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), true);
        observer.emit_started();
        let _ = next_provider_event(&mut rx).await;
        tokio::time::advance(Duration::from_millis(4)).await;
        observer.begin_generation_batch();
        let first = reasoning("考察");
        observer.note_delta(&first);
        observer.note_generation(&first);
        assert!(
            tokio::time::timeout(Duration::from_millis(1), rx.recv())
                .await
                .is_err()
        );
        tokio::time::advance(Duration::from_millis(7)).await;
        observer.begin_generation_batch();
        let visible = text("答え");
        observer.note_delta(&visible);
        observer.note_generation(&visible);
        assert!(matches!(
            next_provider_event(&mut rx).await,
            ProviderEvent::FirstTokenObserved { ttft_ms: 12, .. }
        ));
        tokio::time::advance(Duration::from_millis(89)).await;

        observer.emit_completed(&usage(20, Some(5)), FinishReason::Stop);

        assert_eq!(
            completed_generation(&next_completed(&mut rx).await),
            Some(event_bus::GenerationObservation {
                first_ms: 4,
                usable_span: true,
            })
        );
    }

    // Given: 同一の受信単位に複数の有効差分が入っている attempt
    // When: その単位だけを記録し、後続の単位で別の差分を記録せずに完了する
    // Then: 新 TTFT は観測されるが、生成区間は使えない（単発のまとめ送りを速度と誤認しない）
    #[tokio::test(start_paused = true)]
    async fn deltas_in_one_receive_unit_do_not_make_a_usable_span() {
        let bus = Arc::new(EventBus::new(16));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), true);
        observer.emit_started();
        let _ = next_provider_event(&mut rx).await;
        tokio::time::advance(Duration::from_millis(30)).await;
        observer.begin_generation_batch();
        for event in [reasoning("考"), reasoning("察"), text("答え")] {
            observer.note_delta(&event);
            observer.note_generation(&event);
        }
        tokio::time::advance(Duration::from_millis(500)).await;

        observer.emit_completed(&usage(40, Some(2)), FinishReason::Stop);

        assert_eq!(
            completed_generation(&next_completed(&mut rx).await),
            Some(event_bus::GenerationObservation {
                first_ms: 30,
                usable_span: false,
            })
        );
    }

    // Given: 同一の受信単位の差分の後に、同じ ms のまま別単位の差分が届く attempt
    // When: 完了する / Then: ms 精度で区別できないので生成区間は使えない
    #[tokio::test(start_paused = true)]
    async fn a_later_unit_in_the_same_millisecond_is_not_a_usable_span() {
        let bus = Arc::new(EventBus::new(16));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), true);
        observer.emit_started();
        let _ = next_provider_event(&mut rx).await;
        tokio::time::advance(Duration::from_millis(30)).await;
        observer.begin_generation_batch();
        let first = reasoning("考");
        observer.note_generation(&first);
        observer.begin_generation_batch();
        let second = text("え");
        observer.note_generation(&second);
        tokio::time::advance(Duration::from_millis(100)).await;

        observer.emit_completed(&usage(10, Some(2)), FinishReason::Stop);

        assert_eq!(
            completed_generation(&next_completed(&mut rx).await),
            Some(event_bus::GenerationObservation {
                first_ms: 30,
                usable_span: false,
            })
        );
    }

    // Given: usage が正の reasoning 内訳を報告したが reasoning 差分は一度も届かなかった attempt
    // When: 完了する / Then: 新 TTFT は観測されても生成区間は使えない（隠れた推論を可視出力の時間だけで割らない）
    #[tokio::test(start_paused = true)]
    async fn unobserved_reasoning_makes_the_span_unusable() {
        let bus = Arc::new(EventBus::new(16));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), true);
        observer.emit_started();
        let _ = next_provider_event(&mut rx).await;
        tokio::time::advance(Duration::from_millis(50)).await;
        observer.begin_generation_batch();
        let first = text("答え");
        observer.note_delta(&first);
        observer.note_generation(&first);
        tokio::time::advance(Duration::from_millis(200)).await;
        observer.begin_generation_batch();
        let second = text("の続き");
        observer.note_generation(&second);
        tokio::time::advance(Duration::from_millis(250)).await;

        observer.emit_completed(&usage(30, Some(20)), FinishReason::Stop);

        assert_eq!(
            completed_generation(&next_completed(&mut rx).await),
            Some(event_bus::GenerationObservation {
                first_ms: 50,
                usable_span: false,
            })
        );
    }

    // Given: 非 streaming の attempt に有効差分を記録する / When: 完了する
    // Then: 生成の観測は作られない
    #[tokio::test(start_paused = true)]
    async fn non_streaming_attempt_observes_no_generation() {
        let bus = Arc::new(EventBus::new(16));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), false);
        observer.emit_started();
        let _ = next_provider_event(&mut rx).await;
        tokio::time::advance(Duration::from_millis(5)).await;
        observer.begin_generation_batch();
        let first = text("a");
        observer.note_generation(&first);
        tokio::time::advance(Duration::from_millis(5)).await;
        observer.begin_generation_batch();
        let second = text("b");
        observer.note_generation(&second);

        observer.emit_completed(&usage(10, None), FinishReason::Stop);

        assert_eq!(completed_generation(&next_completed(&mut rx).await), None);
    }

    // Given: 空差分と ID だけの tool 差分だけが届く attempt
    // When: 完了する / Then: 生成の観測は作られない
    #[tokio::test(start_paused = true)]
    async fn empty_deltas_and_bare_tool_ids_are_not_generation_output() {
        let bus = Arc::new(EventBus::new(16));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), true);
        observer.emit_started();
        let _ = next_provider_event(&mut rx).await;
        tokio::time::advance(Duration::from_millis(5)).await;
        observer.begin_generation_batch();
        for event in [
            text(""),
            reasoning(""),
            StreamEvent::ToolCallDelta {
                index: 0,
                id: Some("call-1".to_string()),
                name: None,
                arguments_delta: String::new(),
            },
        ] {
            observer.note_delta(&event);
            observer.note_generation(&event);
        }

        observer.emit_completed(&usage(0, None), FinishReason::ToolUse);

        assert_eq!(completed_generation(&next_completed(&mut rx).await), None);
    }

    // Given: tool 呼び出しの名前だけが先に届き、後から引数断片が別の受信単位で届く attempt
    // When: 完了する / Then: 名前の断片を最初の生成出力として観測し、後続の引数断片で区間が使えるようになる
    #[tokio::test(start_paused = true)]
    async fn a_tool_name_then_argument_fragment_is_a_usable_generation_span() {
        let bus = Arc::new(EventBus::new(16));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), true);
        observer.emit_started();
        let _ = next_provider_event(&mut rx).await;
        tokio::time::advance(Duration::from_millis(12)).await;
        observer.begin_generation_batch();
        let name = StreamEvent::ToolCallDelta {
            index: 0,
            id: Some("call-1".to_string()),
            name: Some("read_file".to_string()),
            arguments_delta: String::new(),
        };
        observer.note_delta(&name);
        observer.note_generation(&name);
        tokio::time::advance(Duration::from_millis(60)).await;
        observer.begin_generation_batch();
        let arguments = StreamEvent::ToolCallDelta {
            index: 0,
            id: None,
            name: None,
            arguments_delta: "{\"path\":".to_string(),
        };
        observer.note_generation(&arguments);

        observer.emit_completed(&usage(15, None), FinishReason::ToolUse);

        assert_eq!(
            completed_generation(&next_completed(&mut rx).await),
            Some(event_bus::GenerationObservation {
                first_ms: 12,
                usable_span: true,
            })
        );
    }

    // Given: 使えていた attempt を再送する
    // When: restart_attempt の後に新しい attempt を完了する
    // Then: 前の attempt の観測は持ち越されない
    #[tokio::test(start_paused = true)]
    async fn restart_attempt_discards_the_generation_observation() {
        let bus = Arc::new(EventBus::new(16));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), true);
        observer.emit_started();
        let _ = next_provider_event(&mut rx).await;
        tokio::time::advance(Duration::from_millis(10)).await;
        observer.begin_generation_batch();
        let first = reasoning("考");
        observer.note_generation(&first);
        tokio::time::advance(Duration::from_millis(20)).await;
        observer.begin_generation_batch();
        let second = text("え");
        observer.note_generation(&second);

        observer.restart_attempt();
        observer.emit_started();
        let started = next_provider_event(&mut rx).await;
        tokio::time::advance(Duration::from_millis(100)).await;
        observer.emit_completed(&usage(10, None), FinishReason::Stop);

        let ProviderEvent::RequestStarted { request_id, .. } = started else {
            panic!("started を期待")
        };
        let ProviderEvent::RequestCompleted {
            request_id: completed_id,
            generation,
            ..
        } = next_provider_event(&mut rx).await
        else {
            panic!("completed を期待")
        };
        assert_eq!(completed_id, request_id);
        assert_eq!(generation, None);
    }

    // Given: usage 未報告で終端する streaming attempt
    // When: 有効差分を時間を分けて記録して完了する
    // Then: 新 TTFT は観測され、usage 未報告のフラグは変わらない
    #[tokio::test(start_paused = true)]
    async fn generation_ttft_is_observed_even_when_usage_is_missing() {
        let bus = Arc::new(EventBus::new(16));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus), true);
        observer.emit_started();
        let _ = next_provider_event(&mut rx).await;
        tokio::time::advance(Duration::from_millis(9)).await;
        observer.begin_generation_batch();
        let first = reasoning("考");
        observer.note_generation(&first);
        tokio::time::advance(Duration::from_millis(40)).await;
        observer.mark_usage_missing();

        observer.emit_completed(&usage(0, None), FinishReason::Stop);

        let event = next_completed(&mut rx).await;
        let ProviderEvent::RequestCompleted {
            generation,
            usage_reported,
            ..
        } = event
        else {
            unreachable!()
        };
        assert_eq!(
            generation,
            Some(event_bus::GenerationObservation {
                first_ms: 9,
                usable_span: false,
            })
        );
        assert!(!usage_reported);
    }
}
