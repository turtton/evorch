//! 永続化するエンティティを定義します。
use std::time::SystemTime;

use event_bus::{
    AgentMessageEvent, CompactionEvent, EventKind, LifecycleEvent, MessageEvent, ProviderEvent,
    ToolEvent,
};

use crate::error::StorageError;

macro_rules! string_enum {
    ($name:ident { $($variant:ident => $value:literal),+ $(,)? }) => {
        impl $name {
            /// SQLite に保存する文字列表現を返します。
            #[must_use]
            pub const fn as_str(&self) -> &'static str {
                match self {
                    $(Self::$variant => $value,)+
                }
            }

            /// SQLite の文字列表現から値を復元します。
            #[must_use]
            #[allow(
                clippy::should_implement_trait,
                reason = "the storage contract requires this Option-returning inherent method"
            )]
            pub fn from_str(value: &str) -> Option<Self> {
                match value {
                    $($value => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }

        impl std::str::FromStr for $name {
            type Err = ();

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::from_str(value).ok_or(())
            }
        }
    };
}

/// セッションの永続化状態です。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    /// 実行中です。
    Running,
    /// 別エージェントへ委譲済みです。
    Delegated,
    /// 正常に完了しました。
    Completed,
    /// 失敗しました。
    Failed,
}

string_enum!(SessionStatus {
    Running => "running",
    Delegated => "delegated",
    Completed => "completed",
    Failed => "failed",
});

#[path = "entity/task.rs"]
mod task;
pub use task::{TaskContinuation, TaskRecord, TaskStatus};

/// エージェント実行の永続化状態です。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentRunStatus {
    /// 実行中です。
    Running,
    /// 正常に完了しました。
    Completed,
    /// 失敗しました。
    Failed,
}

string_enum!(AgentRunStatus {
    Running => "running",
    Completed => "completed",
    Failed => "failed",
});

/// メッセージの送信主体です。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageRole {
    /// ユーザーからのメッセージです。
    User,
    /// アシスタントからのメッセージです。
    Assistant,
    /// システムからのメッセージです。
    System,
    /// ツールからのメッセージです。
    Tool,
}

string_enum!(MessageRole {
    User => "user",
    Assistant => "assistant",
    System => "system",
    Tool => "tool",
});

/// セッションの永続化レコードです。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    /// セッション識別子です。
    pub id: String,
    /// 親セッション識別子です。
    pub parent_id: Option<String>,
    /// セッション状態です。
    pub status: SessionStatus,
    /// 失敗理由です。
    pub failure_reason: Option<String>,
    /// 委譲先です。
    pub delegated_to: Option<String>,
    /// 保存済みイベントの累積バイト数です。
    pub total_event_bytes: u64,
    /// 作成日時です。
    pub created_at: SystemTime,
    /// 更新日時です。
    pub updated_at: SystemTime,
}

/// メッセージの永続化レコードです。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageRecord {
    /// メッセージ識別子です。
    pub id: String,
    /// 所属セッション識別子です。
    pub session_id: String,
    /// 送信主体です。
    pub role: MessageRole,
    /// メッセージ本文です。
    pub content: String,
    /// 推論内容です。
    pub reasoning: Option<String>,
    /// 作成日時です。
    pub created_at: SystemTime,
    /// 更新日時です。
    pub updated_at: SystemTime,
}

/// エージェント実行の永続化レコードです。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunRecord {
    /// 実行識別子です。
    pub id: String,
    /// 所属セッション識別子です。
    pub session_id: String,
    /// プロバイダー名です。
    pub provider: String,
    /// モデル名です。
    pub model: String,
    /// 実行状態です。
    pub status: AgentRunStatus,
    /// 開始日時です。
    pub started_at: SystemTime,
    /// 終了日時です。
    pub finished_at: Option<SystemTime>,
}

/// カタログ更新の永続化レコードです。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogUpdateRecord {
    /// 更新元を識別する文字列です。
    pub source: String,
    /// 更新後のモデル数です。
    pub model_count: u32,
    /// 更新の詳細です。
    pub detail: String,
    /// 更新を記録した Unix epoch ナノ秒です。
    pub recorded_at_ns: i64,
}

