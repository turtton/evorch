//! What a run shows while its model call is still being generated: the reply's text,
//! the displayable reasoning and the tool calls being prepared.
//!
//! Display-only and in memory: none of it is stored, checkpointed or sent to the
//! model, and none of it is redacted (ADR 0045 §5). The committed message or the
//! executing tool card takes each part's place.

use crate::{
    limits::{MAX_INLINE_MESSAGE_BYTES, MAX_NAME_BYTES},
    validation::{ValidationError, check_bytes, check_count},
    wire::ReceivedBytes,
};
use serde::{Deserialize, Serialize};

/// Most tool calls shown as being prepared for one run.
pub const MAX_PREPARING_TOOLS: usize = 4;
/// Most bytes of a call's arguments shown, taken from their end.
pub const MAX_ARGUMENTS_TAIL_BYTES: usize = 2048;

/// The complete display of one run's generation in progress. Each part is
/// independent; a part that is absent is not shown.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComposingPreview {
    /// The most recent part of the reply, within the inline message limit.
    /// `Some("")` is an empty reply that exists, not an absent one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningPreview>,
    /// In ascending `index` order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<PreparingTool>,
}

/// The most recent part of the reasoning generated so far.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReasoningPreview {
    /// At most the inline message limit, never empty.
    pub text: String,
    /// Earlier reasoning is not part of `text`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// A tool call whose arguments are still arriving. Not an executing call: it
/// has no result and nothing is run for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparingTool {
    /// Position of the call within the response; not necessarily contiguous.
    pub index: u32,
    /// The provider's call id, which is how the executing card or committed row
    /// that follows is matched. Absent while it is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub name: String,
    /// Bytes of arguments received so far, whether or not `arguments_tail` holds them.
    pub received_bytes: ReceivedBytes,
    /// The end of the arguments received so far, as written by the model.
    pub arguments_tail: String,
}

impl ComposingPreview {
    pub fn is_empty(&self) -> bool {
        self.text.is_none() && self.reasoning.is_none() && self.tools.is_empty()
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.is_empty() {
            return Err(ValidationError::Empty { field: "preview" });
        }
        if let Some(text) = &self.text {
            check_bytes("text", text, MAX_INLINE_MESSAGE_BYTES, true)?;
        }
        if let Some(reasoning) = &self.reasoning {
            check_bytes(
                "reasoning",
                &reasoning.text,
                MAX_INLINE_MESSAGE_BYTES,
                false,
            )?;
        }
        check_count("tools", self.tools.len(), MAX_PREPARING_TOOLS)?;
        let mut previous = None;
        for tool in &self.tools {
            if previous.is_some_and(|last| tool.index <= last) {
                return Err(ValidationError::Inconsistent {
                    field: "tools",
                    reason: "indexes must be unique and ascending",
                });
            }
            previous = Some(tool.index);
            tool.validate()?;
        }
        Ok(())
    }

    /// The reply was committed: its preview goes, the rest stays.
    pub fn retire_text(slot: &mut Option<Self>) {
        Self::retire(slot, |preview| preview.text = None);
    }

    /// The reasoning was committed: its preview goes, the rest stays.
    pub fn retire_reasoning(slot: &mut Option<Self>) {
        Self::retire(slot, |preview| preview.reasoning = None);
    }

    /// The call started executing or was committed: only the preview with this id
    /// goes. Calls are never matched by name or position.
    pub fn retire_tool(slot: &mut Option<Self>, call_id: &str) {
        Self::retire(slot, |preview| {
            preview
                .tools
                .retain(|tool| tool.call_id.as_deref() != Some(call_id));
        });
    }

    /// A preview with nothing left in it does not exist.
    fn retire(slot: &mut Option<Self>, remove: impl FnOnce(&mut Self)) {
        if let Some(preview) = slot {
            remove(preview);
            if preview.is_empty() {
                *slot = None;
            }
        }
    }
}

impl PreparingTool {
    fn validate(&self) -> Result<(), ValidationError> {
        check_bytes("tool_name", &self.name, MAX_NAME_BYTES, false)?;
        if let Some(call_id) = &self.call_id {
            check_bytes("call_id", call_id, MAX_NAME_BYTES, false)?;
        }
        check_bytes(
            "arguments_tail",
            &self.arguments_tail,
            MAX_ARGUMENTS_TAIL_BYTES,
            true,
        )?;
        if (self.arguments_tail.len() as u64) > self.received_bytes.get() {
            return Err(ValidationError::Inconsistent {
                field: "arguments_tail",
                reason: "the tail is longer than the bytes received",
            });
        }
        Ok(())
    }
}
