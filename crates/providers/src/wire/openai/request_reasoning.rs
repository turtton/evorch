use crate::message::ContentBlock;

#[derive(Clone, Copy)]
pub(super) enum ReasoningReplay {
    Preserve,
    Omit,
}

/// Built-in replay table: case-insensitive model-name prefix (matched against the
/// last `/` segment) → replay mode. Adding a model is one row; models without a
/// matching row use [`ReasoningReplay::Omit`].
const REPLAY_TABLE: &[(&str, ReasoningReplay)] = &[
    ("kimi", ReasoningReplay::Preserve),
    ("moonshot", ReasoningReplay::Preserve),
];

impl ReasoningReplay {
    pub(super) fn for_model(model: &str) -> Self {
        let name = model.rsplit('/').next().unwrap_or_default();
        REPLAY_TABLE
            .iter()
            .find(|(prefix, _)| {
                name.get(..prefix.len())
                    .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
            })
            .map_or(Self::Omit, |&(_, mode)| mode)
    }

    pub(super) fn content(self, blocks: &[ContentBlock]) -> Option<String> {
        match self {
            Self::Preserve => blocks.iter().fold(None, |output, block| match block {
                ContentBlock::Reasoning { text } => {
                    let mut output = output.unwrap_or_else(String::new);
                    output.push_str(text);
                    Some(output)
                }
                ContentBlock::Compaction { .. } => {
                    tracing::warn!("この処理では compaction block をスキップします");
                    output
                }
                ContentBlock::Text { .. }
                | ContentBlock::Image { .. }
                | ContentBlock::ResponsesReasoning { .. }
                | ContentBlock::Anthropic { .. }
                | ContentBlock::ToolUse { .. }
                | ContentBlock::ToolResult { .. } => output,
            }),
            Self::Omit => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ReasoningReplay;

    fn preserves(model: &str) -> bool {
        matches!(ReasoningReplay::for_model(model), ReasoningReplay::Preserve)
    }

    // Given: the replay table / When: look up model names / Then: only a case-insensitive
    // prefix of the last `/` segment matches a row; everything else omits.
    #[test]
    fn replay_table_matches_prefix_of_last_segment_case_insensitively() {
        for model in [
            "kimi-k3",
            "KIMI-K3",
            "moonshot-v1-8k",
            "MoonShot-v1",
            "proxy/nested/kimi-k3",
            "proxy/Moonshot-v1-8k",
        ] {
            assert!(preserves(model), "{model} must preserve");
        }
        for model in [
            "gpt-5",
            "",
            "kim",
            "my-kimi",
            "kimi/gpt-5",
            "moonshot/gpt-5",
            "kimi/",
            "proxy/not-kimi",
        ] {
            assert!(!preserves(model), "{model} must omit");
        }
    }
}
