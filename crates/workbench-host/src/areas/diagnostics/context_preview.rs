//! The Context Preview: the base context a new run of a chosen shape would start with, composed
//! by the runtime's read-only preview and reduced to what a client shows.
//!
//! `get_context_preview` describes every section and tool without its text and names the whole
//! with a `snapshot_ref`. `get_context_section` composes it again, answers `Conflict` unless it
//! still has that reference, and then returns only the section asked for, masked of secrets and
//! cut to the reply bound ([`read_ops::bounded`]), so a stale index never shows another
//! section's text. Neither read creates a run, calls a model, loads a catalog, reads a
//! credential or writes anything ([`runtime::AgentRuntime::preview_base_context_read_only`]).
use super::{DiagnosticsRead, read_ops};
use crate::queries::{error, masked, text};
use config::agent_categories::CategoryId;
use runtime::{
    AgentRuntime, Role,
    base_context::{BaseContextReport, BaseContextRequest, ContextSource},
};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use storage::Database;
use workbench_protocol::{
    errors::{ErrorCode, WorkbenchError},
    namespaces::diagnostics::{
        ContextPreview, ContextPreviewSpec, ContextSectionBody, ContextWindow, ContextWindowSource,
        MAX_PREVIEW_LINE_BYTES, MAX_PREVIEW_NOTES, MAX_PREVIEW_SECTIONS, MAX_PREVIEW_TOOLS,
        PREVIEW_DIGEST_LEN, PreviewNote, PreviewSection, PreviewTool,
    },
};

/// What the core resolved of a spec's ids before the read starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewTarget {
    /// The root of the spec's project; the active project when the spec names none.
    pub project_root: Option<PathBuf>,
}

/// A preview and the text of each of its sections, which the preview itself does not carry.
struct Composed {
    preview: ContextPreview,
    texts: Vec<String>,
}

/// The preview of `spec`.
///
/// # Errors
/// `InvalidRequest` for a role that cannot be started, an unknown category or skill, or a thread
/// that does not belong to the spec's project; `NotFound` for a thread the ledger does not know;
/// `StorageUnavailable` when the thread cannot be looked up.
pub(super) fn preview(
    runtime: &AgentRuntime,
    database: &std::path::Path,
    spec: &ContextPreviewSpec,
    target: &PreviewTarget,
) -> Result<DiagnosticsRead, WorkbenchError> {
    compose(runtime, database, spec, target)
        .map(|composed| DiagnosticsRead::ContextPreview(Box::new(composed.preview)))
}

/// The text of section `index` of the preview of `spec`, if the preview is still the one
/// `requested` names.
///
/// # Errors
/// As [`preview`], `Conflict` for another preview, and `InvalidRequest` for an index the
/// preview does not have.
pub(super) fn section(
    runtime: &AgentRuntime,
    database: &std::path::Path,
    spec: &ContextPreviewSpec,
    target: &PreviewTarget,
    requested: &str,
    index: u32,
) -> Result<DiagnosticsRead, WorkbenchError> {
    let composed = compose(runtime, database, spec, target)?;
    if composed.preview.snapshot_ref != requested {
        return Err(error(
            ErrorCode::Conflict,
            "the preview changed since the list was read",
        ));
    }
    let body = composed
        .texts
        .get(index as usize)
        .ok_or_else(|| error(ErrorCode::InvalidRequest, "the preview has no such section"))?;
    Ok(DiagnosticsRead::ContextSection(Box::new(
        ContextSectionBody {
            snapshot_ref: requested.to_owned(),
            index,
            text: read_ops::bounded(body),
        },
    )))
}

fn compose(
    runtime: &AgentRuntime,
    database: &std::path::Path,
    spec: &ContextPreviewSpec,
    target: &PreviewTarget,
) -> Result<Composed, WorkbenchError> {
    let role = Role::from_config_key(&spec.role).ok_or_else(|| {
        error(
            ErrorCode::InvalidRequest,
            "this role does not start conversations that have a base context",
        )
    })?;
    let thread = check_thread(database, spec, target)?;
    let spec = &effective_spec(runtime, spec, role, target);
    let report = runtime
        .preview_base_context_read_only(BaseContextRequest {
            category: spec.category.clone(),
            load_skills: spec.load_skills.clone(),
            conversation: spec.conversation,
            child: spec.child,
            project_root: target.project_root.clone(),
            thread_id: thread,
            ..BaseContextRequest::new(role)
        })
        .map_err(|refusal| {
            error(
                ErrorCode::InvalidRequest,
                &line(&refusal.to_string(), MAX_PREVIEW_LINE_BYTES),
            )
        })?;
    Ok(reduce(spec, &report))
}

/// A Worker that starts a conversation in a project is started with the `conversation` category,
/// whatever the composer shows (the picker never lists it), so a preview of that shape names it
/// too. A category chosen on purpose, a run a parent started and the setup project keep what the
/// spec says.
fn effective_spec(
    runtime: &AgentRuntime,
    spec: &ContextPreviewSpec,
    role: Role,
    target: &PreviewTarget,
) -> ContextPreviewSpec {
    let setup = target.project_root.as_deref().is_some_and(|root| {
        runtime.setup_workspace().is_some_and(|setup| {
            root == setup || root.canonicalize().is_ok_and(|path| path == setup)
        })
    });
    let mut spec = spec.clone();
    if role == Role::Worker && spec.conversation && !spec.child && !setup && spec.category.is_none()
    {
        spec.category = Some(CategoryId::Conversation.to_string());
    }
    spec
}

