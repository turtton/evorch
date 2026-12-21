//! Prepare an isolated command before handing it to the blocking owner.
//! The generic network and command interfaces cannot carry this contract.
use crate::{
    CommandSpec, Sandbox, SandboxBoundary, SandboxError, SpawnLedger, WrappedCommand,
    exec::{ProcessLaunch, ProcessSpec, ShellLaunch, ShellSpec, VideoProgram},
};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use windows_security::{identity, overlap, relative};

mod directory;
mod owner;
pub(crate) mod verifier;
pub use directory::below as local_relative_path;
pub(crate) use owner::Unconfirmed;
pub use owner::{Child, EditOutcome, issue_cli, restart_resolver};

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
    boundary: SandboxBoundary,
}

/// A single-use request. There is deliberately no conversion to a raw
/// command, mutable environment, or unregistered token.
#[derive(Debug)]
pub struct IsolatedProcess {
    pub(crate) purpose: Purpose,
    workspace: Arc<Workspace>,
    ledger: Option<SpawnLedger>,
    cwd: directory::Directory,
    git_access: Option<directory::GitAccess>,
    command: windows_security::appcontainer::Invocation,
    interactive: bool,
}

#[derive(Debug)]
pub(crate) enum Purpose {
    GitDiff,
    EvalMeasurement,
    EvalVerification,
    Video(String),
    LanguageServer,
    Shell(Option<crate::ShellCpuPlacement>),
    Verifier,
    Checker,
}

impl Purpose {
    fn is_replay(&self) -> bool {
        matches!(self, Self::EvalMeasurement | Self::EvalVerification)
    }

    fn kind(&self) -> crate::ChildKind {
        match self {
            Self::GitDiff | Self::EvalMeasurement => crate::ChildKind::Other,
            Self::Shell(_) | Self::Verifier => crate::ChildKind::ShellJob,
            Self::Checker | Self::LanguageServer | Self::Video(_) | Self::EvalVerification => {
                crate::ChildKind::SandboxSession
            }
        }
    }
    pub(crate) fn label(&self) -> &str {
        match self {
            Self::GitDiff => "git-diff",
            Self::EvalMeasurement => "eval-measurement",
            Self::EvalVerification => "eval-verification",
            Self::Shell(_) => "isolated-shell",
            Self::Verifier => "benchmark-verifier",
            Self::Checker => "comment-checker",
            Self::Video(label) => label,
            Self::LanguageServer => "language-server",
        }
    }
    pub(crate) fn closed_stdin(&self) -> bool {
        matches!(
            self,
            Self::Video(_)
                | Self::GitDiff
                | Self::EvalMeasurement
                | Self::EvalVerification
                | Self::Verifier
        )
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
        Ok(Self {
            configured,
            root,
            id,
            boundary: boundary.clone(),
        })
    }

    fn pin(&self) -> io::Result<Vec<std::fs::File>> {
        let pins = relative::pin_directory(&self.configured)?;
        if identity(pins.last().ok_or(io::ErrorKind::PermissionDenied)?)? != self.id
            || identity(&relative::open_root(&self.root)?)? != self.id
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        for excluded in self
            .boundary
            .thread_read_only
            .iter()
            .map(|d| d.path())
            .chain(self.boundary.scratch.as_deref())
        {
            if overlap(&self.root, &crate::upload::normalized_root(excluded)?)? {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the workspace overlaps a protected directory",
                ));
            }
        }
        Ok(pins)
    }

    fn relative_cwd(&self, cwd: Option<&Path>) -> Result<PathBuf, SandboxError> {
        let cwd = cwd.unwrap_or(&self.root);
        let relative = directory::below(cwd, &self.configured)
            .or_else(|| directory::below(cwd, &self.root))
            .ok_or_else(|| {
                unavailable("Windows isolation requires cwd inside the selected workspace")
            })?;
        Ok(relative.to_owned())
    }
}

// Convert the one replay setting to a typed flag. Never append arbitrary
// names or values to the private environment, including case variants.
fn cargo_offline(env: &[(String, String)]) -> bool {
    matches!(env, [(key, value)] if key=="CARGO_NET_OFFLINE" && value=="true")
}

