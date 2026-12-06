//! The Context Preview: the base context a new run of a chosen shape would start with.
//!
//! Read-only like everything of this namespace. The core composes the preview from the settings
//! and files it already has: no run is created, no model is called, and nothing is fetched or
//! written for it. A section's text is not part of the preview; it is read apart
//! ([`GetContextSection`]), bound to the preview it was chosen from.
use super::{BoundedText, ContextWindow, check_snapshot_ref};
use crate::{
    ids::{OperationId, ProjectId, ThreadId},
    limits::{MAX_NAME_BYTES, MAX_SKILLS},
    validation::{ValidationError, check_count, check_line},
};
use serde::{Deserialize, Serialize};

/// Most sections one [`ContextPreview`] lists.
pub const MAX_PREVIEW_SECTIONS: usize = 64;
/// Most tools one [`ContextPreview`] lists.
pub const MAX_PREVIEW_TOOLS: usize = 256;
/// Most left-out items one [`ContextPreview`] lists, tools and other things each.
pub const MAX_PREVIEW_NOTES: usize = 128;
/// Longest [`PreviewSection::source`] and [`PreviewNote`] text, in bytes.
pub const MAX_PREVIEW_LINE_BYTES: usize = 512;
/// Length of a [`PreviewSection::digest`] and a [`PreviewTool::digest`]: the first bytes of a
/// SHA-256 in lowercase hex.
pub const PREVIEW_DIGEST_LEN: usize = 16;

/// The run to preview: the shape that decides what its base context holds.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextPreviewSpec {
    /// The role's key in the settings (`worker`, `web_researcher`, ...).
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Skills whose bodies the run would be started with, as a delegation names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub load_skills: Vec<String>,
    /// A root conversation worker, as the composer's conversation mode starts one.
    #[serde(default)]
    pub conversation: bool,
    /// Started by a parent run, so it never sees `handoff_to_lane`.
    #[serde(default)]
    pub child: bool,
    /// The project the run would work in; without one, the project that is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectId>,
    /// The thread whose scratch and read-only directories the run would use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<ThreadId>,
}

impl ContextPreviewSpec {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("role", &self.role, MAX_NAME_BYTES, false)?;
        if let Some(category) = &self.category {
            check_line("category", category, MAX_NAME_BYTES, false)?;
        }
        check_count("load_skills", self.load_skills.len(), MAX_SKILLS)?;
        for skill in &self.load_skills {
            check_line("load_skills", skill, MAX_NAME_BYTES, false)?;
        }
        if self.thread.is_some() && self.project.is_none() {
            return Err(ValidationError::Inconsistent {
                field: "thread",
                reason: "a thread is named with the project it belongs to",
            });
        }
        Ok(())
    }
}

/// One piece of the base context, without its text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewSection {
    /// Where this section is in [`ContextPreview::sections`]; [`GetContextSection::index`].
    pub index: u32,
    /// What kind of section it is (`Role baseline`, `Rules`, ...).
    pub kind: String,
    /// Where its text comes from, as one line.
    pub source: String,
    /// An estimate: bytes / 4.
    pub tokens: u64,
    /// `false` for what is appended to the first user message instead of the system message.
    pub in_system_message: bool,
    /// Names the text, so that two previews can tell a section that differs without reading it.
    pub digest: String,
}

/// One tool the run would see, without its description and schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewTool {
    pub name: String,
    /// An estimate of its definition (description and input schema).
    pub tokens: u64,
    /// Names the definition, like [`PreviewSection::digest`].
    pub digest: String,
}

/// Something a reader might expect in the context that is not there, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewNote {
    pub item: String,
    pub reason: String,
}

