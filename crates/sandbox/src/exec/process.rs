//! Typed requests for tools that pipe data through a subprocess.
//! The sandbox decides how to launch them. Callers never get a mutable
//! command or a way to switch an isolated request to host execution.
use super::{CommandSpec, Sandbox, SandboxError, WrappedCommand};
use crate::{
    ChildKind, SpawnLedger,
    owned::{OwnedChild, PipeChild},
};
use std::{io, path::PathBuf, process::Stdio};

pub enum ProcessSpec {
    GitDiff { cwd: PathBuf, path: Option<String> },
}

impl ProcessSpec {
    pub(super) fn wrap(
        self,
        sandbox: &(impl Sandbox + ?Sized),
    ) -> Result<ProcessLaunch, SandboxError> {
        match self {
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
                    label: "git-diff",
                }))
            }
        }
    }
}

/// One prepared, single-use launch. Both output streams are always pipes.
pub struct ProcessLaunch(Backend);

enum Backend {
    Command {
        command: WrappedCommand,
        stdin: Stdio,
        kind: ChildKind,
        label: &'static str,
    },
}

impl ProcessLaunch {
    pub fn program(&self) -> &str {
        match &self.0 {
            Backend::Command { command, .. } => &command.program,
        }
    }

    pub async fn spawn(self, ledger: Option<SpawnLedger>) -> io::Result<PipeChild> {
        match self.0 {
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
                OwnedChild::spawn_blocking(ledger, kind, Some(label.to_owned()), command)
                    .await
                    .map(PipeChild::Command)
            }
        }
    }
}
