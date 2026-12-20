//! Typed requests for tools that pipe data through a subprocess.
//! The sandbox decides how to launch them. Callers never get a mutable
//! command or a way to switch an isolated request to host execution.
use super::{CommandSpec, Sandbox, SandboxError, WrappedCommand};
use crate::{
    ChildKind, SpawnLedger,
    owned::{OwnedChild, PipeChild},
};
use std::{fs::File, io, path::PathBuf, process::Stdio};

#[derive(Clone, Copy)]
pub enum VideoProgram {
    Ffprobe,
    Ffmpeg,
}

impl VideoProgram {
    fn name(self) -> &'static str {
        match self {
            Self::Ffprobe => "ffprobe",
            Self::Ffmpeg => "ffmpeg",
        }
    }
}

/// A format probe or a decoder receives the file already opened by the
/// read tool. No operation may resolve a media filename during launch.
pub enum VideoCommand {
    Protocols(VideoProgram),
    Probe { args: Vec<String>, input: File },
    Decode { args: Vec<String>, input: File },
}

impl VideoCommand {
    pub(crate) fn parts(self) -> (VideoProgram, Vec<String>, Option<File>) {
        match self {
            Self::Protocols(program) => (
                program,
                vec!["-hide_banner".to_owned(), "-protocols".to_owned()],
                None,
            ),
            Self::Probe { args, input } => (VideoProgram::Ffprobe, args, Some(input)),
            Self::Decode { args, input } => (VideoProgram::Ffmpeg, args, Some(input)),
        }
    }
}

pub enum ProcessSpec {
    LanguageServer(CommandSpec),
    /// A non-interactive command in the final replay workspace. The Windows
    /// backend supplies a read-only snapshot and never publishes edits.
    EvalVerification {
        script: String,
        cwd: PathBuf,
        extra_env: Vec<(String, String)>,
    },
    Video {
        command: VideoCommand,
        label: String,
    },
    #[cfg(windows)]
    EvalMeasurement(windows_security::measurement::Baseline),
    GitDiff {
        cwd: PathBuf,
        path: Option<String>,
    },
    CommentChecker {
        program: String,
        cwd: PathBuf,
        prompt: String,
        #[cfg(windows)]
        forbidden: std::sync::Arc<[PathBuf]>,
    },
}

impl ProcessSpec {
    pub(super) fn wrap(
        self,
        sandbox: &(impl Sandbox + ?Sized),
    ) -> Result<ProcessLaunch, SandboxError> {
        match self {
            Self::LanguageServer(spec) => Ok(ProcessLaunch(Backend::Command {
                command: sandbox.wrap(spec)?,
                stdin: Stdio::piped(),
                kind: ChildKind::SandboxSession,
                label: "language-server".into(),
            })),
            #[cfg(not(windows))]
            Self::EvalVerification {
                script,
                cwd,
                extra_env,
            } => {
                let command = sandbox.wrap(CommandSpec {
                    program: "sh".to_owned(),
                    args: vec!["-c".to_owned(), script],
                    cwd: Some(cwd),
                    extra_env,
                })?;
                Ok(ProcessLaunch(Backend::Command {
                    command,
                    stdin: Stdio::null(),
                    kind: ChildKind::SandboxSession,
                    label: "verify".to_owned(),
                }))
            }
            #[cfg(windows)]
            Self::EvalVerification { .. } => Err(SandboxError::Unavailable {
                detail: "Replay verification requires Windows isolation".into(),
            }),
            Self::Video { command, label } => {
                let (program, args, input) = command.parts();
                let command = sandbox.wrap(CommandSpec {
                    program: program.name().to_owned(),
                    args,
                    cwd: None,
                    extra_env: Vec::new(),
                })?;
                Ok(ProcessLaunch(Backend::Command {
                    command,
                    stdin: input.map_or_else(Stdio::null, Stdio::from),
                    kind: ChildKind::SandboxSession,
                    label,
                }))
            }
            Self::CommentChecker {
                program,
                cwd,
                prompt,
                ..
            } => {
                let command = sandbox.wrap(CommandSpec {
                    program,
                    args: vec!["check".to_owned(), "--prompt".to_owned(), prompt],
                    cwd: Some(cwd),
                    extra_env: Vec::new(),
                })?;
                Ok(ProcessLaunch(Backend::Command {
                    command,
                    stdin: Stdio::piped(),
                    kind: ChildKind::SandboxSession,
                    label: "comment-checker".to_owned(),
                }))
            }
            #[cfg(windows)]
            Self::EvalMeasurement(_) => Err(SandboxError::Unavailable {
                detail: "Replay measurement requires the isolated Git worker".into(),
            }),
            Self::GitDiff { cwd, path } => {
                let mut args = vec!["diff".to_owned()];
                if let Some(path) = path {
                    args.extend(["--".to_owned(), path]);
                }
                let command = sandbox.wrap(CommandSpec {
                    program: "git".to_owned(),
                    args,
                    cwd: Some(cwd),
                    extra_env: vec![
                        ("GIT_PAGER".to_owned(), "cat".to_owned()),
                        ("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()),
                    ],
                })?;
                Ok(ProcessLaunch(Backend::Command {
                    command,
                    stdin: Stdio::null(),
                    kind: ChildKind::Other,
                    label: "git-diff".to_owned(),
                }))
            }
        }
    }
}

/// One prepared, single-use launch. Both output streams are always pipes.
pub struct ProcessLaunch(Backend);

enum Backend {
    #[cfg(windows)]
    Isolated(Box<crate::windows::IsolatedProcess>),
    Command {
        command: WrappedCommand,
        stdin: Stdio,
        kind: ChildKind,
        label: String,
    },
}

impl ProcessLaunch {
    #[cfg(windows)]
    pub(crate) fn isolated(plan: crate::windows::IsolatedProcess) -> Self {
        Self(Backend::Isolated(Box::new(plan)))
    }