/// Sanitize persisted tool payloads without changing the live event or protocol identifiers.
pub(crate) fn redact_tool_event(event: &event_bus::Event) -> event_bus::Event {
    let mut persisted = event.clone();
    let redactor = secret_guard::SecretRedactor::from_env();
    match &mut persisted.kind {
        EventKind::Tool(
            ToolEvent::ToolStarted { input, .. } | ToolEvent::ApprovalRequested { input, .. },
        ) => {
            if let Some(input) = input {
                redactor.redact_json(input);
            }
        }
        // Failed calls can arrive without a pre-sanitized copy from the
        // executor. A first replacement may expose the next credential.
        EventKind::Tool(ToolEvent::ToolCompleted { output, detail, .. }) => {
            if let Some(output) = output {
                *output = secret_guard::redact_text_to_fixed_point(&redactor, output).text;
            }
            if let Some(detail) = detail {
                secret_guard::redact_json_to_fixed_point(&redactor, detail);
            }
        }
        _ => {}
    }
    persisted
}

/// Fail-closed checks for entities that do not support redacted persistence.
#[derive(Debug)]
pub(crate) struct SecretGuard {
    redactor: secret_guard::SecretRedactor,
}

impl SecretGuard {
    pub(crate) fn from_env() -> Self {
        Self {
            redactor: secret_guard::SecretRedactor::from_env(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_known_values(values: impl IntoIterator<Item = String>) -> Self {
        Self {
            redactor: secret_guard::SecretRedactor::with_known_values(values),
        }
    }

    /// メッセージレコードの `content` / `reasoning` が永続化可能か検査します。
    pub(crate) fn check_message_record(&self, record: &MessageRecord) -> Result<(), StorageError> {
        self.check_text("message", "content", &record.content)?;
        if let Some(reasoning) = &record.reasoning {
            self.check_text("message", "reasoning", reasoning)?;
        }
        Ok(())
    }

    /// 永続化対象イベントの human-readable text（`MessageDelta` / `ReasoningDelta` の
    /// `delta` と `reason` 系 field）が serialize / INSERT 可能か検査します。
    pub(crate) fn check_event_kind(&self, kind: &EventKind) -> Result<(), StorageError> {
        // reason / delta 系の自由文字列 field を明示列挙する。新しい text field を持つ
        // variant が event-bus へ追加されたらここへも検査を追加すること。
        match kind {
            EventKind::Tool(ToolEvent::UserQuestionUpdated { question }) => {
                let payload = serde_json::to_string(question)
                    .map_err(|e| StorageError::Serialization(e.to_string()))?;
                self.check_text("event", "UserQuestionUpdated", &payload)
            }
            EventKind::Tool(ToolEvent::ArtifactsPresented { presentation, .. }) => {
                let payload = serde_json::to_string(presentation)
                    .map_err(|e| StorageError::Serialization(e.to_string()))?;
                self.check_text("event", "ArtifactsPresented", &payload)
            }
            EventKind::Ledger(event_bus::LedgerEvent::RunLedgerAppended { body, .. }) => {
                self.check_text("event", "RunLedgerAppended.body", body)
            }

            EventKind::Diagnostic(event) => {
                let payload = serde_json::to_string(event)
                    .map_err(|error| StorageError::Serialization(error.to_string()))?;
                self.check_text("event", "Diagnostic.payload", &payload)
            }
            EventKind::Lifecycle(LifecycleEvent::Failed { reason, .. }) => {
                self.check_text("event", "Failed.reason", reason)
            }
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                reason: Some(reason),
                ..
            }) => self.check_text("event", "AgentRunStateChanged.reason", reason),
            EventKind::Lifecycle(LifecycleEvent::RoutingDecision { reason, .. }) => {
                self.check_text("event", "RoutingDecision.reason", reason)
            }
            EventKind::Lifecycle(LifecycleEvent::TaskPromptPublished {
                prompt,
                user_text,
                skills,
                ..
            }) => {
                self.check_text("event", "TaskPromptPublished.prompt", prompt)?;
                if let Some(user_text) = user_text {
                    self.check_text("event", "TaskPromptPublished.user_text", user_text)?;
                }
                skills.iter().try_for_each(|skill| {
                    self.check_text("event", "TaskPromptPublished.skills", skill)
                })
            }
            EventKind::Message(MessageEvent::InputPresented { source, text, .. }) => {
                // Exhaustive, so that a new string field cannot be added unscanned.
                let event_bus::PresentedInput {
                    kind: _,
                    topic,
                    summary,
                    sender_run_id,
                    sender_thread_id,
                    lane_id,
                    item_id,
                    truncated_from_bytes: _,
                } = source;
                for field in [
                    topic,
                    summary,
                    sender_run_id,
                    sender_thread_id,
                    lane_id,
                    item_id,
                ]
                .into_iter()
                .flatten()
                {
                    self.check_text("event", "InputPresented.source", field)?;
                }
                self.check_text("event", "InputPresented.text", text)
            }
            EventKind::Message(MessageEvent::MessageCompleted { text, .. }) => {
                self.check_text("event", "MessageCompleted.text", text)
            }
            EventKind::Message(MessageEvent::ReasoningCompleted { text, .. }) => {
                self.check_text("event", "ReasoningCompleted.text", text)
            }
            EventKind::Message(MessageEvent::FinalResultPublished { text, .. }) => {
                self.check_text("event", "FinalResultPublished.text", text)
            }
            EventKind::Message(MessageEvent::MessagePart { text, .. }) => {
                self.check_text("event", "MessagePart.text", text)
            }
            EventKind::Message(MessageEvent::MessageDelta { delta, .. }) => {
                self.check_text("event", "MessageDelta.delta", delta)
            }
            EventKind::Message(MessageEvent::ReasoningDelta { delta, .. }) => {
                self.check_text("event", "ReasoningDelta.delta", delta)
            }
            EventKind::Message(MessageEvent::ToolCallDelta {
                arguments_delta, ..
            }) => self.check_text("event", "ToolCallDelta.arguments_delta", arguments_delta),
            EventKind::Tool(ToolEvent::ShellJobOutput { chunk, .. }) => {
                self.check_text("event", "ShellJobOutput.chunk", chunk)
            }
            EventKind::Tool(ToolEvent::ExecutionDenied { reason, .. }) => {
                self.check_text("event", "ExecutionDenied.reason", reason)
            }
            EventKind::Provider(ProviderEvent::ProviderFallback { reason, .. }) => {
                self.check_text("event", "ProviderFallback.reason", reason)
            }
            EventKind::Provider(ProviderEvent::RequestCompleted { finish_reason, .. }) => {
                // providers::observe::emit_completed は canonical ラベル（未知の理由は
                // `other`）だけを書くが、他の発行元に備えて検査する。
                self.check_text("event", "RequestCompleted.finish_reason", finish_reason)
            }
            // 失敗詳細は provider のエラー本文を含み得る (providers::observe で秘匿化済み)。
            EventKind::Provider(ProviderEvent::RequestFailed {
                detail: Some(detail),
                ..
            }) => self.check_text("event", "RequestFailed.detail", detail),
            // AgentMessage の本文は MessageDelta と同様の自由文字列であり、
            // bus / storage へ流れるため fail-closed で走査する。
            EventKind::AgentMessage(AgentMessageEvent::Delivered { message, .. }) => {
                self.check_text("event", "AgentMessage.content", &message.content)
            }
            // Compaction の summary は会話由来の自由文字列であり、
            // checkpoint / run の識別子も同様に fail-closed で走査する。
            EventKind::Compaction(CompactionEvent::Compacted {
                run_id,
                checkpoint_id,
                summary,
                ..
            }) => {
                self.check_text("event", "Compacted.summary", summary)?;
                self.check_text("event", "Compacted.checkpoint_id", checkpoint_id)?;
                self.check_text("event", "Compacted.run_id", run_id)
            }
            EventKind::Compaction(CompactionEvent::Progress { delta, .. }) => {
                self.check_text("event", "CompactionProgress.delta", delta)
            }
            EventKind::Compaction(CompactionEvent::Aborted { .. }) => Ok(()),
            EventKind::Message(MessageEvent::StreamRetried { .. })
            | EventKind::Lifecycle(_)
            | EventKind::Tool(_)
            | EventKind::Provider(_)
            | EventKind::Usage(_)
            | EventKind::Fault(_) => Ok(()),
            // Orchestrator は goal 本文・findings・detail 等の自由文字列を
            // payload 全体で保持するため、serialize 結果ごと fail-closed で
            // 走査する。
            EventKind::Orchestrator(event) => {
                let payload = serde_json::to_string(event)
                    .map_err(|error| StorageError::Serialization(error.to_string()))?;
                self.check_text("event", "Orchestrator.payload", &payload)
            }
            // Lane events carry identifiers and enums; scanned whole so a future
            // free-text field is covered without another arm.
            EventKind::Ledger(event) => {
                let payload = serde_json::to_string(event)
                    .map_err(|error| StorageError::Serialization(error.to_string()))?;
                self.check_text("event", "Ledger.payload", &payload)
            }
            // Identifiers, labels and enums only; scanned whole so a future text field is
            // covered without another arm.
            EventKind::PullRequest(event) => {
                let payload = serde_json::to_string(event)
                    .map_err(|error| StorageError::Serialization(error.to_string()))?;
                self.check_text("event", "PullRequest.payload", &payload)
            }
            // Titles, descriptions, results and blockers are free text written by the model.
            EventKind::ConversationPlan(event) => {
                let payload = serde_json::to_string(event)
                    .map_err(|error| StorageError::Serialization(error.to_string()))?;
                self.check_text("event", "ConversationPlan.payload", &payload)
            }
            EventKind::ReminderChanged {
                thread_id,
                reminder_id,
                ..
            } => {
                self.check_text("event", "ReminderChanged.thread_id", thread_id)?;
                self.check_text("event", "ReminderChanged.reminder_id", reminder_id)
            }
        }
    }

    pub(crate) fn check_text(
        &self,
        entity: &'static str,
        field: &'static str,
        text: &str,
    ) -> Result<(), StorageError> {
        match self.redactor.detect(text) {
            Some(rule) => Err(StorageError::SecretDetected {
                entity,
                field,
                rule,
            }),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use event_bus::{CompactionReason, FaultEvent};

    const KNOWN_VALUE: &str = "evorch-known-credential-fixture-value-0123456789";

    #[test]
    fn serialized_text_is_rejected_only_at_a_valid_escaped_boundary() {
        let guard = SecretGuard::with_known_values([]);
        let suffix = ["gh", "p_", &"Z".repeat(36)].concat();
        let ordinary = serde_json::json!({"label": format!(r"\n{suffix}")}).to_string();
        assert!(guard.check_text("message", "content", &ordinary).is_ok());
        let protected = serde_json::json!({"label": format!("\n{suffix}")}).to_string();
        assert!(matches!(
            guard.check_text("message", "content", &protected),
            Err(StorageError::SecretDetected {
                rule: secret_guard::SecretRule::ApiKeyShape("github-token"),
                ..
            })
        ));
    }

    #[test]
    fn event_check_covers_reason_and_delta_fields_and_skips_typed_only_variants() {
        // Given: 既知値を注入した guard と各イベント variant
        let guard = SecretGuard::with_known_values([KNOWN_VALUE.to_owned()]);
        let cases: [(&str, EventKind); 10] = [
            (
                "TaskPromptPublished.prompt",
                LifecycleEvent::TaskPromptPublished {
                    run_id: "run-1".into(),
                    parent_run_id: None,
                    agent_name: "Worker".into(),
                    role: "worker".into(),
                    prompt: format!("task {KNOWN_VALUE}"),
                    user_text: None,
                    skills: Vec::new(),
                }
                .into(),
            ),
            (
                "MessageCompleted.text",
                MessageEvent::MessageCompleted {
                    run_id: "run-1".into(),
                    text: format!("result {KNOWN_VALUE}"),
                }
                .into(),
            ),
            (
                "FinalResultPublished.text",
                MessageEvent::FinalResultPublished {
                    run_id: "run-1".into(),
                    text: format!("result {KNOWN_VALUE}"),
                }
                .into(),
            ),
            (
                "Failed.reason",
                LifecycleEvent::Failed {
                    session_id: "s".into(),
                    reason: format!("boom {KNOWN_VALUE}"),
                }
                .into(),
            ),
            (
                "AgentRunStateChanged.reason",
                LifecycleEvent::AgentRunStateChanged {
                    run_id: "r".into(),
                    from: event_bus::AgentRunPhase::Running,
                    to: event_bus::AgentRunPhase::Error,
                    reason: Some(format!("die {KNOWN_VALUE}")),
                    waiting: None,
                }
                .into(),
            ),
            (
                "MessageDelta.delta",
                MessageEvent::MessageDelta {
                    delta: format!("out {KNOWN_VALUE}"),
                    run_id: None,
                }
                .into(),
            ),
            (
                "ReasoningDelta.delta",
                MessageEvent::ReasoningDelta {
                    delta: format!("think {KNOWN_VALUE}"),
                    run_id: None,
                }
                .into(),
            ),
            (
                "ExecutionDenied.reason",
                ToolEvent::ExecutionDenied {
                    tool_name: "t".into(),
                    call_id: "c".into(),
                    reason: format!("deny {KNOWN_VALUE}"),
                }
                .into(),
            ),
            (
                "ProviderFallback.reason",
                ProviderEvent::ProviderFallback {
                    from_provider: "a".into(),
                    to_provider: "b".into(),
                    reason: format!("flip {KNOWN_VALUE}"),
                }
                .into(),
            ),
            (
                "RequestCompleted.finish_reason",
                ProviderEvent::RequestCompleted {
                    generation: None,
                    cursor_transport: None,
                    usage_reported: true,
                    request_id: "q".into(),
                    provider: "p".into(),
                    profile: None,
                    protocol: "proto".into(),
                    model: "m".into(),
                    streaming: true,
                    duration_ms: 1,
                    input_tokens: 1,
                    output_tokens: 2,
                    cache_read_tokens: 3,
                    cache_write_tokens: 4,
                    finish_reason: format!("other {KNOWN_VALUE}"),
                    service_tier: None,
                    run_id: None,
                    purpose: None,
                    reasoning_tokens: None,
                    access_program: None,
                }
                .into(),
            ),
        ];

        // When / Then: 各 field 名付きで拒否される
        for (field, kind) in cases {
            let Err(StorageError::SecretDetected {
                entity,
                field: actual,
                ..
            }) = guard.check_event_kind(&kind)
            else {
                panic!("field {field} must be rejected");
            };
            assert_eq!(entity, "event");
            assert_eq!(actual, field);
        }

        // And: 型付き分類のみの variant と reason 未設定の variant は検査対象外
        let skipped: [EventKind; 2] = [
            FaultEvent::SubscriberLagged {
                subscriber_id: 1,
                skipped: 2,
            }
            .into(),
            LifecycleEvent::AgentRunStateChanged {
                run_id: "r".into(),
                from: event_bus::AgentRunPhase::Running,
                to: event_bus::AgentRunPhase::Running,
                reason: None,
                waiting: None,
            }
            .into(),
        ];
        for kind in skipped {
            guard
                .check_event_kind(&kind)
                .expect("typed-only variant must pass");
        }
    }

    #[test]
    fn event_check_rejects_secret_in_compaction_fields() {
        // Given: 既知値を注入した guard と Compaction イベント
        let guard = SecretGuard::with_known_values([KNOWN_VALUE.to_owned()]);
        let cases: [(&str, EventKind); 3] = [
            (
                "Compacted.summary",
                CompactionEvent::Compacted {
                    operation_id: "fixture-compaction".into(),
                    run_id: "r".into(),
                    reason: CompactionReason::Automatic,
                    threshold: 0.8,
                    context_window_tokens: 100,
                    window_source: event_bus::WindowSource::Default,
                    estimated_tokens_before: 90,
                    estimated_tokens_after: 30,
                    compacted_range_start: 0,
                    compacted_range_end: 3,
                    checkpoint_id: "cp".into(),
                    summary: format!("chat {KNOWN_VALUE}"),
                }
                .into(),
            ),
            (
                "Compacted.checkpoint_id",
                CompactionEvent::Compacted {
                    operation_id: "fixture-compaction".into(),
                    run_id: "r".into(),
                    reason: CompactionReason::Automatic,
                    threshold: 0.8,
                    context_window_tokens: 100,
                    window_source: event_bus::WindowSource::Default,
                    estimated_tokens_before: 90,
                    estimated_tokens_after: 30,
                    compacted_range_start: 0,
                    compacted_range_end: 3,
                    checkpoint_id: format!("cp {KNOWN_VALUE}"),
                    summary: "safe".into(),
                }
                .into(),
            ),
            (
                "Compacted.run_id",
                CompactionEvent::Compacted {
                    operation_id: "fixture-compaction".into(),
                    run_id: format!("run {KNOWN_VALUE}"),
                    reason: CompactionReason::Automatic,
                    threshold: 0.8,
                    context_window_tokens: 100,
                    window_source: event_bus::WindowSource::Default,
                    estimated_tokens_before: 90,
                    estimated_tokens_after: 30,
                    compacted_range_start: 0,
                    compacted_range_end: 3,
                    checkpoint_id: "cp".into(),
                    summary: "safe".into(),
                }
                .into(),
            ),
        ];

        // When / Then: 各 field 名付きで拒否される
        for (field, kind) in cases {
            let Err(StorageError::SecretDetected {
                entity,
                field: actual,
                ..
            }) = guard.check_event_kind(&kind)
            else {
                panic!("field {field} must be rejected");
            };
            assert_eq!(entity, "event");
            assert_eq!(actual, field);
        }
    }

    #[test]
    fn request_failed_detail_is_secret_guarded() {
        // Given: 既知値を注入した guard と、detail に既知 credential 値を含む RequestFailed
        let guard = SecretGuard::with_known_values([KNOWN_VALUE.to_owned()]);
        let failed = |detail: Option<String>| {
            EventKind::Provider(ProviderEvent::RequestFailed {
                cursor_transport: None,
                request_id: "req-1".into(),
                provider: "kimi-subscription".into(),
                profile: Some("kimi".into()),
                protocol: "openai-chat-completions".into(),
                model: "k3".into(),
                streaming: true,
                duration_ms: 1,
                failure: event_bus::ProviderFailureKind::Http { status: 403 },
                run_id: None,
                purpose: None,
                detail,
            })
        };

        // When / Then: credential を含む detail だけが field 名付きで拒否される
        let Err(StorageError::SecretDetected { field, .. }) =
            guard.check_event_kind(&failed(Some(format!("echo {KNOWN_VALUE}"))))
        else {
            panic!("credential を含む detail は拒否される");
        };
        assert_eq!(field, "RequestFailed.detail");
        assert!(
            guard
                .check_event_kind(&failed(Some("usage limit".into())))
                .is_ok()
        );
        assert!(guard.check_event_kind(&failed(None)).is_ok());
    }

    #[test]
    fn routing_decision_reason_is_secret_guarded() {
        // Given: 既知値を注入した guard と reason へ既知 credential 値を含む
        //        RoutingDecision イベント
        let guard = SecretGuard::with_known_values([KNOWN_VALUE.to_owned()]);
        let kind = EventKind::Lifecycle(LifecycleEvent::RoutingDecision {
            shape: "Direct".into(),
            reason: format!("matched {KNOWN_VALUE}"),
            source: event_bus::RoutingSource::LocalRule {
                rule: "direct-keyword:direct".into(),
            },
        });

        // When / Then: "RoutingDecision.reason" の field 名付きで拒否される
        let Err(StorageError::SecretDetected {
            entity,
            field: actual,
            ..
        }) = guard.check_event_kind(&kind)
        else {
            panic!("RoutingDecision.reason must be rejected");
        };
        assert_eq!(entity, "event");
        assert_eq!(actual, "RoutingDecision.reason");
    }

    #[test]
    fn message_record_check_reports_content_and_reasoning_fields() {
        // Given: guard と本文/推論へ既知値を含むレコード
        let guard = SecretGuard::with_known_values([KNOWN_VALUE.to_owned()]);
        let base = MessageRecord {
            id: "m".into(),
            session_id: "s".into(),
            role: MessageRole::Assistant,
            content: "safe".into(),
            reasoning: None,
            created_at: SystemTime::UNIX_EPOCH,
            updated_at: SystemTime::UNIX_EPOCH,
        };

        // When / Then: content / reasoning それぞれの field 名で拒否される
        let bad_content = MessageRecord {
            content: format!("say {KNOWN_VALUE}"),
            ..base.clone()
        };
        let Err(StorageError::SecretDetected { entity, field, .. }) =
            guard.check_message_record(&bad_content)
        else {
            panic!("content must be rejected");
        };
        assert_eq!((entity, field), ("message", "content"));

        let bad_reasoning = MessageRecord {
            reasoning: Some(format!("why {KNOWN_VALUE}")),
            ..base
        };
        let Err(StorageError::SecretDetected { entity, field, .. }) =
            guard.check_message_record(&bad_reasoning)
        else {
            panic!("reasoning must be rejected");
        };
        assert_eq!((entity, field), ("message", "reasoning"));
    }
}
