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

    /// Wait for the owner and both pipes together. The owner retires
    /// descendants holding a pipe before reporting exit.
    pub async fn output(&mut self) -> io::Result<std::process::Output> {
        self.collect(usize::MAX).await
    }

    async fn collect(&mut self, limit: usize) -> io::Result<std::process::Output> {
        async fn read(
            pipe: Option<impl tokio::io::AsyncRead + Unpin>,
            limit: usize,
        ) -> io::Result<Vec<u8>> {
            use tokio::io::AsyncReadExt;
            let mut data = Vec::new();
            if let Some(pipe) = pipe {
                pipe.take((limit as u64).saturating_add(1))
                    .read_to_end(&mut data)
                    .await?;
                if data.len() > limit {
                    return Err(io::ErrorKind::FileTooLarge.into());
                }
            }
            Ok(data)
        }
        let (stdout, stderr) = (self.take_stdout(), self.take_stderr());
        let (status, stdout, stderr) =
            tokio::try_join!(self.wait(), read(stdout, limit), read(stderr, limit))?;
        Ok(std::process::Output {
            status,
            stdout,
            stderr,
        })
    }

    /// Bound each stream and the entire remaining operation. A timeout,
    /// cancellation or read failure discards all bytes and waits for
    /// retirement. An unconfirmed reap must take precedence over the cause.
    pub async fn output_until(
        &mut self,
        cancel: &tokio::sync::watch::Receiver<bool>,
        deadline: tokio::time::Instant,
        limit: usize,
    ) -> io::Result<std::process::Output> {
        let mut cancel = cancel.clone();
        let failure = tokio::select! {
            biased;
            _ = cancel.wait_for(|stop| *stop) => io::ErrorKind::Interrupted.into(),
            _ = tokio::time::sleep_until(deadline) => io::ErrorKind::TimedOut.into(),
            result = self.collect(limit) => match result {
                Ok(output) => return Ok(output),
                Err(error) => error,
            }
        };
        self.kill_and_wait().await?;
        Err(failure)
    }

    /// Observe exit while draining output. Unix keeps the group leader
    /// unreaped so a later kill cannot hit a reused process group. A Windows
    /// Job has stable identity and the owner caches its final status.
    pub async fn exited(&mut self) -> io::Result<()> {
        match self {
            Self::Command(child) => child.exited().await,
            #[cfg(windows)]
            Self::Isolated(child) => child.wait().await.map(|_| ()),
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
