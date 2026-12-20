use super::{ProcessGroup, has_exited, wait_for_exit};
use crate::ledger::ChildEntry;
use std::{io, process::ExitStatus};

#[derive(Debug)]
pub(crate) struct GroupChild {
    /// `None` only while `Drop` hands the child to the ledger's reaper.
    child: Option<tokio::process::Child>,
    group: ProcessGroup,
    entry: Option<ChildEntry>,
}

impl GroupChild {
    pub(crate) fn spawn(command: &mut tokio::process::Command) -> io::Result<Self> {
        let child = command.spawn()?;
        #[cfg(unix)]
        let group = ProcessGroup::new(child.id());
        #[cfg(windows)]
        let group = ProcessGroup::new(child.raw_handle())?;
        Ok(Self {
            child: Some(child),
            group,
            entry: None,
        })
    }

    pub(crate) fn attach(&mut self, entry: ChildEntry) {
        self.entry = Some(entry);
    }

    fn note_reaped(&mut self) {
        if let Some(entry) = self.entry.take() {
            entry.reaped();
        }
    }

    pub(crate) fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.child.as_mut().and_then(|child| child.stdin.take())
    }

    pub(crate) fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.as_mut().and_then(|child| child.stdout.take())
    }

    pub(crate) fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.as_mut().and_then(|child| child.stderr.take())
    }

    pub(crate) fn id(&self) -> Option<u32> {
        self.child.as_ref().and_then(tokio::process::Child::id)
    }

    pub(crate) const fn group(&self) -> &ProcessGroup {
        &self.group
    }

    pub(crate) fn kill(&self) {
        self.group.kill();
    }

    pub(crate) async fn exited(&self) -> io::Result<()> {
        // Subscribed before the first look, so an exit between the look and
        // the await still wakes it.
        #[cfg(unix)]
        let mut child_signals =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
        loop {
            match self.group.leader() {
                Some(leader) if !has_exited(leader.clone())? => {
                    #[cfg(unix)]
                    child_signals.recv().await;
                    #[cfg(windows)]
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                _ => return Ok(()),
            }
        }
    }

    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        loop {
            self.exited().await?;
            let child = &mut self.child;
            let reaped = match self.group.leader() {
                Some(leader) => match has_exited(leader) {
                    Ok(true) => self.group.kill_and_reap(|| try_wait(child))?,
                    Ok(false) => None,
                    Err(error) => {
                        self.group.release();
                        return Err(error);
                    }
                },
                None => try_wait(child)?,
            };
            if let Some(status) = reaped {
                self.note_reaped();
                return Ok(status);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    pub(crate) fn kill_and_reap_blocking(&mut self) -> io::Result<()> {
        self.kill();
        if let Some(leader) = self.group.leader() {
            wait_for_exit(leader)?;
            let child = &mut self.child;
            self.group.kill_and_reap(|| try_wait(child))?;
        }
        self.note_reaped();
        Ok(())
    }

    pub(crate) async fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
        self.kill();
        self.wait().await
    }
}

fn try_wait(child: &mut Option<tokio::process::Child>) -> io::Result<Option<ExitStatus>> {
    child
        .as_mut()
        .map_or(Ok(None), tokio::process::Child::try_wait)
}

impl Drop for GroupChild {
    fn drop(&mut self) {
        self.group.kill_and_release();
        if let (Some(entry), Some(child)) = (self.entry.take(), self.child.take()) {
            entry.reap_in_background(child);
        }
    }
}
