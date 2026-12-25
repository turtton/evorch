//! プロバイダ非依存の canonical メッセージモデルを定義します。

use serde::{Deserialize, Serialize};

use crate::responses_replay::CompactionOrigin;

pub mod video;

/// The reserved name under which the Claude Agent SDK backend records a tool call that is outside
/// the host catalog and that the Claude Code CLI itself rejected (ADR 0048, "Calls outside the
/// catalog"). It is no tool of the host and no alias of one: nothing dispatches it, and no host
/// catalog may contain it.
pub const SDK_UNAVAILABLE_TOOL: &str = "sdk_unavailable_tool";

/// 会話における発話者の役割。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// システムプロンプト。
    System,
    /// ユーザー入力。
    User,
    /// アシスタント応答。
    Assistant,
}

/// メッセージ本文を構成するコンテンツブロック。
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Image {
        media_type: String,
        data: String,
    },
    /// 平文テキスト。
    Text {
        /// ブロックの本文。
        text: String,
    },
    /// 思考 (reasoning) 内容。
    Reasoning {
        /// 思考の本文。
        text: String,
        /// Set only by a Chat Completions client on reasoning it generated; absent in records
        /// saved before it existed and on reasoning from other providers.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::reasoning_replay::deserialize_present"
        )]
        replay: Option<crate::reasoning_replay::ReplayMarker>,
    },
    /// Confirmed Responses native state; never a displayable reasoning projection.
    ResponsesReasoning {
        item: serde_json::Value,
        origin: crate::responses_replay::ResponsesReplayOrigin,
    },
    /// Anthropic response data retained for replay, including signed thinking.
    /// Only invalid tool input envelopes are normalized in storage/replay copies.
    Anthropic {
        block: serde_json::Value,
        /// Fingerprint of the provider input that produced this block.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix_hash: Option<String>,
    },
    /// 公式 compaction の暗号化状態。内容を解釈せず後続リクエストへ再生する。
    /// `origin` names the endpoint, account and editing interface the blob was produced under; a
    /// blob without one (saved before origins existed) is never replayed.
    Compaction {
        encrypted_content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<CompactionOrigin>,
    },
    /// ツール呼び出し要求。
    ToolUse {
        /// 呼び出し識別子。
        id: String,
        /// ツール名。
        name: String,
        /// ツールへの入力 (JSON 値)。
        input: serde_json::Value,
    },
    /// ツール実行結果。
    ToolResult {
        /// 対応する [`ContentBlock::ToolUse`] の識別子。
        tool_call_id: String,
        /// 実行結果の内容。
        content: Vec<ToolResultContent>,
        /// ツール実行がエラー終了したかどうか。
        is_error: bool,
    },
}

impl std::fmt::Debug for ContentBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Image { media_type, data } => f
                .debug_struct("Image")
                .field("media_type", media_type)
                .field("data", data)
                .finish(),
            Self::Text { text } => f.debug_struct("Text").field("text", text).finish(),
            Self::Reasoning { text, replay } => f
                .debug_struct("Reasoning")
                .field("text", text)
                .field("replay", replay)
                .finish(),
            // The native object is opaque, including future nested payloads.
            // Keep it out of Debug without changing its public type or serde.
            Self::ResponsesReasoning { origin, .. } => f
                .debug_struct("ResponsesReasoning")
                .field("item", &"<redacted Responses reasoning item>")
                .field("origin", origin)
                .finish(),
            Self::Anthropic { block, prefix_hash } => f
                .debug_struct("Anthropic")
                .field("block", block)
                .field("prefix_hash", prefix_hash)
                .finish(),
            Self::Compaction {
                encrypted_content,
                origin,
            } => f
                .debug_struct("Compaction")
                .field("encrypted_content", encrypted_content)
                .field("origin", origin)
                .finish(),
            Self::ToolUse { id, name, input } => f
                .debug_struct("ToolUse")
                .field("id", id)
                .field("name", name)
                .field("input", input)
                .finish(),
            Self::ToolResult {
                tool_call_id,
                content,
                is_error,
            } => f
                .debug_struct("ToolResult")
                .field("tool_call_id", tool_call_id)
                .field("content", content)
                .field("is_error", is_error)
                .finish(),
        }
    }
}

/// Replace only invalid tool argument envelopes, never repair partial arguments.
/// This is for storage/replay copies, not for deciding whether to execute a call.
pub fn normalize_tool_input(input: &mut serde_json::Value) {
    if !input.is_object() {
        *input = serde_json::Value::Object(serde_json::Map::new());
    }
}

