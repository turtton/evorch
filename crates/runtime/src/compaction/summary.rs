//! 圧縮サマリ生成（T6 で実装）。

use std::{collections::HashSet, sync::Arc, time::Duration};

use agents::Role;
use async_trait::async_trait;
use providers::{
    ChatResponse, ContentBlock, FinishReason, Message, Role as MessageRole, ToolResultContent,
    Usage,
};
use serde_json::Value;

use crate::error::RuntimeError;
use crate::model::{AgentInvocationContext, AgentModel, ModelPreference};

use super::cut::CutBoundary;

const AGENT_MESSAGE_PREFIX: &str = "agent-message";
const SUMMARY_SYSTEM_PROMPT: &str = "Summarize the compacted conversation for continuation. Preserve the goal and contract, unfinished tasks, key decisions, changed files, verification results, unresolved items, recent context, and every agent message. Use terse markdown bullets and do not invoke tools.";
const SUMMARY_USER_PROMPT: &str = "Produce the continuation summary now. Preserve exact file paths, test result lines, unresolved markers, and agent-message identifiers.";
const IN_PROGRESS_PROMPT: &str = "This turn is still in progress: distinguish the current request and constraints, completed work and its results, and unresolved items; do not infer the results of later tool rounds or a final answer.";

pub(crate) struct SummaryInput<'a> {
    pub goal: Option<&'a str>,
    pub compacted: &'a [Message],
    pub boundary: CutBoundary,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SummarizeError {
    #[error("summary model failed: {0}")]
    Model(#[from] RuntimeError),
    #[error("summary model returned abnormal finish reason: {reason}")]
    AbnormalFinish { reason: String },
    #[error("summary model returned empty summary")]
    EmptySummary,
    #[error("summary stream was idle for {seconds} seconds")]
    IdleTimeout { seconds: u64 },
    #[error("summary exceeded its {seconds}-second deadline")]
    Deadline { seconds: u64 },
    #[error("sdk projection failed: {0}")]
    SdkProjection(#[from] super::sdk_projection::ProjectionError),
    #[error("protected summary body needs {required} bytes, exceeding the {limit}-byte limit")]
    ProtectedContent { required: usize, limit: u64 },
}

#[async_trait]
pub(crate) trait Summarizer: Send + Sync {
    async fn summarize(&self, input: &SummaryInput<'_>) -> Result<String, SummarizeError>;
}

pub(crate) struct StructuralSummarizer;

fn sum_usage(left: Usage, right: Usage) -> Usage {
    let reasoning_tokens = match (left.reasoning_tokens, right.reasoning_tokens) {
        (Some(left), Some(right)) => Some(left.saturating_add(right)),
        (left, right) => left.or(right),
    };
    Usage {
        input_tokens: left.input_tokens.saturating_add(right.input_tokens),
        output_tokens: left.output_tokens.saturating_add(right.output_tokens),
        cache_read_tokens: left
            .cache_read_tokens
            .saturating_add(right.cache_read_tokens),
        cache_write_tokens: left
            .cache_write_tokens
            .saturating_add(right.cache_write_tokens),
        reasoning_tokens,
        context_tokens: right.context_tokens.or(left.context_tokens),
    }
}

pub(crate) struct ModelSummarizer {
    pub(crate) turn: Option<providers::RequestTurnContext>,
    pub(crate) model: Arc<dyn AgentModel>,
    pub(crate) role: Role,
    pub(crate) run_id: String,
    pub(crate) category: Option<String>,
    pub(crate) review_basis: Option<crate::ReviewBasis>,
    pub(crate) model_preference: Option<ModelPreference>,
    pub(crate) idle_timeout: Duration,
    pub(crate) timeout: Duration,
}

#[async_trait]
impl Summarizer for StructuralSummarizer {
    async fn summarize(&self, input: &SummaryInput<'_>) -> Result<String, SummarizeError> {
        let goal = input.goal.or_else(|| first_user_text(input.compacted));
        let decisions = assistant_lines(input.compacted, |line| {
            line.contains("Decision:") || line.contains("決定:")
        });
        let unresolved = assistant_lines(input.compacted, |line| {
            line.to_ascii_lowercase().contains("unresolved")
        });
        let unfinished = assistant_lines(input.compacted, is_unfinished_task_line)
            .into_iter()
            .take(8)
            .collect();
        let files = changed_files(input.compacted);
        let verification = verification_lines(input.compacted);
        let recent = recent_context(input.compacted);
        let agent_messages = agent_messages(input.compacted);

        let sections = [
            ("Goal / Contract", goal.into_iter().collect()),
            ("Unfinished Tasks", unfinished),
            ("Key Decisions", decisions),
            ("Changed Files", files.iter().map(String::as_str).collect()),
            ("Verification Results", verification),
            ("Unresolved Items", unresolved),
            (
                "Recent Context",
                recent.iter().map(String::as_str).collect(),
            ),
            ("Agent Messages", agent_messages),
        ];
        let mut summary = String::new();
        if input.boundary == CutBoundary::ToolRound {
            summary.push_str("The turn is still in progress; the latest tool round remains in the following history.\n");
            let evidence = latest_completed_calls(input.compacted);
            section(
                &mut summary,
                "Completed Tool Calls",
                evidence.iter().map(String::as_str),
            );
        }
        for (header, items) in sections {
            section(&mut summary, header, items.into_iter());
        }
        Ok(summary)
    }
}

#[async_trait]
impl Summarizer for ModelSummarizer {
    async fn summarize(&self, input: &SummaryInput<'_>) -> Result<String, SummarizeError> {
        self.summarize_with_usage(input).await.0
    }
}

impl ModelSummarizer {
    pub(crate) async fn summarize_with_usage(
        &self,
        input: &SummaryInput<'_>,
    ) -> (Result<String, SummarizeError>, Option<Usage>) {
        self.summarize_with_usage_for_switch(input, false).await
    }

    pub(crate) async fn summarize_with_usage_for_switch(
        &self,
        input: &SummaryInput<'_>,
        text_tool_history: bool,
    ) -> (Result<String, SummarizeError>, Option<Usage>) {
        self.summarize_with_progress(input, text_tool_history, None)
            .await
    }

    pub(crate) async fn summarize_with_progress(
        &self,
        input: &SummaryInput<'_>,
        text_tool_history: bool,
        progress: Option<&mut super::progress::SummaryProgress>,
    ) -> (Result<String, SummarizeError>, Option<Usage>) {
        self.summarize_with_stage(
            input,
            text_tool_history,
            crate::SummaryStage::Whole,
            progress,
        )
        .await
    }

    pub(crate) async fn summarize_with_stage(
        &self,
        input: &SummaryInput<'_>,
        text_tool_history: bool,
        stage: crate::SummaryStage,
        mut progress: Option<&mut super::progress::SummaryProgress>,
    ) -> (Result<String, SummarizeError>, Option<Usage>) {
        match self
            .complete_summary(input, text_tool_history, stage, &mut progress)
            .await
        {
            Ok((response, request_tokens)) => {
                let usage = if response.usage_reported {
                    response.usage
                } else {
                    // Not a measurement: charge the request as it was actually sent (system
                    // prompt, converted history, goal-bearing final prompt) plus the response.
                    super::estimator::estimated_usage(request_tokens, &response.message)
                };
                (summary_text(&response), Some(usage))
            }
            Err(error) => (Err(error), None),
        }
    }

    /// Summarizes with each of `stages` in turn, every one its own request with its own
    /// deadlines, until one gives a summary. A candidate that times out, fails, or answers
    /// with an empty or cut-off summary only moves on to the next; a tool input secret stops
    /// at once. `failed` is told of each candidate that is given up on. The usage is the sum
    /// over every request that reported one, failed or not.
    pub(crate) async fn summarize_in_stages(
        &self,
        input: &SummaryInput<'_>,
        text_tool_history: bool,
        stages: &[crate::SummaryStage],
        mut progress: Option<&mut super::progress::SummaryProgress>,
        mut failed: impl FnMut(crate::SummaryStage, &SummarizeError),
    ) -> (Result<String, SummarizeError>, Option<Usage>) {
        let mut total: Option<Usage> = None;
        let mut last = None;
        for (index, stage) in stages.iter().enumerate() {
            if index > 0
                && let Some(progress) = progress.as_deref_mut()
            {
                progress.retry();
            }
            let (result, usage) = self
                .summarize_with_stage(input, text_tool_history, *stage, progress.as_deref_mut())
                .await;
            total = match (total, usage) {
                (Some(total), Some(usage)) => Some(sum_usage(total, usage)),
                (total, usage) => total.or(usage),
            };
            match result {
                Ok(summary) => return (Ok(summary), total),
                Err(
                    error @ SummarizeError::Model(RuntimeError::ToolInputSecretDetected { .. }),
                ) => {
                    return (Err(error), total);
                }
                Err(error) => {
                    if index + 1 < stages.len() {
                        failed(*stage, &error);
                    }
                    last = Some(error);
                }
            }
        }
        (Err(last.unwrap_or(SummarizeError::EmptySummary)), total)
    }

    async fn complete_summary(
        &self,
        input: &SummaryInput<'_>,
        text_tool_history: bool,
        stage: crate::SummaryStage,
        observer: &mut Option<&mut super::progress::SummaryProgress>,
    ) -> Result<(ChatResponse, u64), SummarizeError> {
        let mut messages = Vec::with_capacity(input.compacted.len().saturating_add(2));
        messages.push(Message {
            role: MessageRole::System,
            content: vec![ContentBlock::Text {
                text: SUMMARY_SYSTEM_PROMPT.to_string(),
            }],
        });
        messages.extend(input.compacted.iter().filter_map(|message| {
            let content = message
                .content
                .iter()
                .filter_map(|block| {
                    if text_tool_history {
                        summary_block(block)
                    } else if matches!(
                        block,
                        ContentBlock::Anthropic { .. }
                            | ContentBlock::ResponsesReasoning { .. }
                            | ContentBlock::Compaction { .. }
                    ) {
                        None
                    } else {
                        Some(block.clone())
                    }
                })
                .collect::<Vec<_>>();
            (!content.is_empty()).then_some(Message {
                role: message.role,
                content,
            })
        }));
        // cut の protected floor が先頭 User を compacted slice から外すため、
        // goal は最終 User プロンプトへ明示同梱しないと summary モデルに届かない。
        let mut user_prompt = SUMMARY_USER_PROMPT.to_owned();
        if input.boundary == CutBoundary::ToolRound {
            user_prompt.push('\n');
            user_prompt.push_str(IN_PROGRESS_PROMPT);
        }
        if let Some(goal) = input.goal {
            user_prompt.push_str("\n\nOriginal session goal (preserve verbatim in the summary):\n");
            user_prompt.push_str(goal);
        }
        messages.push(Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text { text: user_prompt }],
        });
        let request_tokens = super::estimator::estimate_tokens(&messages);
        let invocation = AgentInvocationContext {
            sdk_boundary: None,
            model_system_destination: None,
            btw: None,
            attempts: None,
            turn: self.turn.clone(),
            category: self.category.clone(),
            review_basis: self.review_basis.clone(),
            model_preference: self.model_preference.clone(),
            run_id: self.run_id.clone(),
            purpose: event_bus::RequestPurpose::Compaction,
            cache_observation: None,
            summary_stage: stage,
        };
        // A private bus keeps summary reasoning/text out of the conversation UI.
        // Streaming avoids the non-streaming provider's whole-request timeout.
        let bus = event_bus::EventBus::new(32);
        let completion =
            self.model
                .complete_streaming(&invocation, self.role, &messages, &[], &bus);
        let response =
            drive_summary_stream(&bus, completion, self.idle_timeout, self.timeout, observer)
                .await?;
        Ok((response, request_tokens))
    }
}

/// Drives one streaming summary request to its response, reporting progress and
/// enforcing the stream-silence and overall deadlines. The idle summary shares it
/// so both keep the same limits.
pub(super) async fn drive_summary_stream<E>(
    bus: &event_bus::EventBus,
    completion: impl std::future::Future<Output = Result<ChatResponse, E>>,
    idle_timeout: Duration,
    timeout: Duration,
    observer: &mut Option<&mut super::progress::SummaryProgress>,
) -> Result<ChatResponse, SummarizeError>
where
    SummarizeError: From<E>,
{
    let mut progress = bus.subscribe();
    tokio::pin!(completion);
    let idle = tokio::time::sleep(idle_timeout);
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(idle, deadline);
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut lagged = false;
    let response = loop {
        tokio::select! {
            biased;
            result = &mut completion => break result?,
            _ = &mut deadline => return Err(SummarizeError::Deadline { seconds: timeout.as_secs() }),
            _ = &mut idle => return Err(SummarizeError::IdleTimeout { seconds: idle_timeout.as_secs() }),
            _ = tick.tick(), if observer.is_some() => {
                if let Some(observer) = observer.as_deref_mut() { observer.flush_pending(); }
            }
            event = progress.recv() => {
                if let Ok(event) = event {
                    if matches!(event.kind, event_bus::EventKind::Message(_)) {
                        idle.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                    }
                    if !lagged && let Some(observer) = observer.as_deref_mut() { observer.event(&event); }
                } else if matches!(event, Err(event_bus::RecvError::Lagged { .. })) {
                    lagged = true;
                    if let Some(observer) = observer.as_deref_mut() { observer.retry(); }
                }
            }
        }
    };
    // Completion can win while the private bus still holds deltas.
    let (pending, skipped) = progress.drain_pending_snapshot_counting_lag();
    lagged |= skipped > 0;
    if !lagged && let Some(observer) = observer.as_deref_mut() {
        for event in pending {
            observer.event(&event);
        }
    }
    if let Some(observer) = observer.as_deref_mut() {
        if lagged {
            observer.retry();
            for block in &response.message.content {
                if let ContentBlock::Text { text } = block {
                    observer.text(text);
                }
            }
        }
        observer.flush_pending();
    }
    Ok(response)
}

// Model-switch re-summaries advertise no tools, regardless of their chain. Keep
// tool evidence as text rather than executable wire items only at that boundary.
// Ordinary compaction, agent replay and persisted raw history stay unchanged.
fn summary_block(block: &ContentBlock) -> Option<ContentBlock> {
    let text = match block {
        ContentBlock::Anthropic { .. }
        | ContentBlock::ResponsesReasoning { .. }
        | ContentBlock::Compaction { .. } => return None,
        ContentBlock::ToolUse { id, name, input } => {
            format!("[tool call {name} id={id}]\n{input}")
        }
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
        } => {
            let output = content
                .iter()
                .map(|part| part.text_or_image_note())
                .collect::<Vec<_>>()
                .join("\n");
            format!("[tool result id={tool_call_id} is_error={is_error}]\n{output}")
        }
        _ => return Some(block.clone()),
    };
    Some(ContentBlock::Text { text })
}