    /// Stage a replay verification on the blocking pool without executing
    /// user code. The plan is consumed, so this cannot authorize a later run.
    #[cfg(windows)]
    pub fn check_replay_verifier(
        self,
        cancel: &tokio::sync::watch::Receiver<bool>,
        deadline: std::time::Instant,
    ) -> io::Result<()> {
        match self.0 {
            Backend::Isolated(plan) => plan.check_replay_verifier(cancel, deadline),
            Backend::Command { .. } => Err(io::ErrorKind::PermissionDenied.into()),
        }
    }

    pub fn program(&self) -> &str {
        match &self.0 {
            #[cfg(windows)]
            Backend::Isolated(plan) => plan.purpose.label(),
            Backend::Command { command, .. } => &command.program,
        }
    }

    pub async fn spawn(self, ledger: Option<SpawnLedger>) -> io::Result<PipeChild> {
        self.start(ledger, None).await
    }

    /// Forward the supervisor's stop signal and absolute budget through
    /// guarded process preparation. Keep the owner until launch settles.
    pub async fn spawn_until(
        self,
        ledger: Option<SpawnLedger>,
        cancel: &tokio::sync::watch::Receiver<bool>,
        deadline: tokio::time::Instant,
    ) -> io::Result<PipeChild> {
        self.start(ledger, Some((cancel, deadline))).await
    }

    async fn start(
        self,
        ledger: Option<SpawnLedger>,
        control: Option<(&tokio::sync::watch::Receiver<bool>, tokio::time::Instant)>,
    ) -> io::Result<PipeChild> {
        #[cfg(not(any(windows, target_os = "linux")))]
        let _ = control;
        match self.0 {
            #[cfg(windows)]
            Backend::Isolated(plan) => {
                // A dropped launch closes both delivery channels. The owner
                // checks them before resuming and joins even on abandonment.
                let _keep;
                let (cancel, deadline) = match control {
                    Some((signal, deadline)) => (signal.clone(), Some(deadline.into_std())),
                    None => {
                        let (sender, signal) = tokio::sync::watch::channel(false);
                        _keep = sender;
                        (signal, None)
                    }
                };
                let closed = plan.purpose.closed_stdin();
                plan.spawn(ledger.as_ref(), cancel, deadline, closed)
                    .await
                    .map(PipeChild::Isolated)
            }
            Backend::Command {
                command,
                stdin,
                kind,
                label,
            } => {
                let mut command = command.to_owned_command();
                command
                    .stdin(stdin)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                #[cfg(target_os = "linux")]
                if let Some((cancel, deadline)) = control {
                    return OwnedChild::spawn_piped_until(
                        ledger,
                        kind,
                        Some(label),
                        command,
                        cancel.clone(),
                        deadline,
                    )
                    .await
                    .map(PipeChild::Command);
                }
                OwnedChild::spawn_blocking(ledger, kind, Some(label), command)
                    .await
                    .map(PipeChild::Command)
            }
        }
    }
}
