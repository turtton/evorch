//! Prepare an isolated command before handing it to the blocking owner.
//! The generic network and command interfaces cannot carry this contract.
use crate::{
    CommandSpec, Sandbox, SandboxBoundary, SandboxError, SpawnLedger, WrappedCommand,
    exec::{ProcessLaunch, ProcessSpec, ShellLaunch, ShellSpec, VideoProgram},
};
use std::{
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use windows_security::{identity, overlap, relative};

mod owner;
pub(crate) use owner::Unconfirmed;
pub use owner::{Child, issue_cli, restart_resolver};

type Object = (u64, u64);

pub(crate) struct WindowsSandbox {
    workspace: Result<Arc<Workspace>, String>,
    ledger: Option<SpawnLedger>,
}

#[derive(Debug)]
struct Workspace {
    configured: PathBuf,
    root: PathBuf,
    id: Object,
    protected: Vec<PathBuf>,
}

/// A single-use request. There is deliberately no conversion to a raw
/// command, mutable environment, or unregistered token.
#[derive(Debug)]
pub struct IsolatedProcess {
    pub(crate) purpose: Purpose,
    workspace: Arc<Workspace>,
    ledger: Option<SpawnLedger>,
    cwd: PathBuf,
    command: windows_security::appcontainer::Invocation,
    interactive: bool,
}

#[derive(Debug)]
pub(crate) enum Purpose {
    Video(String),
    LanguageServer,
    Shell,
    Checker,
}

impl Purpose {
    fn kind(&self) -> crate::ChildKind {
        match self {
            Self::Shell => crate::ChildKind::ShellJob,
            Self::Checker | Self::LanguageServer | Self::Video(_) => {
                crate::ChildKind::SandboxSession
            }
        }
    }
    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Shell => "isolated-shell",
            Self::Checker => "comment-checker",
            Self::Video(label) => label,
            Self::LanguageServer => "language-server",
        }
    }
    pub(crate) fn closed_stdin(&self) -> bool {
        matches!(self, Self::Video(_))
    }
}

fn unavailable(detail: impl Into<String>) -> SandboxError {
    SandboxError::Unavailable {
        detail: detail.into(),
    }
}

pub(crate) fn detect(
    config: crate::SandboxConfig,
    ledger: Option<&SpawnLedger>,
) -> Result<Arc<dyn Sandbox>, SandboxError> {
    let _admission =
        SpawnLedger::admit_optional(ledger).map_err(|error| unavailable(error.to_string()))?;
    if config.allow_network {
        return Err(unavailable(
            "Isolated Windows commands cannot enable networking",
        ));
    }
    Ok(Arc::new(WindowsSandbox::new(config.boundary(), ledger)))
}

impl WindowsSandbox {
    fn new(boundary: &SandboxBoundary, ledger: Option<&SpawnLedger>) -> Self {
        // Keep non-command tools available if the project is on an unsupported
        // volume. Never authorize a later directory that appeared at this path.
        Self {
            workspace: Workspace::capture(boundary)
                .map(Arc::new)
                .map_err(|e| format!("Cannot bind the Windows sandbox to this workspace: {e}")),
            ledger: ledger.cloned(),
        }
    }
}

impl Workspace {
    fn capture(boundary: &SandboxBoundary) -> io::Result<Self> {
        let configured = boundary.workspace_root().to_owned();
        let file = relative::open_root(&configured)?;
        let id = identity(&file)?;
        let root = configured.canonicalize()?;
        if identity(&relative::open_root(&root)?)? != id || !relative::local_ntfs(&root, &file)? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        // The workspace is always the last mount and always readable. The
        // snapshot walks only its own pinned subtree, without resolving links,
        // importing caches, extra bindings or thread directories.
        let protected = boundary
            .thread_read_only
            .iter()
            .map(|dir| dir.path().to_owned())
            .chain(boundary.scratch.iter().cloned())
            .collect();
        Ok(Self {
            configured,
            root,
            id,
            protected,
        })
    }

    fn check(&self) -> io::Result<()> {
        if identity(&relative::open_root(&self.configured)?)? != self.id {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        for excluded in &self.protected {
            if overlap(&self.root, &crate::upload::normalized_root(excluded)?)? {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the workspace overlaps a protected directory",
                ));
            }
        }
        Ok(())
    }

    fn relative_cwd(&self, cwd: Option<&Path>) -> Result<PathBuf, SandboxError> {
        let cwd = cwd.unwrap_or(&self.root);
        let relative = cwd
            .strip_prefix(&self.configured)
            .or_else(|_| cwd.strip_prefix(&self.root))
            .map_err(|_| {
                unavailable("Windows isolation requires cwd inside the selected workspace")
            })?;
        if relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(unavailable(
                "cwd must name an exact directory below the workspace",
            ));
        }
        Ok(relative.to_owned())
    }
}

impl Sandbox for WindowsSandbox {
    fn wrap(&self, _: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        Err(unavailable(
            "This command requires an isolated executable backend on Windows",
        ))
    }

    fn prepare_process(&self, spec: ProcessSpec) -> Result<ProcessLaunch, SandboxError> {
        let workspace = self
            .workspace
            .as_ref()
            .map_err(|e| unavailable(e.to_owned()))?;
        let (purpose, command) = match spec {
            ProcessSpec::LanguageServer(command) => {
                if command.cwd.is_some() || !command.extra_env.is_empty() {
                    return Err(unavailable(
                        "An isolated Windows language server requires a private environment and working directory",
                    ));
                }
                let command = windows_security::appcontainer::Invocation::language_server(
                    command.program.into(),
                    command.args,
                )
                .map_err(|e| unavailable(e.to_string()))?;
                (Purpose::LanguageServer, command)
            }
            ProcessSpec::Video { command, label } => {
                use windows_security::appcontainer::{Invocation, MediaTool};
                let (program, args, input) = command.parts();
                let tool = match program {
                    VideoProgram::Ffprobe => MediaTool::Probe,
                    VideoProgram::Ffmpeg => MediaTool::Decode,
                };
                (Purpose::Video(label), Invocation::video(tool, args, input))
            }
            ProcessSpec::CommentChecker {
                program,
                prompt,
                forbidden,
                ..
            } => (
                Purpose::Checker,
                windows_security::appcontainer::Invocation::checker(
                    program.into(),
                    forbidden,
                    prompt,
                ),
            ),
            ProcessSpec::GitDiff { .. } => {
                return Err(unavailable("Isolated Git is unavailable on Windows"));
            }
        };
        Ok(ProcessLaunch::isolated(IsolatedProcess {
            purpose,
            workspace: workspace.clone(),
            ledger: self.ledger.clone(),
            cwd: PathBuf::new(),
            command,
            interactive: false,
        }))
    }

    fn prepare_shell(&self, spec: ShellSpec) -> Result<ShellLaunch, SandboxError> {
        if !spec.extra_env.is_empty() {
            return Err(unavailable(
                "Isolated Windows commands require a private environment",
            ));
        }
        let command =
            windows_security::appcontainer::Invocation::parse(spec.script).map_err(|error| {
                SandboxError::InvalidSpec {
                    detail: error.to_string(),
                }
            })?;
        let workspace = self
            .workspace
            .as_ref()
            .map_err(|e| unavailable(e.to_owned()))?;
        let cwd = workspace.relative_cwd(spec.cwd.as_deref())?;
        Ok(ShellLaunch::Isolated(IsolatedProcess {
            purpose: Purpose::Shell,
            workspace: workspace.clone(),
            ledger: self.ledger.clone(),
            cwd,
            command,
            interactive: spec.interactive,
        }))
    }
}