pub(super) fn summary_text(response: &ChatResponse) -> Result<String, SummarizeError> {
    let finish_reason = match &response.finish_reason {
        FinishReason::Stop => None,
        FinishReason::Length => Some("length".to_string()),
        FinishReason::ToolUse => Some("tool_use".to_string()),
        FinishReason::ContentFilter => Some("content_filter".to_string()),
        // `Other` carries arbitrary upstream text. Compaction failures become diagnostics, so
        // retain only the stable classification; the run's user-facing reason is separate.
        FinishReason::Other(_) => Some("other".to_string()),
    };
    if let Some(reason) = finish_reason {
        return Err(SummarizeError::AbnormalFinish { reason });
    }
    let summary: String = response
        .message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            ContentBlock::Compaction { .. } => {
                tracing::warn!("この処理では compaction block をスキップします");
                None
            }
            ContentBlock::Image { .. }
            | ContentBlock::Reasoning { .. }
            | ContentBlock::Anthropic { .. }
            | ContentBlock::ResponsesReasoning { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::ToolResult { .. } => None,
        })
        .collect();
    if summary.trim().is_empty() {
        return Err(SummarizeError::EmptySummary);
    }
    Ok(summary)
}
pub(crate) fn enforce_max_bytes(summary: &str, max_summary_bytes: u64) -> String {
    const MARKER: &str = "\n[truncated]";

    let Ok(limit) = usize::try_from(max_summary_bytes) else {
        return summary.to_string();
    };
    if summary.len() <= limit {
        return summary.to_string();
    }
    if limit < MARKER.len() {
        return MARKER[..limit].to_string();
    }
    let content_limit = limit - MARKER.len();
    let boundary = (0..=content_limit)
        .rev()
        .find(|index| summary.is_char_boundary(*index))
        .unwrap_or(0);
    format!("{}{MARKER}", &summary[..boundary])
}

