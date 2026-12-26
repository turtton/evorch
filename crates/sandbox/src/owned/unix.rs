//! Non-Linux adapter. On macOS every non-PTY launch goes through the launcher
//! (`owned::launcher`, ADR 0052, step 5); elsewhere it is the plain backend.
use super::OwnedCommand;
#[derive(Clone, Debug)]
pub struct OwnedGroup(pub(super) crate::process::ProcessGroup);
impl OwnedGroup {
    pub fn id(&self) -> Option<u32> {
        self.0.leader().map(|pid| pid.as_raw_nonzero().get() as u32)
    }
    pub fn kill(&self) -> io::Result<()> {
        self.0.kill();
        Ok(())
    }
    pub fn terminate(&self) -> io::Result<()> {
        self.0.terminate();
        Ok(())
    }
}
use crate::{
    ledger::{Admission, ChildKind},
    process::GroupChild,
    session::StdioSession,
};
use std::{
    io,
    process::{ChildStderr, ChildStdin, ChildStdout, ExitStatus},
};
/// The command to spawn for `command`, under the launch policy: through the
/// launcher on macOS, directly elsewhere.
fn launch_command(
    command: &mut OwnedCommand,
) -> io::Result<(std::process::Command, crate::process::Launch)> {
    #[cfg(target_os = "macos")]
    {
        super::launcher::prepare(command)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut raw = command.raw()?;
        crate::process::apply_launch_policy(&mut raw);
        Ok((raw, ()))
    }
}
#[derive(Debug)]
pub struct OwnedChild {
    child: GroupChild,
    group: OwnedGroup,
}
impl OwnedChild {
    pub fn spawn(command: &mut OwnedCommand) -> io::Result<Self> {
        Self::spawn_in(&Admission::unmanaged(), ChildKind::Other, None, command)
    }
    pub fn spawn_in(
        admission: &Admission<'_>,
        kind: ChildKind,
        label: Option<&str>,
        command: &mut OwnedCommand,
    ) -> io::Result<Self> {
        admission
            .spawn_group(kind, label, launch_command(command)?)
            .map(|child| Self {
                group: OwnedGroup(child.group().clone()),
                child,
            })
    }
    /// [`spawn_in`](Self::spawn_in) whose commit to execute goes through `gate`; see
    /// `GroupChild::spawn_gated`.
    pub(crate) fn spawn_in_gated(
        admission: &Admission<'_>,
        kind: ChildKind,
        command: &mut OwnedCommand,
        gate: &crate::process::CommitGate<'_>,
    ) -> io::Result<Self> {
        admission
            .spawn_group_gated(kind, launch_command(command)?, gate)
            .map(|child| Self {
                group: OwnedGroup(child.group().clone()),
                child,
            })
    }
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }
    pub fn group(&self) -> &OwnedGroup {
        &self.group
    }
    pub fn kill(&self) -> io::Result<()> {
        self.child.kill();
        Ok(())
    }
    pub fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.child.take_stdin()
    }
    pub fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.take_stdout()
    }
    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.take_stderr()
    }
    pub async fn exited(&self) -> io::Result<()> {
        self.child.exited().await
    }
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait().await
    }
    pub async fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
        self.child.kill_and_wait().await
    }
    /// Kills the group and confirms it empty before its launcher is reaped (macOS, ADR 0053
    /// D4); see `GroupChild::kill_and_confirm_group`.
    ///
    /// # Errors
    /// The group was not confirmed empty by `within`, or the reap failed; the call can be
    /// made again.
    #[cfg(target_os = "macos")]
    pub async fn kill_and_confirm_group(
        &mut self,
        within: std::time::Duration,
    ) -> io::Result<ExitStatus> {
        self.child.kill_and_confirm_group(within).await
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) async fn kill_and_confirm_group_with(
        &mut self,
        within: std::time::Duration,
        wait_until_only: fn(u32, &[u32], std::time::Instant) -> Result<(), crate::group::WaitError>,
    ) -> io::Result<ExitStatus> {
        self.child
            .kill_and_confirm_group_with(within, wait_until_only)
            .await
    }
    pub fn kill_and_reap_blocking(&mut self) -> io::Result<()> {
        self.child.kill_and_reap_blocking()
    }
    /// Replaces the group wait of the retirement (ADR 0054 D2), so a test can make it fail.
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn set_group_wait(&mut self, wait: crate::process::GroupWait) {
        self.child.set_group_wait(wait);
    }
}
#[derive(Debug)]
pub struct OwnedSession {
    session: StdioSession,
    group: OwnedGroup,
}
impl OwnedSession {
    pub fn spawn(command: &mut OwnedCommand) -> io::Result<Self> {
        Self::spawn_in(&Admission::unmanaged(), ChildKind::Other, None, command)
    }
    pub fn spawn_in(
        admission: &Admission<'_>,
        kind: ChildKind,
        label: Option<&str>,
        command: &mut OwnedCommand,
    ) -> io::Result<Self> {
        StdioSession::spawn_command_in(admission, kind, label, launch_command(command)?).map(
            |session| Self {
                group: OwnedGroup(session.owned_group().clone()),
                session,
            },
        )
    }
    pub fn id(&self) -> Option<u32> {
        self.session
            .owned_group()
            .leader()
            .map(|pid| pid.as_raw_nonzero().get() as u32)
    }
    pub fn group(&self) -> &OwnedGroup {
        &self.group
    }
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.session.take_stdin();
        self.session.wait_for_status()
    }
    pub fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
        self.group().kill()?;
        self.wait()
    }
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.session.take_stdin()
    }
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.session.take_stdout()
    }
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.session.take_stderr()
    }
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.session.try_wait()
    }
    pub fn output(self, input: Option<&[u8]>) -> io::Result<std::process::Output> {
        self.session.output(input)
    }
    /// Replaces the group wait of the retirement (ADR 0054 D2), so a test can make it fail.
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn set_group_wait(&mut self, wait: crate::process::GroupWait) {
        self.session.set_group_wait(wait);
    }
}
