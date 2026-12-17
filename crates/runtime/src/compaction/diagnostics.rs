//! Diagnostics for a context that cannot be brought below the model window.
//!
//! Everything here is numbers, indexes and fixed phrases: never message text, tool
//! output or encrypted payloads. The size figures are byte estimates, computed only
//! when a diagnostic is about to be written.

use event_bus::event::diagnostic_codes;
use event_bus::{CompactionReason, DiagnosticEvent, DiagnosticSeverity, Event};
use providers::{ContentBlock, Message, Role, ToolResultContent, ToolSpec};

use super::estimator::{BYTES_PER_TOKEN, EstimateBasis, IMAGE_TOKENS, estimate_tool_tokens};
use super::{CompactionError, CompactionOutcome};
use crate::agent_loop::LoopState;

/// Estimated tokens by kind of content, and the largest single visible message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ContextBreakdown {
    pub(crate) system: u64,
    pub(crate) tools: u64,
    pub(crate) tool_results: u64,
    /// Reasoning, provider-side compaction and other opaque (often encrypted) blocks.
    pub(crate) reasoning: u64,
    pub(crate) text: u64,
    pub(crate) other: u64,
    /// 0-based index in the visible history and serialized bytes of the largest message.
    pub(crate) largest_message: Option<(usize, u64)>,
}

impl ContextBreakdown {
    pub(crate) fn measure(messages: &[Message], tools: &[ToolSpec]) -> Self {
        let mut breakdown = Self {
            tools: estimate_tool_tokens(tools),
            ..Self::default()
        };
        for (index, message) in messages.iter().enumerate() {
            let bytes = serialized_bytes(message);
            if breakdown
                .largest_message
                .is_none_or(|(_, largest)| bytes > largest)
            {
                breakdown.largest_message = Some((index, bytes));
            }
            if message.role == Role::System {
                breakdown.system = breakdown
                    .system
                    .saturating_add(bytes.div_ceil(BYTES_PER_TOKEN));
                continue;
            }
            for block in &message.content {
                let tokens = block_tokens(block);
                let slot = match block {
                    ContentBlock::ToolResult { .. } => &mut breakdown.tool_results,
                    ContentBlock::Reasoning { .. }
                    | ContentBlock::Anthropic { .. }
                    | ContentBlock::ResponsesReasoning { .. }
                    | ContentBlock::Compaction { .. } => &mut breakdown.reasoning,
                    ContentBlock::Text { .. } => &mut breakdown.text,
                    ContentBlock::ToolUse { .. } | ContentBlock::Image { .. } => {
                        &mut breakdown.other
                    }
                };
                *slot = slot.saturating_add(tokens);
            }
        }
        breakdown
    }

    pub(crate) fn render(&self) -> String {
        let largest = self.largest_message.map_or_else(
            || "none".to_owned(),
            |(index, bytes)| format!("index={index} serialized_bytes={bytes}"),
        );
        format!(
            "estimated tokens by content (byte estimate): system={} tools={} tool_results={} reasoning={} text={} other={}; largest visible message: {largest}",
            self.system, self.tools, self.tool_results, self.reasoning, self.text, self.other
        )
    }
}

fn serialized_bytes(value: &impl serde::Serialize) -> u64 {
    serde_json::to_vec(value).map_or(u64::MAX, |bytes| bytes.len() as u64)
}

fn block_tokens(block: &ContentBlock) -> u64 {
    let (image_bytes, images) = match block {
        ContentBlock::Image { data, .. } => (data.len() as u64, 1),
        ContentBlock::ToolResult { content, .. } => {
            content
                .iter()
                .fold((0_u64, 0_u64), |(bytes, count), part| match part {
                    ToolResultContent::Image { data, .. } => (bytes + data.len() as u64, count + 1),
                    ToolResultContent::Text { .. } | ToolResultContent::Video { .. } => {
                        (bytes, count)
                    }
                })
        }
        _ => (0, 0),
    };
    serialized_bytes(block)
        .saturating_sub(image_bytes)
        .div_ceil(BYTES_PER_TOKEN)
        .saturating_add(images * IMAGE_TOKENS)
}

/// What compaction did at one request boundary, kept for the exhaustion report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BoundaryCompactions {
    /// Estimated tokens before and after each commit at this boundary.
    committed: Vec<(u64, u64)>,
    /// Why the latest attempt at this boundary did not run or commit; kept apart from the
    /// commits so that either order of attempts is reported.
    not_run: Option<String>,
}