fn first_user_text(messages: &[Message]) -> Option<&str> {
    messages
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            ContentBlock::Compaction { .. } => {
                tracing::warn!("この処理では compaction block をスキップします");
                None
            }
            ContentBlock::Image { .. }
            | ContentBlock::Reasoning { .. }
            | ContentBlock::Anthropic { .. }
            | ContentBlock::ResponsesReasoning { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::ToolResult { .. } => None,
        })
}

fn assistant_lines(messages: &[Message], predicate: impl Fn(&str) -> bool) -> Vec<&str> {
    messages
        .iter()
        .filter(|message| message.role == MessageRole::Assistant)
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            ContentBlock::Compaction { .. } => {
                tracing::warn!("この処理では compaction block をスキップします");
                None
            }
            ContentBlock::Image { .. }
            | ContentBlock::Reasoning { .. }
            | ContentBlock::Anthropic { .. }
            | ContentBlock::ResponsesReasoning { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::ToolResult { .. } => None,
        })
        .flat_map(str::lines)
        .filter(|line| predicate(line))
        .collect()
}

pub(super) fn is_unfinished_task_line(line: &str) -> bool {
    let normalized = line.to_ascii_lowercase();
    normalized.contains("unresolved")
        || normalized.contains("todo")
        || line.contains("次:")
        || line.contains("次は")
        || line.contains("残課題")
}