/// What the base context of the previewed run holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextPreview {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// `profile/model`, or `unresolved:<name>` when routing cannot resolve it.
    pub selected_model: String,
    /// The window of that model by the settings now in force; absent while the core cannot state
    /// it without a lookup it has not made (the model catalog is not loaded yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<ContextWindow>,
    /// The effort of the route behind `selected_model`; absent is the provider's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// In the order they are joined; at most [`MAX_PREVIEW_SECTIONS`].
    pub sections: Vec<PreviewSection>,
    pub sections_omitted: u32,
    /// At most [`MAX_PREVIEW_TOOLS`].
    pub tools: Vec<PreviewTool>,
    pub tools_omitted: u32,
    /// Tools the role could have and this run does not, with the reason.
    pub excluded_tools: Vec<PreviewNote>,
    /// Other things that are not in the base context, with the reason.
    pub exclusions: Vec<PreviewNote>,
    /// Names this preview: the digest of every section and tool. A section's text is asked for
    /// with it ([`GetContextSection`]); the core answers `Conflict` when composing it again gives
    /// another preview, never the text of another section.
    pub snapshot_ref: String,
}

impl ContextPreview {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_snapshot_ref(&self.snapshot_ref)?;
        check_line("role", &self.role, MAX_NAME_BYTES, false)?;
        if let Some(category) = &self.category {
            check_line("category", category, MAX_NAME_BYTES, false)?;
        }
        check_line(
            "selected_model",
            &self.selected_model,
            MAX_NAME_BYTES,
            false,
        )?;
        if let Some(effort) = &self.reasoning_effort {
            check_line("reasoning_effort", effort, MAX_NAME_BYTES, false)?;
        }
        if self.window.is_some_and(|window| window.tokens == 0) {
            return Err(ValidationError::OutOfRange {
                field: "window",
                reason: "a window of zero tokens is not a window",
            });
        }
        check_count("sections", self.sections.len(), MAX_PREVIEW_SECTIONS)?;
        check_count("tools", self.tools.len(), MAX_PREVIEW_TOOLS)?;
        check_count(
            "excluded_tools",
            self.excluded_tools.len(),
            MAX_PREVIEW_NOTES,
        )?;
        check_count("exclusions", self.exclusions.len(), MAX_PREVIEW_NOTES)?;
        for (position, section) in self.sections.iter().enumerate() {
            if usize::try_from(section.index) != Ok(position) {
                return Err(ValidationError::Inconsistent {
                    field: "sections",
                    reason: "a section's index is its place in the list",
                });
            }
            check_line("kind", &section.kind, MAX_NAME_BYTES, false)?;
            check_line("source", &section.source, MAX_PREVIEW_LINE_BYTES, true)?;
            check_digest(&section.digest)?;
        }
        for tool in &self.tools {
            check_line("tool", &tool.name, MAX_NAME_BYTES, false)?;
            check_digest(&tool.digest)?;
        }
        for note in self.excluded_tools.iter().chain(&self.exclusions) {
            check_line("item", &note.item, MAX_PREVIEW_LINE_BYTES, false)?;
            check_line("reason", &note.reason, MAX_PREVIEW_LINE_BYTES, true)?;
        }
        Ok(())
    }
}

fn check_digest(value: &str) -> Result<(), ValidationError> {
    if value.len() != PREVIEW_DIGEST_LEN
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(ValidationError::InvalidChars { field: "digest" });
    }
    Ok(())
}

/// The text of one section of a [`ContextPreview`], as [`GetContextSection`] answers: masked of
/// secrets, then cut to the reply bound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextSectionBody {
    /// The preview asked for ([`ContextPreview::snapshot_ref`]).
    pub snapshot_ref: String,
    pub index: u32,
    pub text: BoundedText,
}

impl ContextSectionBody {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_snapshot_ref(&self.snapshot_ref)?;
        self.text.validate()
    }
}

/// Compose the base context of a run of the given shape and describe it. The core resolves
/// `project` and `thread` itself and refuses ones it does not know or that do not belong
/// together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetContextPreview {
    pub operation_id: OperationId,
    pub spec: ContextPreviewSpec,
}

/// The text of one section of the preview of `spec`. Composes the preview again and answers
/// only when it is still the one `snapshot_ref` names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetContextSection {
    pub operation_id: OperationId,
    pub spec: ContextPreviewSpec,
    /// [`ContextPreview::snapshot_ref`] of the preview the section was chosen from.
    pub snapshot_ref: String,
    /// [`PreviewSection::index`] in that preview.
    pub index: u32,
}
