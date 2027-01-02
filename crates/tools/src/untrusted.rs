//! A run in a project that is not approved (untrusted) cannot change the
//! project: its root is read-only and no access outside the sandbox boundary is
//! available. This holds the flag a call follows and what the model is told.

use std::path::{Path, PathBuf};

use sandbox::LiveFlag;

/// How the user lifts the restriction. Only the GUI can approve a project.
pub const APPROVE_HINT: &str = "To let agents change it, ask the user to approve the project in evorch (the project's \"Project settings\" → \"Approve project\"); it applies from the next command or file-tool call, without restarting the run.";

/// A run's project root and the live flag that is on while it is not approved.
#[derive(Debug, Clone)]
pub struct ProjectWrites {
    pub root: PathBuf,
    pub read_only: LiveFlag,
}

pub(crate) fn read_only(path: &Path, root: &Path) -> String {
    format!(
        "{} is read-only: the project {} is not approved (untrusted), so agents cannot change its files, including .git. Nothing was changed. This run can still write its $TMPDIR and the project's allowed directories. {APPROVE_HINT}",
        path.display(),
        root.display()
    )
}

pub(crate) fn outside(problem: &str, root: &Path) -> String {
    format!(
        "{problem}. While the project {} is not approved, no reviewed access outside the sandbox boundary is available. {APPROVE_HINT} A location needed repeatedly can be registered by the user as an allowed directory.",
        root.display()
    )
}

pub(crate) fn escalation(access: &str, root: &Path) -> String {
    format!(
        "sandbox_access \"{access}\" is not available while the project {} is not approved: commands and file tools stay in the sandbox, with or without review, and the project is read-only. Nothing was run. {APPROVE_HINT}",
        root.display()
    )
}

pub(crate) fn recheck(root: &Path) -> String {
    format!(
        "The approved request was not run: the project {} is no longer approved. Nothing was run or changed. {APPROVE_HINT}",
        root.display()
    )
}

pub(crate) fn stdin(root: &Path) -> String {
    format!(
        "This job started while the project {} could be written and takes no more input while the project is not approved. Its output can still be read and it can be stopped. {APPROVE_HINT}",
        root.display()
    )
}

/// Appended to shell output that shows the operating system refusing a write.
pub(crate) fn shell_hint(root: &Path) -> String {
    format!(
        "[evorch] The project {} is not approved and is mounted read-only; if this error concerns a path under it, that is the cause. Write to $TMPDIR instead. {APPROVE_HINT}",
        root.display()
    )
}

/// Whether `output` carries the error a write to a read-only mount produces:
/// `EROFS` under bubblewrap, `EPERM` under Seatbelt.
pub(crate) fn shows_refused_write(output: &str) -> bool {
    let output = output.to_ascii_lowercase();
    output.contains("read-only file system")
        || (cfg!(target_os = "macos") && output.contains("operation not permitted"))
}