fn changed_files(messages: &[Message]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut files = Vec::new();
    for block in messages.iter().flat_map(|message| &message.content) {
        let ContentBlock::ToolUse { name, input, .. } = block else {
            continue;
        };
        match name.as_str() {
            "read" | "edit" | "write" => collect_path_values(input, &mut seen, &mut files),
            // Every path as written in the patch, including move sources and deletions.
            "apply_patch" => {
                if let Some(patch) = input.get("input").and_then(Value::as_str)
                    && let Ok(targets) = apply_patch::targets_raw(patch)
                {
                    for (raw, _) in targets {
                        let raw = raw.to_string_lossy().into_owned();
                        if seen.insert(raw.clone()) {
                            files.push(raw);
                        }
                    }
                }
            }
            "shell" => {
                if let Some(command) = input.get("command").and_then(Value::as_str) {
                    for token in command.split_whitespace() {
                        let candidate = token.trim_matches(|character: char| {
                            matches!(character, '`' | '\'' | '"' | ',' | ';')
                        });
                        if candidate.contains('/')
                            && candidate.contains('.')
                            && seen.insert(candidate.to_string())
                        {
                            files.push(candidate.to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    files
}

fn collect_path_values(value: &Value, seen: &mut HashSet<String>, files: &mut Vec<String>) {
    for key in ["path", "filepath", "file"] {
        if let Some(path) = value.get(key).and_then(Value::as_str)
            && seen.insert(path.to_string())
        {
            files.push(path.to_string());
        }
    }
}

fn verification_lines(messages: &[Message]) -> Vec<&str> {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(content),
            ContentBlock::Compaction { .. } => {
                tracing::warn!("この処理では compaction block をスキップします");
                None
            }
            ContentBlock::Image { .. }
            | ContentBlock::Text { .. }
            | ContentBlock::Reasoning { .. }
            | ContentBlock::Anthropic { .. }
            | ContentBlock::ResponsesReasoning { .. }
            | ContentBlock::ToolUse { .. } => None,
        })
        .flatten()
        .flat_map(|content| match content {
            ToolResultContent::Text { text } => Some(text.lines()),
            ToolResultContent::Image { .. } => None,
        })
        .flatten()
        .filter(|line| line.contains("test result:") || line.contains("passed;"))
        .collect()
}

fn latest_completed_calls(messages: &[Message]) -> Vec<String> {
    const MAX_LINE_BYTES: usize = 200;
    messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, message)| message.role == MessageRole::Assistant)
        .flat_map(|(index, message)| {
            message
                .content
                .iter()
                .rev()
                .map(move |block| (index, block))
        })
        .filter_map(|(index, block)| {
            let ContentBlock::ToolUse { id, name, input } = block else {
                return None;
            };
            let mut found = false;
            let mut failed = false;
            let mut excerpt = None;
            for block in messages[index + 1..]
                .iter()
                .flat_map(|message| &message.content)
            {
                if let ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                } = block
                    && tool_call_id == id
                {
                    found = true;
                    failed |= is_error;
                    excerpt = excerpt.or_else(|| {
                        content.iter().find_map(|part| match part {
                            ToolResultContent::Text { text } => {
                                text.lines().map(str::trim).find(|line| !line.is_empty())
                            }
                            ToolResultContent::Image { .. } => None,
                        })
                    });
                }
            }
            if !found {
                return None;
            }
            let status = if failed { "error" } else { "completed" };
            let mut line = format!("{status}: {name}");
            if let Some(path) = ["path", "filepath", "file"]
                .iter()
                .find_map(|key| input.get(key).and_then(Value::as_str))
            {
                line.push(' ');
                line.push_str(path);
            }
            if let Some(excerpt) = excerpt {
                line.push_str(" — ");
                line.push_str(excerpt);
            }
            let mut line = line.replace(['\r', '\n'], " ");
            // The markdown list marker also counts toward the line limit.
            line.truncate(line.floor_char_boundary(MAX_LINE_BYTES - 2));
            Some(line)
        })
        .take(2)
        .collect()
}

fn recent_context(messages: &[Message]) -> Vec<String> {
    let snippets: Vec<&str> = messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            ContentBlock::Compaction { .. } => {
                tracing::warn!("この処理では compaction block をスキップします");
                None
            }
            ContentBlock::Image { .. }
            | ContentBlock::Reasoning { .. }
            | ContentBlock::Anthropic { .. }
            | ContentBlock::ResponsesReasoning { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::ToolResult { .. } => None,
        })
        .collect();
    snippets
        .into_iter()
        .rev()
        .take(2)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|text| text.chars().take(200).collect())
        .collect()
}

fn agent_messages(messages: &[Message]) -> Vec<&str> {
    let prefix = format!("[{AGENT_MESSAGE_PREFIX} ");
    messages
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } if text.starts_with(&prefix) => Some(text.as_str()),
            ContentBlock::Compaction { .. } => {
                tracing::warn!("この処理では compaction block をスキップします");
                None
            }
            ContentBlock::Image { .. }
            | ContentBlock::Text { .. }
            | ContentBlock::Reasoning { .. }
            | ContentBlock::Anthropic { .. }
            | ContentBlock::ResponsesReasoning { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::ToolResult { .. } => None,
        })
        .collect()
}

