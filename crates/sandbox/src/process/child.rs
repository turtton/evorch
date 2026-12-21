use super::{ProcessGroup, has_exited, wait_for_exit};
use crate::ledger::ChildEntry;
use std::{io, process::ExitStatus};

#[derive(Debug)]
pub(crate) struct GroupChild {
    /// `None` only while `Drop` hands the child to the ledger's reaper.
    child: Option<tokio::process::Child>,
    group: ProcessGroup,
    entry: Option<ChildEntry>,
    /// The launcher's control channel, which carries the target's status.
    #[cfg(target_os = "macos")]
    control: crate::owned::launcher::Control,
    /// The result once the launcher was reaped, for a repeated wait.
    #[cfg(target_os = "macos")]
    finished: Option<Result<ExitStatus, String>>,
}

impl GroupChild {
    /// Starts `command`, which carries the launch policy, and registers its
    /// group with `register` under the admission fence. On macOS this
    /// happens before the launcher starts the target.
    pub(crate) fn spawn(
        (command, launch): (std::process::Command, super::Launch),
        register: impl FnOnce(&ProcessGroup) -> Option<ChildEntry>,
    ) -> io::Result<Self> {
        let child = tokio::process::Command::from(command).spawn()?;
        #[cfg(unix)]
        let group = ProcessGroup::new(child.id());
        #[cfg(windows)]
        let group = super::assign(&child)?;
        #[cfg(target_os = "macos")]
        let (control, entry) =
            match launch.handshake(child.id().unwrap_or_default(), group.stop_flag(), || {
                Ok(register(&group))
            }) {
                Ok((control, entry)) => {
                    group.watch_target(control.target());
                    (control, entry)
                }
                Err(failed) => {
                    group.kill_and_release();
                    // A registered launch leaves the ledger only once its
                    // launcher is reaped; otherwise Tokio reaps the dropped child.
                    // Without the launcher's own exec report the target
                    // may have run: the dropped entry stays unconfirmed.
                    if let (Some(Some(entry)), true) = (failed.registered, failed.confirmable) {
                        entry.reap_in_background(child);
                    }
                    return Err(failed.error);
                }
            };
        #[cfg(not(target_os = "macos"))]
        let entry = {
            let () = launch;
            register(&group)
        };
        Ok(Self {
            child: Some(child),
            group,
            entry,
            #[cfg(target_os = "macos")]
            control,
            #[cfg(target_os = "macos")]
            finished: None,
        })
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

    /// The target exited: on macOS its launcher sent the status or was lost;
    /// elsewhere the leader itself exited.
    #[cfg(target_os = "macos")]
    pub(crate) async fn exited(&self) -> io::Result<()> {
        self.control.wait().await;
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) async fn exited(&self) -> io::Result<()> {
        self.leader_exited().await
    }

    async fn leader_exited(&self) -> io::Result<()> {
        // Subscribed before the first look, so an exit between the look and
        // the await still wakes it.
        #[cfg(unix)]
        let mut child_signals =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
        loop {
            let Some(leader) = self.group.leader() else {
                return Ok(());
            };
            if has_exited(leader)? {
                return Ok(());
            }
            #[cfg(unix)]
            child_signals.recv().await;
            #[cfg(windows)]
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// The target's status. On macOS the launcher sent it (or was lost, and
    /// its own status stands in); it stays until its group is killed, which
    /// happens here, before it is reaped.
    #[cfg(target_os = "macos")]
    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        use crate::owned::launcher::Outcome;
        if let Some(finished) = &self.finished {
            return finished.clone().map_err(io::Error::other);
        }
        let outcome = self.control.wait().await;
        self.group.kill();
        if outcome
            == (Outcome::Lost {
                stop_requested: false,
            })
        {
            // Reaped, but the ledger keeps the stop unconfirmed.
            drop(self.entry.take());
        }
        let launcher = self.wait_for_leader().await?;
        let result = crate::owned::launcher::result(outcome, launcher);
        self.finished = Some(
            result
                .as_ref()
                .map(|status| *status)
                .map_err(ToString::to_string),
        );
        result
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.wait_for_leader().await
    }

    async fn wait_for_leader(&mut self) -> io::Result<ExitStatus> {
        loop {
            self.leader_exited().await?;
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