/// Keep the tool block kinds in sync with Anthropic's receive-side validator.
pub fn normalize_anthropic_tool_input(block: &mut serde_json::Value) {
    if matches!(
        block["type"].as_str(),
        Some("tool_use" | "server_tool_use" | "mcp_tool_use")
    ) {
        normalize_tool_input(&mut block["input"]);
    }
}

impl ContentBlock {
    /// Normalize a storage/replay copy only, after extracting execution arguments.
    /// Object inputs and all non-input metadata (including opaque reasoning) stay intact.
    pub fn normalize_tool_input_for_replay(&mut self) {
        match self {
            Self::ToolUse { input, .. } => normalize_tool_input(input),
            Self::Anthropic { block, .. } => normalize_anthropic_tool_input(block),
            _ => {}
        }
    }

    /// Visible text; Anthropic text metadata has a separate canonical projection.
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text),
            _ => None,
        }
    }

    /// Displayable reasoning, excluding opaque redacted data and signatures.
    pub fn reasoning_text(&self) -> Option<&str> {
        match self {
            Self::Reasoning { text, .. } => Some(text),
            Self::Anthropic { block, .. } if block["type"] == "thinking" => {
                block["thinking"].as_str()
            }
            _ => None,
        }
    }

    /// Whether the block carries reasoning, including redacted provider state.
    pub fn is_reasoning(&self) -> bool {
        matches!(self, Self::Reasoning { .. })
            || matches!(self, Self::Anthropic { block, .. }
                if matches!(block["type"].as_str(), Some("thinking" | "redacted_thinking")))
    }
}

/// ツール実行結果の内容要素。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolResultContent {
    /// 平文テキスト。
    Text {
        /// 内容の本文。
        text: String,
    },
    /// Base64 image. `source` is a local file the image can be read from again;
    /// it is never sent to a provider.
    Image {
        media_type: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// Reference to a video the tool opened; the bytes are never part of the canonical
    /// history. Only a provider with native video reading sends it as such; everything
    /// else carries the note of [`Self::text_or_image_note`].
    Video {
        video_id: String,
        media_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
}

impl ToolResultContent {
    /// Text that stands in for this part where image data cannot be carried.
    pub fn text_or_image_note(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Text { text } => text.into(),
            Self::Image {
                media_type, source, ..
            } => match source {
                Some(source) => format!("[image {media_type}: {source}]").into(),
                None => format!("[image {media_type}]").into(),
            },
            Self::Video {
                media_type, source, ..
            } => match source {
                Some(source) => format!("[video {media_type}: {source}]").into(),
                None => format!("[video {media_type}]").into(),
            },
        }
    }
}

impl ContentBlock {
    /// The block with image data replaced by short notes, for transcripts and
    /// evidence that must not carry base64 payloads.
    pub fn without_image_data(&self) -> Self {
        match self {
            Self::Image { media_type, .. } => Self::Text {
                text: format!("[image {media_type}]"),
            },
            Self::ToolResult {
                tool_call_id,
                content,
                is_error,
            } => Self::ToolResult {
                tool_call_id: tool_call_id.clone(),
                content: content
                    .iter()
                    .map(|part| match part {
                        ToolResultContent::Text { .. } => part.clone(),
                        ToolResultContent::Image { .. } | ToolResultContent::Video { .. } => {
                            ToolResultContent::Text {
                                text: part.text_or_image_note().into_owned(),
                            }
                        }
                    })
                    .collect(),
                is_error: *is_error,
            },
            _ => self.clone(),
        }
    }
}

/// 1 つの発話メッセージ。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// 発話者の役割。
    pub role: Role,
    /// 本文を構成するブロック列。
    pub content: Vec<ContentBlock>,
}

/// 呼び出し可能なツールの定義。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// ツール名。
    pub name: String,
    /// ツールの説明。
    pub description: String,
    /// Responses' apply_patch converter needs presence separately from text:
    /// an explicit override may equal the canonical JSON description.
    #[serde(default, skip_serializing_if = "description_not_overridden")]
    pub description_overridden: bool,
    /// Internal mark, never sent: this build owns the tool, reads a `null` in a
    /// closed record's optional field as omitted, and the Codex projection of
    /// `input_schema` ([`crate::wire::responses::project_closed_optionals`]) differs
    /// from it. Only a marked tool is projected for Codex; an absent mark is false.
    #[serde(default, skip_serializing_if = "description_not_overridden")]
    pub codex_nullable_closed_v1: bool,
    /// 入力の JSON Schema。
    pub input_schema: serde_json::Value,
}