fn parse_shell(
    script: String,
    env: &[(String, String)],
) -> Result<windows_security::appcontainer::Invocation, SandboxError> {
    use windows_security::appcontainer::Invocation;
    let invocation = if env.is_empty() {
        Invocation::shell(script)
    } else if cargo_offline(env) {
        Invocation::replay(script)
    } else {
        return Err(unavailable(
            "Isolated Windows commands require a private environment",
        ));
    };
    invocation.map_err(|error| SandboxError::InvalidSpec {
        detail: error.to_string(),
    })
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
        let mut directory = PathBuf::new();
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
            ProcessSpec::EvalVerification {
                script,
                cwd,
                extra_env,
            } => {
                if cwd.as_os_str() != workspace.root.as_os_str() || !cargo_offline(&extra_env) {
                    return Err(unavailable(
                        "Replay verification requires the offline project root",
                    ));
                }
                (Purpose::EvalVerification, parse_shell(script, &extra_env)?)
            }
            ProcessSpec::EvalMeasurement(baseline) => (
                Purpose::EvalMeasurement,
                windows_security::appcontainer::Invocation::measure_replay(baseline),
            ),
            ProcessSpec::GitDiff { cwd, path } => {
                use windows_security::appcontainer::Invocation;
                let relative = if cwd.is_absolute() {
                    workspace.relative_cwd(Some(&cwd))?
                } else {
                    cwd
                };
                directory = Invocation::git_cwd(&relative).map_err(|_| {
                    unavailable("Git cwd must stay inside the selected project and outside .git")
                })?;
                (Purpose::GitDiff, Invocation::git_diff(path))
            }
        };
        if purpose.is_replay()
            && (self.ledger.is_none()
                || workspace.configured.as_os_str() != workspace.root.as_os_str())
        {
            return Err(unavailable(
                "Replay processes require a canonical workspace and process owner",
            ));
        }
        Ok(ProcessLaunch::isolated(IsolatedProcess {
            workspace: workspace.clone(),
            ledger: self.ledger.clone(),
            cwd: directory::Directory::Project(directory),
            git_access: matches!(purpose, Purpose::GitDiff)
                .then(|| directory::GitAccess::capture(workspace)),
            purpose,
            command,
            interactive: false,
        }))
    }

    fn with_network_access(&self) -> Result<Arc<dyn Sandbox>, SandboxError> {
        Ok(Arc::new(NetworkOnly {
            workspace: self
                .workspace
                .as_ref()
                .map_err(|e| unavailable(e.to_owned()))?
                .clone(),
            ledger: self.ledger.clone(),
        }))
    }

    fn prepare_shell(&self, spec: ShellSpec) -> Result<ShellLaunch, SandboxError> {
        let command = parse_shell(spec.script, &spec.extra_env)?;
        if spec.interactive && command.requires_pipes() {
            return Err(unavailable("This isolated command requires ordinary pipes"));
        }
        let workspace = self
            .workspace
            .as_ref()
            .map_err(|e| unavailable(e.to_owned()))?;
        let cwd = directory::Directory::shell(workspace, spec.cwd.as_deref())?;
        if command.requires_project() && !matches!(cwd, directory::Directory::Project(_)) {
            return Err(unavailable(
                "Isolated project executables, Git and search commands require a project working directory",
            ));
        }
        Ok(ShellLaunch::Isolated(IsolatedProcess {
            purpose: Purpose::Shell(None),
            workspace: workspace.clone(),
            ledger: self.ledger.clone(),
            cwd,
            git_access: command
                .ordinary_git()
                .then(|| directory::GitAccess::capture(workspace)),
            command,
            interactive: spec.interactive,
        }))
    }
}

// A network-only request cannot be turned into a raw command or a
// network-capable token. It runs in the existing reviewed shell job.
struct NetworkOnly {
    workspace: Arc<Workspace>,
    ledger: Option<SpawnLedger>,
}

pub struct NetworkRead {
    command: String,
    request: crate::network::PublicRead,
    ledger: Option<SpawnLedger>,
}

impl NetworkRead {
    pub fn matches_review(&self, command: &str) -> bool {
        self.command == command
    }

    pub fn belongs_to(&self, ledger: &SpawnLedger) -> bool {
        self.ledger
            .as_ref()
            .is_none_or(|owner| owner.same_instance(ledger))
    }

    pub fn into_request(self) -> crate::network::PublicRead {
        self.request
    }
}

impl Sandbox for NetworkOnly {
    fn wrap(&self, _: CommandSpec) -> Result<WrappedCommand, SandboxError> {
        Err(unavailable(
            "Windows network-only access cannot launch a process",
        ))
    }

    fn prepare_shell(&self, spec: ShellSpec) -> Result<ShellLaunch, SandboxError> {
        if spec.interactive || !spec.extra_env.is_empty() {
            return Err(unavailable(
                "HTTPS reads cannot use a terminal or environment overrides",
            ));
        }
        // Preserve normal directory selection rules. The request itself
        // never receives a path or opens any host/project file.
        directory::Directory::shell(&self.workspace, spec.cwd.as_deref())?;
        Ok(ShellLaunch::PublicRead(NetworkRead {
            request: crate::network::PublicRead::parse(&spec.script)?,
            command: spec.script,
            ledger: self.ledger.clone(),
        }))
    }
}
