//! `sandbox_access` / `justification` arguments shared by read, grep, write and edit.
//!
//! File tools check the shared boundary directly. The Windows shell receives
//! a private snapshot and has separate temporary storage for each job.

pub const SANDBOX_ACCESS: &str = "sandbox_access";
pub const JUSTIFICATION: &str = "justification";

pub(crate) const READ_SCOPE: &str = if cfg!(windows) {
    "the project, the scratch directory for file tools and other paths this run may read"
} else {
    "the project root and this thread's $TMPDIR, plus read-only system, tool output and Cargo/rustup cache paths"
};

#[cfg(windows)]
const ACCESS_DESCRIPTION: &str = "isolated (default) uses the file tools' access to the project, the scratch directory and allowed directories under this run's permissions. Check each directory's read and write access. Use the absolute scratch path from the temporary files note. Isolated shell jobs have separate storage in %EVORCH_SCRATCH%. An unsandboxed request asks for one access outside the boundary and requires a nonempty justification. Review may deny it. Runs confined to their own scratch cannot request host access.";

#[cfg(not(windows))]
const ACCESS_DESCRIPTION: &str = "isolated (default): only paths the sandboxed shell also sees, meaning the project root and this thread's $TMPDIR (read-write), the allowed directories listed in the system prompt (with their stated access), plus system, Nix store, tool output and Cargo/rustup cache paths (read-only). isolated names this sandbox boundary, not an isolated workspace. unsandboxed: one reviewed access outside that boundary; requires a nonempty justification and may be denied. Paths inside the boundary never need it.";
const JUSTIFICATION_DESCRIPTION: &str = "Why this call needs a path outside the sandbox boundary. Required and nonempty for unsandboxed.";

pub(crate) fn with_access_arguments(mut schema: serde_json::Value) -> serde_json::Value {
    if let Some(properties) = schema["properties"].as_object_mut() {
        properties.insert(
            SANDBOX_ACCESS.into(),
            serde_json::json!({"type":"string", "enum":["isolated", "unsandboxed"], "default":"isolated", "description":ACCESS_DESCRIPTION}),
        );
        properties.insert(
            JUSTIFICATION.into(),
            serde_json::json!({"type":"string", "description":JUSTIFICATION_DESCRIPTION}),
        );
    }
    schema
}