fn description_not_overridden(value: &bool) -> bool {
    !value
}

impl ToolSpec {
    /// Sets the Codex mark for a build-owned tool whose `null`s the receiving side reads
    /// as omitted: set exactly when the Codex projection differs from the canonical schema,
    /// so a tool the projection leaves alone stays unmarked and serializes as before.
    #[must_use]
    pub fn with_codex_nullable_closed_mark(mut self) -> Self {
        self.codex_nullable_closed_v1 =
            crate::wire::responses::project_closed_optionals(&self.input_schema)
                != self.input_schema;
        self
    }
}

/// トークン使用量。
///
/// Counts are reported by the provider, normalized to total input (including
/// cache reads and writes). Cache fields are subtotals, never extra context.
/// OpenAI/Codex/Kimi already include caches in prompt/input tokens. Anthropic's
/// separate input, cache-read and cache-creation counts are summed once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Usage {
    /// Total input tokens, including cache reads and cache creation.
    pub input_tokens: u64,
    /// 生成された出力トークン数。
    pub output_tokens: u64,
    /// キャッシュ読み出しで賄われたトークン数。
    pub cache_read_tokens: u64,
    /// キャッシュへの書き込み (作成) トークン数。
    pub cache_write_tokens: u64,
    /// `output_tokens` のうち reasoning に使われた数。provider が内訳を
    /// 報告しない場合は `None` (0 と区別する)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// Tokens the conversation occupies after this response, when the provider
    /// reports it separately because `input_tokens + output_tokens` is not the
    /// context size. Cursor sums every model call of an agent turn into the
    /// turn's input, which far exceeds the context it actually holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
}

/// 応答の終了理由。
///
/// プロバイダ固有の未知の値は [`FinishReason::Other`] に吸収される。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// 自然な完了。
    Stop,
    /// トークン数上限に到達。
    Length,
    /// ツール呼び出しによる終了。
    ToolUse,
    /// コンテンツフィルタによる停止。
    ContentFilter,
    /// 上記以外のプロバイダ固有の理由。
    Other(String),
}

/// 観測相関のためのコンテキスト。
///
/// 内部メタデータであり、プロバイダ
/// リクエスト attempt の観測イベント ([`RequestStarted`] / `FirstTokenObserved`
/// / `RequestCompleted` / `RequestFailed` — `event_bus` crate 参照) へ
/// `run_id` を相関させるためのもの。
/// OpenAI wire では run ID を、Codex wire ではその UUIDv5 を `prompt_cache_key` にも使用する。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ObservationContext {
    /// 相関先の agent run ID。
    pub run_id: String,
    /// 呼び出しの目的。usage 集計で本処理と付随コストを区別する。
    #[serde(default)]
    pub purpose: event_bus::RequestPurpose,
    /// Prompt provenance carried outside canonical messages and provider model input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<RequestTurnContext>,
    /// Where the provider attempts made for this call are noted, for a caller
    /// that must later say which attempts served it. Observation only: never
    /// part of a wire request. Two logs always compare equal, so contexts that
    /// both carry one are equal regardless of its contents.
    #[serde(skip)]
    pub attempts: Option<AttemptLog>,
    /// Run-owned input diagnosis state, attached to Agent requests only. Observation only:
    /// it never reaches a wire request, and two contexts never differ because of it.
    #[serde(skip)]
    pub cache_observation: Option<crate::cache_observation::AgentCacheObservation>,
    /// The run's reasoning pin, attached to Agent requests only. Observation only like the
    /// field above: the Claude API-key backend reads and writes it to keep a run's reasoning
    /// controls stable; it never reaches a wire request itself, and two contexts never differ
    /// because of it.
    #[serde(skip)]
    pub reasoning_pin: Option<crate::reasoning_pin::ReasoningPinCell>,
}

/// The observation handle is a side channel: a live context (with one) and a restored one
/// (without) are the same context.
impl PartialEq for ObservationContext {
    fn eq(&self, other: &Self) -> bool {
        self.run_id == other.run_id
            && self.purpose == other.purpose
            && self.turn == other.turn
            && self.attempts == other.attempts
    }
}

impl Eq for ObservationContext {}

