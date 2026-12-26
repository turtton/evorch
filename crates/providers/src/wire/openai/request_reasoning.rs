use crate::message::ContentBlock;
use crate::reasoning_replay::sends;

/// Concatenate the reasoning blocks of one assistant message that are sent to `dest`.
///
/// `dest_legacy` is `legacy(dest)`, computed once per request. Returns `None` when no block is
/// sent, so the field is omitted.
pub(super) fn content(dest: &str, dest_legacy: bool, blocks: &[ContentBlock]) -> Option<String> {
    blocks.iter().fold(None, |output, block| match block {
        ContentBlock::Reasoning { text, replay } => {
            if sends(replay.as_ref(), dest, dest_legacy) {
                let mut output = output.unwrap_or_else(String::new);
                output.push_str(text);
                Some(output)
            } else {
                output
            }
        }
        ContentBlock::Compaction { .. } => {
            if dest_legacy {
                tracing::warn!("この処理では compaction block をスキップします");
            }
            output
        }
        ContentBlock::Text { .. }
        | ContentBlock::Image { .. }
        | ContentBlock::ResponsesReasoning { .. }
        | ContentBlock::Anthropic { .. }
        | ContentBlock::ToolUse { .. }
        | ContentBlock::ToolResult { .. } => output,
    })
}
