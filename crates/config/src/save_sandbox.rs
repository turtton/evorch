use std::path::Path;

use crate::{ConfigError, SandboxConfig};

/// Saves only the sandbox section, retaining other settings and comments.
///
/// # Errors
/// Returns configuration validation or filesystem errors without accepting invalid settings.
pub fn save_sandbox(path: &Path, sandbox: SandboxConfig) -> Result<(), ConfigError> {
    save_sandbox_in_scope(path, sandbox, crate::save_context::SaveScope::Standalone)
}

pub(crate) fn save_sandbox_in_scope(
    path: &Path,
    sandbox: SandboxConfig,
    scope: crate::save_context::SaveScope<'_>,
) -> Result<(), ConfigError> {
    let mut doc = crate::save::read_document(path)?;
    let mut section = toml_edit::Table::new();
    // This operation edits the interactive settings, not CPU policy. Preserve
    // the destination's explicit entry, never a value inherited from another file.
    if let Some(limit) = doc.get("sandbox").and_then(|item| item.get("cpu_limit")) {
        section.insert("cpu_limit", limit.clone());
    }
    // The guidance is edited by hand in the file, not through these settings; keep the entry
    // that is already there.
    if let Some(prompt) = doc
        .get("sandbox")
        .and_then(|item| item.get("auto_review_prompt"))
    {
        section.insert("auto_review_prompt", prompt.clone());
    }
    // So is the per-repository list of required checks.
    if let Some(checks) = doc
        .get("sandbox")
        .and_then(|item| item.get("merge_required_checks"))
    {
        section.insert("merge_required_checks", checks.clone());
    }
    // The macOS settings are edited by hand as well.
    if let Some(macos) = doc.get("sandbox").and_then(|item| item.get("macos")) {
        section.insert("macos", macos.clone());
    }
    section.insert(
        "web_tools_enabled",
        toml_edit::value(sandbox.web_tools_enabled),
    );
    let escalation_approval = match sandbox.escalation_approval {
        crate::EscalationApproval::Auto => "auto",
        crate::EscalationApproval::User => "user",
        crate::EscalationApproval::Off => "off",
        crate::EscalationApproval::Yolo => "yolo",
    };
    section.insert("escalation_approval", toml_edit::value(escalation_approval));
    section.insert(
        "escalate_to_user_on_deny",
        toml_edit::value(sandbox.escalate_to_user_on_deny),
    );
    doc.insert("sandbox", toml_edit::Item::Table(section));
    crate::save::write_document_in_scope(path, &doc, scope)
}
