//! What a conversation shows while a compaction of its context is under way, and when one
//! ended without a committed row.
//!
//! Display-only and in memory: none of it is stored, checkpointed or sent to the model. A
//! successful compaction is recorded by its committed row ([`crate::views::CompactionView`]);
//! this is the gap before that row, and the only trace of an attempt that did not complete.
//! The operation id joins the two.

use crate::{
    ids::{RunId, ThreadId},
    limits::{MAX_INLINE_MESSAGE_BYTES, MAX_NAME_BYTES},
    validation::{ValidationError, check_bytes},
};
use serde::{Deserialize, Serialize};

/// Which way a compaction is being done. Known only once the work picks its way, and the
/// way can change (a model summary that fails falls back to a structural one).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionPath {
    /// The provider compacts the context on its side; nothing but waiting is observable.
    Official,
    /// A model writes the summary, and its text arrives while it is written.
    ModelSummary,
    /// The summary is built without a model.
    Structural,
}

/// How far one compaction operation has come.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum CompactionLiveState {
    /// The work began. `preview` replaces what was shown before; it is the end of the summary
    /// text written so far, and is empty unless `mode` is `ModelSummary`.
    Running {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<CompactionPath>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        preview: String,
        /// Earlier text is not part of `preview`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        preview_truncated: bool,
    },
    /// The context was replaced. Its committed row is the record and takes the card over.
    Completed,
    /// The attempt failed or was cut short. Nothing was replaced and nothing is recorded.
    DidNotComplete,
}

/// One compaction operation of a run, as a conversation shows it live.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactionLiveView {
    pub thread: ThreadId,
    pub run: RunId,
    /// Together with the run, the identity of the operation; the committed row names the same.
    pub operation: String,
    pub state: CompactionLiveState,
}

impl CompactionLiveView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_bytes("operation", &self.operation, MAX_NAME_BYTES, false)?;
        let CompactionLiveState::Running {
            mode,
            preview,
            preview_truncated,
        } = &self.state
        else {
            return Ok(());
        };
        check_bytes("preview", preview, MAX_INLINE_MESSAGE_BYTES, true)?;
        if !preview.is_empty() && *mode != Some(CompactionPath::ModelSummary) {
            return Err(ValidationError::Inconsistent {
                field: "preview",
                reason: "only a model summary has text to preview",
            });
        }
        if *preview_truncated && preview.is_empty() {
            return Err(ValidationError::Inconsistent {
                field: "preview_truncated",
                reason: "there is no preview to be truncated",
            });
        }
        Ok(())
    }
}