impl BoundaryCompactions {
    pub(crate) fn observe(&mut self, result: &Result<CompactionOutcome, CompactionError>) {
        match result {
            Ok(outcome) => self.committed.push((
                outcome.estimated_tokens_before,
                outcome.estimated_tokens_after,
            )),
            Err(error) => self.not_run = Some(safe_description(error)),
        }
    }
}

/// Variants that carry free text (provider or I/O errors) are named, not quoted: the
/// stop reason and its stored diagnostic must never echo content.
pub(crate) fn safe_description(error: &CompactionError) -> String {
    match error {
        CompactionError::SummarizeFailed(_) => {
            "compaction summary failed (see the CompactionFailed diagnostic)".to_owned()
        }
        CompactionError::PrepareFailed(_) | CompactionError::SdkBoundary(_) => {
            "cannot prepare durable context boundary".to_owned()
        }
        other => other.to_string(),
    }
}

/// The terminal reason of a run whose request cannot fit the window. Its first line
/// is stable (figures aside); the first token keeps the `ContextWindowExhausted:` prefix.
pub(crate) fn exhausted_reason(
    estimated: u64,
    window: u64,
    basis: EstimateBasis,
    boundary: &BoundaryCompactions,
    breakdown: &ContextBreakdown,
) -> String {
    let mut reason = format!(
        "ContextWindowExhausted: compaction could not reduce the projected context ({estimated} tokens) below model window {window}; conversation checkpoint retained."
    );
    reason.push_str(&format!("\nestimate basis: {}", basis.describe()));
    for (before, after) in &boundary.committed {
        reason.push_str(&format!(
            "\ncompaction committed but the context is still too large: {before} -> {after} tokens"
        ));
    }
    match (&boundary.not_run, boundary.committed.is_empty()) {
        (Some(error), _) => {
            reason.push_str(&format!("\ncompaction did not run or commit: {error}"));
        }
        (None, true) => reason.push_str("\ncompaction did not run: not attempted at this boundary"),
        (None, false) => {}
    }
    reason.push('\n');
    reason.push_str(&breakdown.render());
    reason.push_str(
        "\nrecovery: send a follow-up that needs less context, resume from the retained checkpoint in a new run, select a model with a larger window or raise compaction.context_window_tokens, or lower compaction.keep_recent_tokens. Compaction requires a message range that can be safely replaced.",
    );
    reason
}

pub(crate) fn emit_exhausted(state: &LoopState, reason: &str) {
    emit(
        state,
        DiagnosticSeverity::Error,
        diagnostic_codes::CONTEXT_PREFLIGHT_EXHAUSTED,
        reason.to_owned(),
    );
}

/// Warning for a compaction that found no safe range to replace. It consumed no
/// attempt budget; the detail says how large the context was and why it was stuck.
pub(crate) fn emit_nothing_to_compact(state: &LoopState, reason: CompactionReason) {
    let visible = state.context.visible_messages();
    let (estimated, basis) = state.estimated_context(&visible);
    let (window, _) = state.resolved_context_window();
    let breakdown = ContextBreakdown::measure(&visible, &state.tool_specs);
    emit(
        state,
        DiagnosticSeverity::Warning,
        diagnostic_codes::COMPACTION_NOTHING_TO_COMPACT,
        format!(
            "{}\nreason={reason:?} estimated_tokens={estimated} window_tokens={window} basis: {}\n{}\nno safely replaceable message range is available; reported once until a compaction commits",
            CompactionError::NothingToCompact,
            basis.describe(),
            breakdown.render(),
        ),
    );
}

fn emit(state: &LoopState, severity: DiagnosticSeverity, code: &str, detail: String) {
    state.shared.bus.emit(Event::new(DiagnosticEvent {
        source: "compaction".into(),
        severity,
        code: code.into(),
        detail,
        run_id: Some(state.task.run_id.to_string()),
        thread_id: None,
        call_id: None,
    }));
}

#[cfg(test)]
mod tests {
    use providers::{ContentBlock, Message, Role, ToolResultContent, ToolSpec};

    use super::{BoundaryCompactions, ContextBreakdown, exhausted_reason};
    use crate::compaction::estimator::EstimateBasis;
    use crate::compaction::{CompactionError, CompactionOutcome};

    fn message(role: Role, block: ContentBlock) -> Message {
        Message {
            role,
            content: vec![block],
        }
    }

