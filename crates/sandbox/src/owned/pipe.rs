//! The common async pipe owner. Each backend keeps its launch, process
//! group and retirement proof, including when the caller is dropped.
use super::{OwnedChild, OwnedGroup};
use std::{io, process::ExitStatus};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

pub enum PipeChild {
    Command(OwnedChild),
    #[cfg(windows)]
    Isolated(crate::windows::Child),
}

impl PipeChild {
    pub fn group(&self) -> &OwnedGroup {
        match self {
            Self::Command(child) => child.group(),
            #[cfg(windows)]
            Self::Isolated(child) => child.group(),
        }
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        match self {
            Self::Command(child) => child.take_stdin(),
            #[cfg(windows)]
            Self::Isolated(child) => child.take_stdin(),
        }
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        match self {
            Self::Command(child) => child.take_stdout(),
            #[cfg(windows)]
            Self::Isolated(child) => child.take_stdout(),
        }
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        match self {
            Self::Command(child) => child.take_stderr(),
            #[cfg(windows)]
            Self::Isolated(child) => child.take_stderr(),
        }
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        match self {
            Self::Command(child) => child.wait().await,
            #[cfg(windows)]
            Self::Isolated(child) => child.wait().await,
        }
    }

    pub async fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
        match self {
            Self::Command(child) => child.kill_and_wait().await,
            #[cfg(windows)]
            Self::Isolated(child) => child.kill_and_wait().await,
        }
    }
}