/// The thread of `spec`, once the ledger says it exists and lives in the project directory `target` names.
fn check_thread(
    database: &std::path::Path,
    spec: &ContextPreviewSpec,
    target: &PreviewTarget,
) -> Result<Option<String>, WorkbenchError> {
    let Some(thread) = &spec.thread else {
        return Ok(None);
    };
    let database = Database::open_read_only(database)
        .map_err(|_| error(ErrorCode::StorageUnavailable, "the ledger cannot be read"))?;
    let row = database
        .thread(thread.as_str())
        .map_err(|_| error(ErrorCode::StorageUnavailable, "the thread cannot be read"))?
        .ok_or_else(|| error(ErrorCode::NotFound, "unknown thread"))?;
    // The ledger keys a thread's project by the canonical directory, not by the id a client shows.
    let belongs = target.project_root.as_deref().is_some_and(|root| {
        let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        row.project_root.as_deref().map(std::path::Path::new) == Some(canonical.as_path())
    });
    if !belongs {
        return Err(error(
            ErrorCode::InvalidRequest,
            "the thread does not belong to this project",
        ));
    }
    Ok(Some(thread.as_str().to_owned()))
}

fn reduce(spec: &ContextPreviewSpec, report: &BaseContextReport) -> Composed {
    let mut reference = Sha256::new();
    reference.update(b"context-preview-v1");
    let mut texts = Vec::new();
    let sections: Vec<PreviewSection> = report
        .sections
        .iter()
        .take(MAX_PREVIEW_SECTIONS)
        .enumerate()
        .map(|(index, section)| {
            let digest = digest_of(section.text.as_bytes());
            reference.update(section.kind.label().as_bytes());
            reference.update(digest.as_bytes());
            texts.push(section.text.clone());
            PreviewSection {
                index: u32::try_from(index).unwrap_or(u32::MAX),
                kind: section.kind.label().to_owned(),
                source: line(&source_line(&section.source), MAX_PREVIEW_LINE_BYTES),
                tokens: section.estimated_tokens,
                in_system_message: section.kind.in_system_message(),
                digest,
            }
        })
        .collect();
    let tools: Vec<PreviewTool> = report
        .tools
        .iter()
        .take(MAX_PREVIEW_TOOLS)
        .map(|tool| {
            let definition =
                serde_json::to_vec(&(&tool.description, &tool.input_schema)).unwrap_or_default();
            let digest = digest_of(&definition);
            reference.update(tool.name.as_bytes());
            reference.update(digest.as_bytes());
            PreviewTool {
                name: line(&tool.name, workbench_protocol::limits::MAX_NAME_BYTES),
                tokens: tool.estimated_tokens,
                digest,
            }
        })
        .collect();
    reference.update(report.selected_model.as_bytes());
    let window = report.window_known.then_some(ContextWindow {
        tokens: report.context_window,
        source: match report.window_source {
            event_bus::WindowSource::Override => ContextWindowSource::Override,
            event_bus::WindowSource::Catalog => ContextWindowSource::Catalog,
            event_bus::WindowSource::Default => ContextWindowSource::Default,
        },
    });
    let preview = ContextPreview {
        role: spec.role.clone(),
        category: spec.category.clone(),
        selected_model: line(
            &report.selected_model,
            workbench_protocol::limits::MAX_NAME_BYTES,
        ),
        window: window.filter(|window| window.tokens > 0),
        reasoning_effort: report
            .reasoning_effort
            .as_deref()
            .map(|effort| line(effort, workbench_protocol::limits::MAX_NAME_BYTES)),
        sections_omitted: omitted(report.sections.len(), MAX_PREVIEW_SECTIONS),
        sections,
        tools_omitted: omitted(report.tools.len(), MAX_PREVIEW_TOOLS),
        tools,
        excluded_tools: notes(&report.excluded_tools),
        exclusions: notes(&report.exclusions),
        snapshot_ref: hex(&reference.finalize()),
    };
    Composed { preview, texts }
}

fn omitted(len: usize, max: usize) -> u32 {
    u32::try_from(len.saturating_sub(max)).unwrap_or(u32::MAX)
}

fn notes(exclusions: &[runtime::base_context::ContextExclusion]) -> Vec<PreviewNote> {
    exclusions
        .iter()
        .take(MAX_PREVIEW_NOTES)
        .map(|note| PreviewNote {
            item: line(&note.item, MAX_PREVIEW_LINE_BYTES),
            reason: line(&note.reason, MAX_PREVIEW_LINE_BYTES),
        })
        .collect()
}

/// Where a section's text comes from, in a few words.
fn source_line(source: &ContextSource) -> String {
    match source {
        ContextSource::Preset { name } => format!("Preset {name}"),
        ContextSource::BundledPreset { name } => format!("Bundled preset {name}"),
        ContextSource::UserPreset { name, path } => {
            format!("User preset {name} ({})", path.display())
        }
        ContextSource::ModelPreset {
            name,
            selection,
            user_override,
        } => format!(
            "Model preset {name} ({selection:?}{})",
            if *user_override {
                ", user override"
            } else {
                ""
            }
        ),
        ContextSource::Files { paths } => {
            let shown: Vec<String> = paths
                .iter()
                .take(3)
                .map(|path| path.display().to_string())
                .collect();
            let more = paths.len().saturating_sub(shown.len());
            if more == 0 {
                format!("Files {}", shown.join(", "))
            } else {
                format!("Files {} and {more} more", shown.join(", "))
            }
        }
        ContextSource::Generated => "Generated by the runtime".to_owned(),
    }
}

/// `value` as one masked line of at most `max` bytes.
fn line(value: &str, max: usize) -> String {
    let flat: String = masked(value)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    text(&flat, max)
}

fn digest_of(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))[..PREVIEW_DIGEST_LEN].to_owned()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}
