//! The body of one message of a run's saved context, and the reference that binds a list of
//! messages to the checkpoint it was read from.
//!
//! `get_run_context` returns a summary per message and names its checkpoint with a
//! `snapshot_ref`. `get_context_message` reads the checkpoint again, answers `Conflict` unless it
//! still has that reference, and then formats only the one message asked for. The text is what
//! the runtime saved (already redacted of secrets), masked again here and cut to the reply bound
//! on a character boundary ([`read_ops::bounded`]); an image's payload and state that is only
//! replayed to the provider are never part of it.
use super::{DiagnosticsRead, role_of};
use crate::queries::error;
use providers::{ContentBlock, Message};
use sha2::{Digest, Sha256};
use workbench_protocol::{
    errors::{ErrorCode, WorkbenchError},
    namespaces::diagnostics::ContextMessageBody,
};

/// The digest a [`RunContextOverview::snapshot_ref`] is: the checkpoint's time and every message
/// of its history, in order, each with its length so that two histories never hash alike by
/// where one message ends.
///
/// [`RunContextOverview::snapshot_ref`]: workbench_protocol::namespaces::diagnostics::RunContextOverview::snapshot_ref
pub(super) struct SnapshotDigest(Sha256);

impl SnapshotDigest {
    pub(super) fn new(updated_at_ns: i64) -> Self {
        let mut hash = Sha256::new();
        hash.update(b"context-snapshot-v1");
        hash.update(updated_at_ns.to_be_bytes());
        Self(hash)
    }

    /// Adds the next message, as its serialized form.
    pub(super) fn message(&mut self, serialized: &str) {
        self.0.update((serialized.len() as u64).to_be_bytes());
        self.0.update(serialized.as_bytes());
    }

    pub(super) fn finish(self) -> String {
        use std::fmt::Write as _;
        self.0
            .finalize()
            .iter()
            .fold(String::with_capacity(64), |mut text, byte| {
                let _ = write!(text, "{byte:02x}");
                text
            })
    }
}

/// The text a person would read in a block; `None` for state that is replayed to the provider
/// and never shown.
fn block_text(block: &ContentBlock) -> Option<String> {
    Some(match block {
        ContentBlock::Text { text } | ContentBlock::Reasoning { text, .. } => text.clone(),
        // Opaque provider state (redacted or signature-only reasoning, encrypted items) has no text
        // of its own; a label standing in for it is not a body.
        ContentBlock::ResponsesReasoning { .. } | ContentBlock::Compaction { .. } => return None,
        ContentBlock::Anthropic { .. } => match block.reasoning_text() {
            Some(text) if !text.is_empty() => text.to_owned(),
            _ => return None,
        },
        ContentBlock::Image { media_type, .. } => format!("[image {media_type}]"),
        ContentBlock::ToolUse { name, input, .. } => format!("→ {name} {input}"),
        ContentBlock::ToolResult { content, .. } => content
            .iter()
            .map(providers::ToolResultContent::text_or_image_note)
            .collect::<Vec<_>>()
            .join("\n"),
    })
}

/// The displayable text of a message: its blocks' text, blank lines apart.
pub(super) fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(block_text)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Whether a message holds only state replayed to the provider: it is counted in the budget and
/// has nothing to show. The list and the body read both ask this, so a message is never counted
/// as readable when its body would be refused.
pub(super) fn is_state_only(message: &Message, text: &str) -> bool {
    text.is_empty()
        && message
            .content
            .iter()
            .any(|block| block_text(block).is_none())
}

/// The reference of the checkpoint `view` was read from, the same one `get_run_context` names.
pub(super) fn snapshot_ref(view: &runtime::base_context::RunContextView) -> String {
    let mut digest = SnapshotDigest::new(view.updated_at_ns);
    for message in &view.messages {
        digest.message(&serde_json::to_string(message).unwrap_or_default());
    }
    digest.finish()
}