    // Given: a history with a small system message, text and one large tool result
    // When: the breakdown is measured / Then: the large result is the largest message,
    // its category dominates, and the rendering carries numbers only
    #[test]
    fn breakdown_points_at_the_largest_message_without_quoting_content() {
        let secret = "SECRET-TOOL-OUTPUT";
        let messages = [
            message(
                Role::System,
                ContentBlock::Text {
                    text: "system".into(),
                },
            ),
            message(
                Role::User,
                ContentBlock::Text {
                    text: "goal".into(),
                },
            ),
            message(
                Role::User,
                ContentBlock::ToolResult {
                    tool_call_id: "call-1".into(),
                    content: vec![ToolResultContent::Text {
                        text: format!("{secret} ").repeat(1_000),
                    }],
                    is_error: false,
                },
            ),
        ];
        let tools = [ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }];

        let breakdown = ContextBreakdown::measure(&messages, &tools);

        assert!(breakdown.tool_results > 4_000, "{breakdown:?}");
        assert!(breakdown.text < 20 && breakdown.system < 20 && breakdown.tools > 0);
        let (index, bytes) = breakdown.largest_message.expect("a largest message");
        assert_eq!(index, 2);
        assert!(bytes > 19_000);
        let rendered = breakdown.render();
        assert!(rendered.contains(&format!("index=2 serialized_bytes={bytes}")));
        assert!(!rendered.contains(secret));
    }

    // Given: a commit and a later refusal at one boundary / When: the stop is described
    // Then: both are written, in a first line that keeps the stable prefix
    #[test]
    fn exhaustion_reports_commits_and_the_refusal_together() {
        let mut boundary = BoundaryCompactions::default();
        boundary.observe(&Ok(CompactionOutcome {
            estimated_tokens_before: 300,
            estimated_tokens_after: 250,
            compacted_range: (2, 5),
            checkpoint_id: "ckpt".into(),
            summary: "summary text".into(),
            still_above_threshold: true,
        }));
        boundary.observe(&Err(CompactionError::NothingToCompact));

        let reason = exhausted_reason(
            250,
            200,
            EstimateBasis::MeasuredUsage,
            &boundary,
            &ContextBreakdown::default(),
        );

        let first = reason.lines().next().expect("first line");
        assert!(first.starts_with("ContextWindowExhausted: "), "{first}");
        assert!(first.contains("(250 tokens) below model window 200"));
        assert!(reason.contains(
            "compaction committed but the context is still too large: 300 -> 250 tokens"
        ));
        assert!(reason.contains(
            "compaction did not run or commit: compaction has no safe message range to replace"
        ));
        assert!(reason.contains("provider-measured usage"));
        assert!(!reason.contains("summary text"));
    }

    // Given: no compaction attempt at the boundary / When: the stop is described
    // Then: the stop says it was not attempted instead of implying a commit
    #[test]
    fn exhaustion_without_any_attempt_says_so() {
        let reason = exhausted_reason(
            250,
            200,
            EstimateBasis::SerializedBytes,
            &BoundaryCompactions::default(),
            &ContextBreakdown::default(),
        );

        assert!(reason.contains("compaction did not run: not attempted at this boundary"));
        assert!(!reason.contains("committed"));
    }

    // Given: an attempt that did not run, then one that commits, and still no fit
    // When: the stop is described / Then: both the refusal and the commit are written
    #[test]
    fn exhaustion_keeps_an_earlier_refusal_after_a_later_commit() {
        let mut boundary = BoundaryCompactions::default();
        boundary.observe(&Err(CompactionError::Cooldown));
        boundary.observe(&Ok(CompactionOutcome {
            estimated_tokens_before: 300,
            estimated_tokens_after: 250,
            compacted_range: (2, 5),
            checkpoint_id: "ckpt".into(),
            summary: "summary text".into(),
            still_above_threshold: true,
        }));

        let reason = exhausted_reason(
            250,
            200,
            EstimateBasis::SerializedBytes,
            &boundary,
            &ContextBreakdown::default(),
        );

        assert!(
            reason.contains("still too large: 300 -> 250 tokens"),
            "{reason}"
        );
        assert!(
            reason.contains("compaction did not run or commit: compaction cooldown is active"),
            "{reason}"
        );
    }

    // Given: refusals that carry provider or I/O text / When: the stop is described
    // Then: the text is not echoed
    #[test]
    fn exhaustion_never_echoes_free_text_of_a_failure() {
        for error in [
            CompactionError::SummarizeFailed("provider said SECRET-BODY".into()),
            CompactionError::PrepareFailed("disk path SECRET-BODY".into()),
        ] {
            let mut boundary = BoundaryCompactions::default();
            boundary.observe(&Err(error));

            let reason = exhausted_reason(
                250,
                200,
                EstimateBasis::SerializedBytes,
                &boundary,
                &ContextBreakdown::default(),
            );

            assert!(reason.contains("did not run or commit: "), "{reason}");
            assert!(!reason.contains("SECRET-BODY"), "{reason}");
        }
    }
}