/// One provider attempt made for a call, as its observer saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptRecord {
    /// The attempt's `request_id`, shared with its provider events and its
    /// `usage_requests` row.
    pub request_id: String,
    pub provider: String,
    pub profile: Option<String>,
    pub protocol: String,
    pub model: String,
    pub streaming: bool,
    pub outcome: AttemptOutcome,
}

/// How an attempt ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AttemptOutcome {
    /// Started and not finished when the log was read.
    Pending,
    Completed {
        finish_reason: String,
    },
    Failed {
        failure: event_bus::ProviderFailureKind,
    },
}

/// Shared, append-only note of the attempts made under one [`ObservationContext`].
#[derive(Clone, Default)]
pub struct AttemptLog(std::sync::Arc<std::sync::Mutex<Vec<AttemptRecord>>>);

impl AttemptLog {
    /// The attempts so far, in the order they started.
    #[must_use]
    pub fn snapshot(&self) -> Vec<AttemptRecord> {
        self.lock().clone()
    }

    /// Notes a started attempt. Provider adapters call this through their observer.
    pub fn started(&self, record: AttemptRecord) {
        self.lock().push(record);
    }

    /// Notes how the attempt `request_id` ended.
    pub fn finished(&self, request_id: &str, outcome: AttemptOutcome) {
        if let Some(record) = self
            .lock()
            .iter_mut()
            .find(|record| record.request_id == request_id)
        {
            record.outcome = outcome;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<AttemptRecord>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl std::fmt::Debug for AttemptLog {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AttemptLog")
            .field("attempts", &self.lock().len())
            .finish()
    }
}

/// A log is a side channel, not part of what a context says: which attempts it
/// holds never makes two contexts differ. (Whether a context has one still does.)
impl PartialEq for AttemptLog {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for AttemptLog {}

/// Runtime-attested logical input, retained across its tool rounds and retries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestTurnContext {
    /// UUIDv4 assigned when this logical input was accepted.
    pub prompt_id: String,
    /// Attested input source; absent when only canonical history is available.
    pub origin: Option<String>,
    /// Known one-based human prompt position; never inferred by counting messages.
    pub prompt_index: Option<u64>,
    /// Known logical turn position, independent of tool rounds and HTTP attempts.
    pub turn_index: Option<u64>,
    /// Whether the executing run has a parent, independent of message role.
    pub is_subagent: bool,
    /// Known parent subagent, excluding a root parent; rebound on logical input resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_subagent_id: Option<String>,
}

impl RequestTurnContext {
    /// Assign an opaque input identity without inferring its source or history position.
    pub fn unattributed(is_subagent: bool) -> Self {
        Self {
            prompt_id: uuid::Uuid::new_v4().to_string(),
            origin: None,
            prompt_index: None,
            turn_index: None,
            is_subagent,
            parent_subagent_id: None,
        }
    }
}

pub use event_bus::ServiceTier;

/// 最終回答に要求する名前付き JSON Schema。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonSchema {
    /// API に送信するスキーマ名。
    pub name: String,
    /// strict モードで検証する JSON Schema。
    pub schema: serde_json::Value,
}

/// Constraint on whether the model may call the tools a request defines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    /// The model must answer in text; tool definitions stay in the request.
    None,
}

/// チャット完了リクエスト。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
    /// Non-wire route and prepared replay scope.
    #[serde(default, skip_serializing)]
    pub responses_replay: Option<crate::responses_replay::ResponsesReplayContext>,
    /// モデル識別子。
    pub model: String,
    /// 会話履歴。
    pub messages: Vec<Message>,
    /// 呼び出し可能なツール定義。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolSpec>,
    /// 生成の温度。未指定ならプロバイダ既定。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// 最大出力トークン数。未指定ならプロバイダ既定。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// 推論強度。モデルごとに有効な値が異なるため自由形式の文字列とする。未指定ならプロバイダ既定。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// サービス階層。未指定なら標準処理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<ServiceTier>,
    /// Codex の Daybreak (`access_programs.cyber`)。未指定なら何も送らない。Codex の Responses
    /// 以外の方言はこの値を送らない。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_program: Option<crate::DaybreakProgram>,
    /// 最終回答の構造制約。未指定なら通常のテキスト生成。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<JsonSchema>,
    /// Tool selection constraint. `None` keeps the wire exactly as it was; the
    /// tool definitions are sent either way so the cached prefix is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    /// 観測相関コンテキスト。OpenAI では run ID が cache affinity にも使われる。
    #[serde(default, skip_serializing)]
    pub observation: Option<ObservationContext>,
    /// Why this request is a continuation boundary of the Claude Agent SDK backend. Never
    /// part of a wire request and read by no other provider; two requests never differ
    /// because of it.
    #[serde(skip)]
    pub sdk_boundary: Option<crate::sdk_boundary::SdkBoundary>,
}