/// The body of message `index` of `run`'s saved context, if the checkpoint is still the one
/// `requested` names.
///
/// # Errors
/// `NotFound` for a run without a saved context, `Conflict` for another checkpoint,
/// `InvalidRequest` for an index the checkpoint does not have or a message that holds only
/// state replayed to the provider, `StorageUnavailable` when the context cannot be read.
pub(super) fn read(
    runtime: &runtime::AgentRuntime,
    run: runtime::RunId,
    requested: &str,
    index: u32,
) -> Result<DiagnosticsRead, WorkbenchError> {
    let view = runtime
        .run_context_view(run)
        .map_err(|_| error(ErrorCode::StorageUnavailable, "the run cannot be read"))?
        .ok_or_else(|| error(ErrorCode::NotFound, "this run has no saved context"))?;
    if snapshot_ref(&view) != requested {
        return Err(error(
            ErrorCode::Conflict,
            "the run's saved context changed since the list was read",
        ));
    }
    let message = view.messages.get(index as usize).ok_or_else(|| {
        error(
            ErrorCode::InvalidRequest,
            "the saved context has no such message",
        )
    })?;
    let text = message_text(message);
    if is_state_only(message, &text) {
        return Err(error(
            ErrorCode::InvalidRequest,
            "this message holds only state replayed to the provider",
        ));
    }
    Ok(DiagnosticsRead::ContextMessage(Box::new(
        ContextMessageBody {
            snapshot_ref: requested.to_owned(),
            index,
            role: role_of(message),
            text: super::read_ops::bounded(&text),
        },
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use providers::Role;

    fn message(content: Vec<ContentBlock>) -> Message {
        Message {
            role: Role::Assistant,
            content,
        }
    }

    // Given: messages of replay-only state, of opaque Anthropic and compaction state and of text
    // Then: the opaque ones are state-only, a signed reasoning is not, and none of the opaque
    //       state is part of any text
    #[test]
    fn a_message_of_opaque_provider_state_has_nothing_to_show() {
        let responses = message(vec![ContentBlock::ResponsesReasoning {
            item: serde_json::json!({"encrypted_content": "opaque-state-fixture"}),
            origin: providers::ResolvedResponsesScope {
                dialect: providers::ResponsesDialect::OpenAi,
                profile: String::new(),
                route_model: "gpt-5.1".into(),
                wire_model: "gpt-5.1".into(),
                speed: providers::ResponsesSpeed::Standard,
                service_tier: None,
                endpoint_fingerprint: "cd".repeat(32),
                account: providers::ResponsesAccount::Unavailable,
                access_program: None,
            },
        }]);
        let redacted = message(vec![ContentBlock::Anthropic {
            block: serde_json::json!({"type": "redacted_thinking", "data": "opaque-redacted-fixture"}),
            prefix_hash: None,
        }]);
        let signed = message(vec![ContentBlock::Anthropic {
            block: serde_json::json!({"type": "thinking", "thinking": "visible reasoning", "signature": "opaque-signature-fixture"}),
            prefix_hash: None,
        }]);
        let compaction = message(vec![ContentBlock::Compaction {
            encrypted_content: "opaque-compaction-fixture".into(),
            origin: None,
        }]);
        for (message, state_only, text) in [
            (&responses, true, ""),
            (&redacted, true, ""),
            (&signed, false, "visible reasoning"),
            (&compaction, true, ""),
        ] {
            let shown = message_text(message);
            assert_eq!(shown, text);
            assert_eq!(is_state_only(message, &shown), state_only);
            assert!(!shown.contains("opaque"), "{shown}");
        }
    }

    // Given: a text with blocks that show nothing between those that do
    // Then: the blocks are joined without empty paragraphs
    #[test]
    fn a_message_joins_the_blocks_that_have_text() {
        let mixed = message(vec![
            ContentBlock::Text { text: "one".into() },
            ContentBlock::Anthropic {
                block: serde_json::json!({"type": "redacted_thinking", "data": "x"}),
                prefix_hash: None,
            },
            ContentBlock::Reasoning {
                text: "two".into(),
                replay: None,
            },
        ]);
        assert_eq!(message_text(&mixed), "one\n\ntwo");
    }

    // Given: two histories whose messages split the same bytes differently
    // Then: their references differ, and a different checkpoint time changes the reference
    #[test]
    fn a_reference_follows_every_message_and_the_time_of_the_checkpoint() {
        let digest = |at: i64, messages: &[&str]| {
            let mut digest = SnapshotDigest::new(at);
            for message in messages {
                digest.message(message);
            }
            digest.finish()
        };
        let base = digest(1, &["ab", "c"]);
        assert_eq!(base.len(), 64);
        assert!(
            base.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert_eq!(base, digest(1, &["ab", "c"]));
        assert_ne!(base, digest(1, &["a", "bc"]));
        assert_ne!(base, digest(2, &["ab", "c"]));
        assert_ne!(base, digest(1, &["ab", "c", "d"]));
    }
}