fn section<'a>(output: &mut String, header: &str, items: impl Iterator<Item = &'a str>) {
    output.push_str("## ");
    output.push_str(header);
    output.push('\n');
    let mut items = items.peekable();
    if items.peek().is_none() {
        output.push_str("- none detected\n");
    }
    for item in items {
        output.push_str("- ");
        output.push_str(item);
        output.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use agents::Role;
    use async_trait::async_trait;
    use providers::{
        ChatResponse, ContentBlock, FinishReason, Message, Role as MessageRole, ToolSpec, Usage,
    };

    use super::{
        ModelSummarizer, StructuralSummarizer, Summarizer, SummaryInput, changed_files,
        enforce_max_bytes,
    };
    use crate::compaction::cut::select_cut;
    use crate::compaction::estimator::estimate_tokens;
    use crate::error::RuntimeError;
    use crate::model::{AgentInvocationContext, AgentModel};

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Observation {
        run_id: String,
        role: Role,
        tool_count: usize,
        last_user_text: String,
    }

    struct StubModel {
        response: Result<ChatResponse, RuntimeError>,
        observed: Mutex<Vec<Observation>>,
    }

    #[async_trait]
    impl AgentModel for StubModel {
        async fn complete(
            &self,
            invocation: &AgentInvocationContext,
            role: Role,
            messages: &[Message],
            tools: &[ToolSpec],
        ) -> Result<ChatResponse, RuntimeError> {
            assert!(
                messages
                    .iter()
                    .flat_map(|message| &message.content)
                    .all(|block| !matches!(
                        block,
                        ContentBlock::Anthropic { .. } | ContentBlock::ResponsesReasoning { .. }
                    )),
                "summary requests must not contain provider signatures or opaque state"
            );
            let last_user_text = messages
                .iter()
                .rev()
                .find(|message| message.role == MessageRole::User)
                .map(|message| {
                    message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>()
                })
                .unwrap_or_default();
            self.observed
                .lock()
                .expect("observation lock must not poison")
                .push(Observation {
                    run_id: invocation.run_id.clone(),
                    role,
                    tool_count: tools.len(),
                    last_user_text,
                });
            self.response.clone()
        }

        fn selected_model(&self, _role: Role, _category: Option<&str>) -> String {
            "stub-summary-model".to_string()
        }
    }

    pub(super) fn fixture() -> Vec<Message> {
        serde_json::from_str(include_str!(
            "../../shared-test-support/compaction_long_session.json"
        ))
        .expect("long-session fixture must parse")
    }

    pub(super) fn fixture_cut(messages: &[Message]) -> crate::compaction::cut::CutPlan {
        let keep_recent_tokens = estimate_tokens(&messages[22..]);
        select_cut(
            messages,
            keep_recent_tokens,
            1,
            crate::compaction::cut::BoundaryMode::UserOnly,
            0,
        )
        .expect("fixture has a compactable prefix")
    }

    fn initial_goal(messages: &[Message]) -> &str {
        messages[1]
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                ContentBlock::Compaction { .. } => {
                    tracing::warn!("この処理では compaction block をスキップします");
                    None
                }
                ContentBlock::Image { .. }
                | ContentBlock::Reasoning { .. }
                | ContentBlock::Anthropic { .. }
                | ContentBlock::ResponsesReasoning { .. }
                | ContentBlock::ToolUse { .. }
                | ContentBlock::ToolResult { .. } => None,
            })
            .expect("fixture has an initial user prompt")
    }

    // Given: a safe cut through the long-session fixture
    // When: the compacted prefix is structurally summarized
    // Then: every AC3 fidelity class remains reachable in the summary
    #[tokio::test]
    async fn structural_summary_preserves_fixture_fidelity() {
        let messages = fixture();
        let plan = fixture_cut(&messages);
        let compacted = &messages[plan.start..plan.end];

        let summary = StructuralSummarizer
            .summarize(&SummaryInput {
                boundary: crate::compaction::cut::CutBoundary::User,
                goal: Some(initial_goal(&messages)),
                compacted,
            })
            .await
            .expect("structural summary is infallible");

        assert!(summary.contains("Fix the flaky compaction retry"));
        for decision in compacted
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| {
                let ContentBlock::Text { text } = block else {
                    return None;
                };
                text.lines().find(|line| line.contains("Decision:"))
            })
        {
            assert!(summary.contains(decision));
        }
        for path in ["src/scheduler.rs", "src/backoff.rs", "tests/retry.rs"] {
            assert!(summary.contains(path), "missing changed file {path}");
        }
        assert!(summary.contains("test result: ok. 12 passed; 0 failed"));
        assert!(summary.contains(
            "Still unresolved: why the second retry occasionally skips the backoff under concurrent polls."
        ));

        let agent_ids: Vec<&str> = compacted
            .iter()
            .filter(|message| message.role == MessageRole::User)
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::Text { text } if text.starts_with("[agent-message ") => text
                    .split_whitespace()
                    .find(|token| token.starts_with("id=")),
                ContentBlock::Compaction { .. } => {
                    tracing::warn!("この処理では compaction block をスキップします");
                    None
                }
                ContentBlock::Image { .. }
                | ContentBlock::Text { .. }
                | ContentBlock::Reasoning { .. }
                | ContentBlock::Anthropic { .. }
                | ContentBlock::ResponsesReasoning { .. }
                | ContentBlock::ToolUse { .. }
                | ContentBlock::ToolResult { .. } => None,
            })
            .collect();
        assert!(!agent_ids.is_empty());
        for id in agent_ids {
            assert!(summary.contains(id));
        }

        let kept = &messages[plan.end..];
        for tool_call_id in kept
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult { tool_call_id, .. } => Some(tool_call_id),
                ContentBlock::Compaction { .. } => {
                    tracing::warn!("この処理では compaction block をスキップします");
                    None
                }
                ContentBlock::Image { .. }
                | ContentBlock::Text { .. }
                | ContentBlock::Reasoning { .. }
                | ContentBlock::Anthropic { .. }
                | ContentBlock::ResponsesReasoning { .. }
                | ContentBlock::ToolUse { .. } => None,
            })
        {
            assert!(
                kept.iter()
                    .flat_map(|message| &message.content)
                    .any(|block| {
                        matches!(block, ContentBlock::ToolUse { id, .. } if id == tool_call_id)
                    })
            );
        }
    }

    // Given: identical fixture input
    // When: structural summarization runs twice
    // Then: both outputs are byte-identical
    #[tokio::test]
    async fn structural_summary_is_deterministic() {
        let messages = fixture();
        let plan = fixture_cut(&messages);
        let input = SummaryInput {
            boundary: crate::compaction::cut::CutBoundary::User,
            goal: Some(initial_goal(&messages)),
            compacted: &messages[plan.start..plan.end],
        };

        let first = StructuralSummarizer.summarize(&input).await.unwrap();
        let second = StructuralSummarizer.summarize(&input).await.unwrap();

        assert_eq!(first, second);
    }

    // Given: more than eight assistant lines carrying explicit pending markers
    // When: structural summarization renders unfinished tasks
    // Then: the oldest eight concrete items are listed and later items are omitted
    #[tokio::test]
    async fn structural_summary_lists_at_most_eight_unfinished_tasks_oldest_first() {
        let messages = (0..10)
            .map(|index| Message {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::Text {
                    text: format!("TODO task-{index}"),
                }],
            })
            .collect::<Vec<_>>();

        let summary = StructuralSummarizer
            .summarize(&SummaryInput {
                boundary: crate::compaction::cut::CutBoundary::User,
                goal: None,
                compacted: &messages,
            })
            .await
            .expect("structural summary is infallible");

        let unfinished = summary
            .split_once("## Unfinished Tasks\n")
            .and_then(|(_, rest)| rest.split_once("## Key Decisions\n"))
            .map(|(section, _)| section)
            .expect("summary contains the unfinished-task section");
        for index in 0..8 {
            assert!(unfinished.contains(&format!("- TODO task-{index}")));
        }
        assert!(!unfinished.contains("- TODO task-8"));
        assert!(!unfinished.contains("- TODO task-9"));
    }

    struct OrdinarySummaryInput {
        expected: Vec<Message>,
    }

    #[async_trait]
    impl AgentModel for OrdinarySummaryInput {
        async fn complete(
            &self,
            _: &AgentInvocationContext,
            _: Role,
            messages: &[Message],
            tools: &[ToolSpec],
        ) -> Result<ChatResponse, RuntimeError> {
            assert!(tools.is_empty());
            assert_eq!(
                serde_json::to_vec(&messages[1..messages.len() - 1]).unwrap(),
                serde_json::to_vec(&self.expected).unwrap(),
                "ordinary compaction keeps the historical summary input byte-identical"
            );
            Ok(ChatResponse {
                usage_reported: true,
                message: Message {
                    role: MessageRole::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "summary".into(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            })
        }

        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "summary-model".into()
        }
    }

    #[tokio::test]
    async fn ordinary_model_summary_keeps_tool_history_byte_identical() {
        let messages = vec![
            Message {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "call".into(),
                    name: "apply_patch".into(),
                    input: serde_json::json!({"input":"*** Begin Patch\n*** End Patch"}),
                }],
            },
            Message {
                role: MessageRole::User,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: "call".into(),
                    content: vec![providers::ToolResultContent::Text {
                        text: "unchanged result".into(),
                    }],
                    is_error: true,
                }],
            },
        ];
        let summarizer = ModelSummarizer {
            turn: None,
            model: Arc::new(OrdinarySummaryInput {
                expected: messages.clone(),
            }),
            role: Role::Worker,
            run_id: "ordinary-summary".into(),
            category: None,
            review_basis: None,
            model_preference: None,
            idle_timeout: std::time::Duration::from_secs(90),
            timeout: std::time::Duration::from_secs(300),
        };
        summarizer
            .summarize(&SummaryInput {
                boundary: crate::compaction::cut::CutBoundary::User,
                goal: None,
                compacted: &messages,
            })
            .await
            .unwrap();
    }

    // Given: a successful model stub and a compacted message
    // When: model summarization runs
    // Then: text is returned verbatim and correlation fields cross an empty-tools boundary
    #[tokio::test]
    async fn model_summary_forwards_context_without_tools() {
        let model = Arc::new(StubModel {
            response: Ok(ChatResponse {
                usage_reported: true,
                message: Message {
                    role: MessageRole::Assistant,
                    content: vec![
                        ContentBlock::Text {
                            text: "first".to_string(),
                        },
                        ContentBlock::Reasoning {
                            text: "hidden".to_string(),
                        },
                        ContentBlock::Text {
                            text: " second".to_string(),
                        },
                    ],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            }),
            observed: Mutex::new(Vec::new()),
        });
        let summarizer = ModelSummarizer {
            turn: None,
            model: model.clone(),
            role: Role::Worker,
            run_id: "run-summary-7".to_string(),
            category: None,
            review_basis: None,
            model_preference: None,
            idle_timeout: std::time::Duration::from_secs(90),
            timeout: std::time::Duration::from_secs(300),
        };
        let mut messages = fixture();
        let original = messages[1].clone();
        messages[1].content.extend([
            ContentBlock::Anthropic {
                block: serde_json::json!({"type":"thinking","thinking":"private thought","signature":"signature-must-not-be-summarized"}),
                prefix_hash: None,
            },
            ContentBlock::Anthropic {
                block: serde_json::json!({"type":"redacted_thinking","data":"encrypted-must-not-be-summarized"}),
                prefix_hash: None,
            },
        ]);

        let summary = summarizer
            .summarize(&SummaryInput {
                boundary: crate::compaction::cut::CutBoundary::User,
                goal: None,
                compacted: &messages[1..3],
            })
            .await
            .expect("stub response succeeds");

        assert_eq!(summary, "first second");
        assert_eq!(
            &messages[1].content[..original.content.len()],
            original.content.as_slice()
        );
        assert_eq!(messages[1].content.len(), original.content.len() + 2);
        assert_eq!(
            *model
                .observed
                .lock()
                .expect("observation lock must not poison"),
            vec![Observation {
                run_id: "run-summary-7".to_string(),
                role: Role::Worker,
                tool_count: 0,
                last_user_text: "Produce the continuation summary now. Preserve exact file paths, test result lines, unresolved markers, and agent-message identifiers.".to_string(),
            }]
        );
    }

    // Given: a goal that B4a cut-floor protection removed from the compacted slice
    // When: the model summarizer builds its request
    // Then: the final user prompt carries the goal verbatim so the model can preserve it
    #[tokio::test]
    async fn model_summary_request_contains_goal() {
        let model = Arc::new(StubModel {
            response: Ok(ChatResponse {
                usage_reported: true,
                message: Message {
                    role: MessageRole::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "summary".to_string(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            }),
            observed: Mutex::new(Vec::new()),
        });
        let summarizer = ModelSummarizer {
            turn: None,
            model: model.clone(),
            role: Role::Worker,
            run_id: "run-summary-goal".to_string(),
            category: None,
            review_basis: None,
            model_preference: None,
            idle_timeout: std::time::Duration::from_secs(90),
            timeout: std::time::Duration::from_secs(300),
        };
        let messages = fixture();

        summarizer
            .summarize(&SummaryInput {
                boundary: crate::compaction::cut::CutBoundary::User,
                goal: Some("Fix the flaky compaction retry"),
                compacted: &messages[2..4],
            })
            .await
            .expect("stub response succeeds");

        let observed = model.observed.lock().expect("observation lock");
        let request = observed.last().expect("one summarizer call");
        assert!(
            request
                .last_user_text
                .contains("Produce the continuation summary now."),
            "instruction prompt must remain"
        );
        assert!(
            request
                .last_user_text
                .contains("Fix the flaky compaction retry"),
            "goal must reach the summary model"
        );
    }

    // Given: a model stub returning RuntimeError
    // When: model summarization runs
    // Then: the failure crosses the typed summarizer boundary
    #[tokio::test]
    async fn model_summary_propagates_model_error() {
        let model = Arc::new(StubModel {
            response: Err(RuntimeError::Model {
                reason: "summary unavailable".to_string(),
            }),
            observed: Mutex::new(Vec::new()),
        });
        let summarizer = ModelSummarizer {
            turn: None,
            model,
            role: Role::Orchestrator,
            run_id: "run-summary-8".to_string(),
            category: None,
            review_basis: None,
            model_preference: None,
            idle_timeout: std::time::Duration::from_secs(90),
            timeout: std::time::Duration::from_secs(300),
        };

        let error = summarizer
            .summarize(&SummaryInput {
                boundary: crate::compaction::cut::CutBoundary::User,
                goal: None,
                compacted: &[],
            })
            .await
            .expect_err("model failure must propagate");

        assert!(error.to_string().contains("summary unavailable"));
    }

    // Given: a model response stopped by the token limit
    // When: model summarization validates the completion
    // Then: the partial response is rejected with a deterministic reason
    #[tokio::test]
    async fn model_summary_rejects_length_finish() {
        let model = Arc::new(StubModel {
            response: Ok(ChatResponse {
                usage_reported: true,
                message: Message {
                    role: MessageRole::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "partial summary".to_string(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Length,
            }),
            observed: Mutex::new(Vec::new()),
        });
        let summarizer = ModelSummarizer {
            turn: None,
            model,
            role: Role::Worker,
            run_id: "run-summary-length".to_string(),
            category: None,
            review_basis: None,
            model_preference: None,
            idle_timeout: std::time::Duration::from_secs(90),
            timeout: std::time::Duration::from_secs(300),
        };

        let error = summarizer
            .summarize(&SummaryInput {
                boundary: crate::compaction::cut::CutBoundary::User,
                goal: None,
                compacted: &[],
            })
            .await
            .expect_err("length-limited summary must fail");

        assert_eq!(
            error.to_string(),
            "summary model returned abnormal finish reason: length"
        );
    }

    // Given: a model response stopped by content filtering
    // When: model summarization validates the completion
    // Then: the blocked response is rejected with a deterministic reason
    #[tokio::test]
    async fn model_summary_rejects_content_filter_finish() {
        let model = Arc::new(StubModel {
            response: Ok(ChatResponse {
                usage_reported: true,
                message: Message {
                    role: MessageRole::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "blocked summary".to_string(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::ContentFilter,
            }),
            observed: Mutex::new(Vec::new()),
        });
        let summarizer = ModelSummarizer {
            turn: None,
            model,
            role: Role::Worker,
            run_id: "run-summary-filter".to_string(),
            category: None,
            review_basis: None,
            model_preference: None,
            idle_timeout: std::time::Duration::from_secs(90),
            timeout: std::time::Duration::from_secs(300),
        };

        let error = summarizer
            .summarize(&SummaryInput {
                boundary: crate::compaction::cut::CutBoundary::User,
                goal: None,
                compacted: &[],
            })
            .await
            .expect_err("content-filtered summary must fail");

        assert_eq!(
            error.to_string(),
            "summary model returned abnormal finish reason: content_filter"
        );
    }

    // Given: a stop response containing reasoning and tool use but no text
    // When: model summarization concatenates visible text
    // Then: the empty summary is rejected
    #[tokio::test]
    async fn model_summary_rejects_empty_text_output() {
        let model = Arc::new(StubModel {
            response: Ok(ChatResponse {
                usage_reported: true,
                message: Message {
                    role: MessageRole::Assistant,
                    content: vec![
                        ContentBlock::Text {
                            text: " \n\t".to_string(),
                        },
                        ContentBlock::Reasoning {
                            text: "hidden".to_string(),
                        },
                        ContentBlock::ToolUse {
                            id: "unexpected-tool".to_string(),
                            name: "read".to_string(),
                            input: serde_json::json!({ "path": "src/lib.rs" }),
                        },
                    ],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            }),
            observed: Mutex::new(Vec::new()),
        });
        let summarizer = ModelSummarizer {
            turn: None,
            model,
            role: Role::Worker,
            run_id: "run-summary-empty".to_string(),
            category: None,
            review_basis: None,
            model_preference: None,
            idle_timeout: std::time::Duration::from_secs(90),
            timeout: std::time::Duration::from_secs(300),
        };

        let error = summarizer
            .summarize(&SummaryInput {
                boundary: crate::compaction::cut::CutBoundary::User,
                goal: None,
                compacted: &[],
            })
            .await
            .expect_err("text-free summary must fail");

        assert_eq!(error.to_string(), "summary model returned empty summary");
    }

    #[tokio::test]
    async fn model_summary_rejects_tool_use_and_other_finishes() {
        let cases = [
            (FinishReason::ToolUse, "tool_use"),
            (
                FinishReason::Other("UPSTREAM_SECRET_990".to_string()),
                "other",
            ),
        ];

        for (finish_reason, expected_reason) in cases {
            let model = Arc::new(StubModel {
                response: Ok(ChatResponse {
                    usage_reported: true,
                    message: Message {
                        role: MessageRole::Assistant,
                        content: vec![ContentBlock::Text {
                            text: "not terminal".to_string(),
                        }],
                    },
                    usage: Usage::default(),
                    finish_reason,
                }),
                observed: Mutex::new(Vec::new()),
            });
            let summarizer = ModelSummarizer {
                turn: None,
                model,
                role: Role::Worker,
                run_id: "run-summary-abnormal".to_string(),
                category: None,
                review_basis: None,
                model_preference: None,
                idle_timeout: std::time::Duration::from_secs(90),
                timeout: std::time::Duration::from_secs(300),
            };

            let error = summarizer
                .summarize(&SummaryInput {
                    boundary: crate::compaction::cut::CutBoundary::User,
                    goal: None,
                    compacted: &[],
                })
                .await
                .expect_err("non-stop summary must fail");

            let diagnostic =
                crate::compaction::CompactionError::SummarizeFailed(error.to_string()).to_string();
            assert_eq!(
                diagnostic,
                format!(
                    "compaction summary failed: summary model returned abnormal finish reason: {expected_reason}"
                )
            );
            assert!(
                !diagnostic.contains("UPSTREAM_SECRET_990"),
                "compaction diagnostic leaked upstream finish text: {diagnostic}"
            );
        }
    }

    // Given: summaries around a byte boundary
    // When: the byte limit is enforced
    // Then: exact/under limits stay intact and over-limit UTF-8 gets a marker
    #[test]
    fn max_bytes_preserves_boundaries_and_marks_truncation() {
        assert_eq!(enforce_max_bytes("abcd", 4), "abcd");
        assert_eq!(enforce_max_bytes("abc", 4), "abc");
        let truncated = enforce_max_bytes("éclair日本語", 15);
        assert!(truncated.ends_with("\n[truncated]"));
        assert!(truncated.len() <= 15);
        assert!(truncated.is_char_boundary(truncated.len()));
    }

    fn tool_use(id: &str, name: &str, input: serde_json::Value) -> Message {
        Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.into(),
                name: name.into(),
                input,
            }],
        }
    }

    // Given: an apply_patch call that adds, updates, moves and deletes files,
    //        next to an edit of a path the patch also touches
    // When: the changed files are collected
    // Then: every path as written in the patch is listed once, in patch order,
    //       including move sources and deleted files
    #[test]
    fn changed_files_list_every_raw_apply_patch_path() {
        let patch = "\
*** Begin Patch
*** Add File: docs/new.md
+x
*** Update File: src/lib.rs
@@
-a
+b
*** Update File: src/old_name.rs
*** Move to: src/new_name.rs
@@
-a
+b
*** Delete File: ./src/gone.rs
*** End Patch";
        let messages = [
            tool_use("edit", "edit", serde_json::json!({ "path": "src/lib.rs" })),
            tool_use(
                "patch",
                "apply_patch",
                serde_json::json!({ "input": patch }),
            ),
            tool_use(
                "broken",
                "apply_patch",
                serde_json::json!({ "input": "*** Begin Patch\n*** Add File: broken.rs" }),
            ),
        ];

        assert_eq!(
            changed_files(&messages),
            [
                "src/lib.rs",
                "docs/new.md",
                "src/old_name.rs",
                "src/new_name.rs",
                "./src/gone.rs",
            ]
        );
    }
}

#[cfg(test)]
#[path = "summary_timing_tests.rs"]
mod timing_tests;

#[cfg(test)]
#[path = "summary_stage_tests.rs"]
mod stage_tests;

#[cfg(test)]
mod responses_tests {
    use super::tests::{fixture, fixture_cut};
    use super::*;
    use crate::context::responses_replay_tests::{opaque, scope};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Capture(Mutex<Vec<Vec<Message>>>);
    #[async_trait]
    impl AgentModel for Capture {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "summary".into()
        }
        async fn complete(
            &self,
            _: &AgentInvocationContext,
            _: Role,
            messages: &[Message],
            _: &[providers::ToolSpec],
        ) -> Result<ChatResponse, RuntimeError> {
            self.0.lock().unwrap().push(messages.to_vec());
            Ok(ChatResponse {
                usage_reported: true,
                message: Message {
                    role: MessageRole::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "safe summary".into(),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::Stop,
            })
        }
    }

    #[tokio::test]
    async fn in_progress_model_summary_only_inserts_a_sentence_before_the_goal() {
        let capture = Arc::new(Capture::default());
        let summarizer = ModelSummarizer {
            turn: None,
            model: capture.clone(),
            role: Role::Worker,
            run_id: "tool-round-summary".into(),
            category: None,
            review_basis: None,
            model_preference: None,
            idle_timeout: Duration::from_secs(90),
            timeout: Duration::from_secs(300),
        };
        let messages = fixture();
        let plan = fixture_cut(&messages);
        let compacted = &messages[plan.start..plan.end];
        for goal in [Some("Original goal 証拠\nwith more details"), None] {
            for boundary in [super::CutBoundary::User, super::CutBoundary::ToolRound] {
                summarizer
                    .summarize(&SummaryInput {
                        goal,
                        compacted,
                        boundary,
                    })
                    .await
                    .unwrap();
            }
        }
        let requests = capture.0.lock().unwrap();
        assert_eq!(requests.len(), 4);
        for [ordinary, in_progress] in requests.as_chunks::<2>().0 {
            let mut expected = ordinary.clone();
            let ContentBlock::Text { text } = &mut expected.last_mut().unwrap().content[0] else {
                panic!("expected final User text");
            };
            assert!(text.starts_with(super::SUMMARY_USER_PROMPT));
            text.insert_str(
                super::SUMMARY_USER_PROMPT.len(),
                "\nThis turn is still in progress: distinguish the current request and constraints, completed work and its results, and unresolved items; do not infer the results of later tool rounds or a final answer.",
            );
            assert_eq!(
                serde_json::to_vec(in_progress).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
        }
    }

    #[tokio::test]
    async fn structural_tool_round_summary_has_bounded_evidence_and_keeps_ordinary_sections() {
        let mut messages = Vec::new();
        for (path, excerpt, is_error) in [
            ("old.rs", "old unneeded output".to_owned(), false),
            ("config.rs", "enabled = true".to_owned(), false),
            (
                "missing.rs",
                format!("not found: {}\nsecond line", "証".repeat(130)),
                true,
            ),
        ] {
            messages.push(Message {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: path.into(),
                    name: "read".into(),
                    input: serde_json::json!({"path":path}),
                }],
            });
            messages.push(Message {
                role: MessageRole::User,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: path.into(),
                    content: vec![providers::ToolResultContent::Text { text: excerpt }],
                    is_error,
                }],
            });
        }
        let input = SummaryInput {
            goal: Some("Determine which config is active"),
            compacted: &messages,
            boundary: super::CutBoundary::User,
        };
        let ordinary = StructuralSummarizer.summarize(&input).await.unwrap();
        let current = StructuralSummarizer
            .summarize(&SummaryInput {
                boundary: super::CutBoundary::ToolRound,
                ..input
            })
            .await
            .unwrap();
        let (evidence, preserved) = current.split_once("## Goal / Contract\n").unwrap();
        assert!(!ordinary.contains("## Completed Tool Calls"));
        assert_eq!(ordinary, format!("## Goal / Contract\n{preserved}"));
        assert!(preserved.contains("Determine which config is active"));
        assert!(evidence.contains("still in progress"));
        let lines: Vec<_> = evidence
            .lines()
            .filter(|line| line.starts_with("- "))
            .collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("- error: read missing.rs — not found: 証"));
        assert_eq!(lines[1], "- completed: read config.rs — enabled = true");
        assert!((197..=200).contains(&lines[0].len()), "{lines:?}");
    }

    #[tokio::test]
    async fn b3_both_text_summary_paths_exclude_opaque_and_empty_messages() {
        let capture = Arc::new(Capture::default());
        let summarizer = ModelSummarizer {
            turn: None,
            model: capture.clone(),
            role: Role::Worker,
            run_id: "summary".into(),
            category: None,
            review_basis: None,
            model_preference: None,
            idle_timeout: Duration::from_secs(90),
            timeout: Duration::from_secs(300),
        };
        let mut mixed = opaque("mixed", scope("A"));
        mixed.content.push(ContentBlock::Text {
            text: "visible evidence".into(),
        });
        let messages = [opaque("only-opaque", scope("A")), mixed];
        for switching in [false, true] {
            summarizer
                .summarize_with_usage_for_switch(
                    &SummaryInput {
                        boundary: crate::compaction::cut::CutBoundary::User,
                        goal: Some("task"),
                        compacted: &messages,
                    },
                    switching,
                )
                .await
                .0
                .unwrap();
        }
        let recorded = capture.0.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        for request in recorded.iter() {
            assert!(request.iter().all(|m| !m.content.is_empty()));
            let serialized = serde_json::to_string(request).unwrap();
            assert!(!serialized.contains("cipher-"));
            assert!(!serialized.contains("responses_reasoning"));
            assert!(serialized.contains("visible evidence"));
        }
        assert_eq!(messages[0].content.len(), 1, "raw history stays unchanged");
    }
}