/// チャット完了レスポンス。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatResponse {
    /// アシスタントの応答メッセージ。
    pub message: Message,
    /// トークン使用量。[`Self::usage_reported`] が `false` のときは実測値ではなく、
    /// 未報告を表す `Usage::default()` の代替値。
    pub usage: Usage,
    /// provider が `usage` を報告したか。未報告 (Codex は終端 usage を省略しうる) の
    /// ゼロを、報告された実測ゼロと取り違えて課金・予算・文脈量へ流してはならない。
    #[serde(
        default = "usage_reported_default",
        skip_serializing_if = "usage_is_reported"
    )]
    pub usage_reported: bool,
    /// 終了理由。
    pub finish_reason: FinishReason,
}

const fn usage_reported_default() -> bool {
    true
}

// serde の `skip_serializing_if` は参照を受け取る。
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn usage_is_reported(reported: &bool) -> bool {
    *reported
}

/// プロバイダが対応する機能フラグ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    /// ストリーミングに対応するか。
    pub streaming: bool,
    /// ツール呼び出しに対応するか。
    pub tool_use: bool,
    /// 思考 (reasoning) 出力に対応するか。
    pub reasoning: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Given: Text と ToolResult を含む Message / When: JSON 化して復元 / Then: canonical フィールド名と内容が保存される
    #[test]
    fn message_round_trip_preserves_canonical_field_names() {
        let message = Message {
            role: Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "こんにちは".to_string(),
                },
                ContentBlock::ToolResult {
                    tool_call_id: "call_1".to_string(),
                    content: vec![ToolResultContent::Text {
                        text: "42".to_string(),
                    }],
                    is_error: false,
                },
            ],
        };

        let json = serde_json::to_value(&message).unwrap();

        assert_eq!(json["role"], "user");
        assert_eq!(json["content"][0]["type"], "text");
        assert_eq!(json["content"][0]["text"], "こんにちは");
        assert_eq!(json["content"][1]["type"], "tool_result");
        assert_eq!(json["content"][1]["tool_call_id"], "call_1");
        assert_eq!(json["content"][1]["is_error"], false);
        let restored: Message = serde_json::from_value(json).unwrap();
        assert_eq!(restored, message);
    }

    // Given: ToolUse ブロック / When: JSON 化して復元 / Then: input が JSON 値として保存される
    #[test]
    fn tool_use_round_trip_preserves_input_value() {
        let block = ContentBlock::ToolUse {
            id: "call_9".to_string(),
            name: "get_weather".to_string(),
            input: json!({ "city": "tokyo", "days": 3 }),
        };

        let json = serde_json::to_value(&block).unwrap();

        assert_eq!(json["type"], "tool_use");
        assert_eq!(json["id"], "call_9");
        assert_eq!(json["name"], "get_weather");
        assert_eq!(json["input"]["city"], "tokyo");
        let restored: ContentBlock = serde_json::from_value(json).unwrap();
        assert_eq!(restored, block);
    }

    // Given: Usage / When: JSON 化 / Then: 4 つの canonical トークンフィールド名で出力される
    #[test]
    fn usage_round_trip_uses_canonical_field_names() {
        let usage = Usage {
            context_tokens: None,
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 3,
            cache_write_tokens: 0,
            reasoning_tokens: None,
        };

        let json = serde_json::to_value(usage).unwrap();

        assert_eq!(
            json,
            json!({
                "input_tokens": 10,
                "output_tokens": 5,
                "cache_read_tokens": 3,
                "cache_write_tokens": 0
            })
        );
        let restored: Usage = serde_json::from_value(json).unwrap();
        assert_eq!(restored, usage);

        let reasoning = Usage {
            reasoning_tokens: Some(2),
            ..usage
        };
        let json = serde_json::to_value(reasoning).unwrap();
        assert_eq!(json["reasoning_tokens"], json!(2));
        assert_eq!(serde_json::from_value::<Usage>(json).unwrap(), reasoning);
    }

    // Given: 全フィールドを指定した ChatRequest / When: JSON 化して復元 / Then: canonical フィールド名で往復する
    #[test]
    fn chat_request_round_trip_uses_canonical_field_names() {
        let request = ChatRequest {
            sdk_boundary: None,
            tool_choice: None,
            responses_replay: None,
            model: "gpt-test".to_string(),
            messages: vec![Message {
                role: Role::System,
                content: vec![ContentBlock::Text {
                    text: "sys".to_string(),
                }],
            }],
            tools: vec![ToolSpec {
                description_overridden: false,
                codex_nullable_closed_v1: false,
                name: "get_weather".to_string(),
                description: "天気を取得する".to_string(),
                input_schema: json!({ "type": "object" }),
            }],
            temperature: Some(0.7),
            max_tokens: Some(256),
            reasoning_effort: None,
            service_tier: None,
            output_schema: None,
            observation: None,
            access_program: None,
        };

        let json = serde_json::to_value(&request).unwrap();

        for key in ["model", "messages", "tools", "temperature", "max_tokens"] {
            assert!(json.get(key).is_some(), "missing key: {key}");
        }
        assert_eq!(json["tools"][0]["name"], "get_weather");
        let restored: ChatRequest = serde_json::from_value(json).unwrap();
        assert_eq!(restored, request);
    }

    #[test]
    fn chat_request_preserves_reasoning_effort_when_configured() {
        for effort in [Some("low"), None] {
            // Given: 推論強度を指定または省略した canonical JSON。
            let mut input = json!({"model": "gpt-test", "messages": []});
            if let Some(effort) = effort {
                input["reasoning_effort"] = json!(effort);
            }
            // When: リクエストとして復元し再シリアライズする。
            let request: ChatRequest = serde_json::from_value(input).unwrap();
            let value = serde_json::to_value(&request).unwrap();
            // Then: 指定値を保持し、未指定ならキーを省略する。
            assert_eq!(
                value.get("reasoning_effort"),
                effort.map(|v| json!(v)).as_ref()
            );
        }
    }

    // Given: ChatResponse / When: JSON 化して復元 / Then: message/usage/finish_reason が保存される
    #[test]
    fn chat_response_round_trip_preserves_fields() {
        let response = ChatResponse {
            usage_reported: true,
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "answer".to_string(),
                }],
            },
            usage: Usage::default(),
            finish_reason: FinishReason::Stop,
        };

        let json = serde_json::to_value(&response).unwrap();

        assert!(json.get("message").is_some());
        assert!(json.get("usage").is_some());
        assert!(json.get("finish_reason").is_some());
        let restored: ChatResponse = serde_json::from_value(json).unwrap();
        assert_eq!(restored, response);
    }

    // Given: usage 未報告の ChatResponse と、フィールドを持たない旧形式 JSON
    // When: JSON 化して復元 / Then: 未報告は保存され、旧形式は報告済みとして読まれる
    #[test]
    fn chat_response_round_trip_keeps_unreported_usage() {
        let response = ChatResponse {
            usage_reported: false,
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "answer".to_string(),
                }],
            },
            usage: Usage::default(),
            finish_reason: FinishReason::Stop,
        };

        let json = serde_json::to_value(&response).unwrap();

        assert_eq!(json["usage_reported"], false);
        assert_eq!(
            serde_json::from_value::<ChatResponse>(json).unwrap(),
            response
        );
        let mut legacy = serde_json::to_value(ChatResponse {
            usage_reported: true,
            ..response
        })
        .unwrap();
        assert!(legacy.get("usage_reported").is_none());
        legacy.as_object_mut().unwrap().remove("usage_reported");
        assert!(
            serde_json::from_value::<ChatResponse>(legacy)
                .unwrap()
                .usage_reported
        );
    }

    // Given: 未知の終了理由を含む FinishReason::Other / When: JSON 化して復元 / Then: 文字列がそのまま保存される
    #[test]
    fn finish_reason_other_round_trips_unknown_value() {
        let reason = FinishReason::Other("policy_violation".to_string());

        let json = serde_json::to_value(&reason).unwrap();

        assert_eq!(json, json!({ "other": "policy_violation" }));
        let restored: FinishReason = serde_json::from_value(json).unwrap();
        assert_eq!(restored, reason);
    }

    // Given: 各 Role / When: JSON 化 / Then: 小文字で出力される
    #[test]
    fn role_serializes_as_lowercase() {
        assert_eq!(serde_json::to_value(Role::System).unwrap(), "system");
        assert_eq!(serde_json::to_value(Role::User).unwrap(), "user");
        assert_eq!(serde_json::to_value(Role::Assistant).unwrap(), "assistant");
    }
}
