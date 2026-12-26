//! The owners where there is no Unix launch (Windows, #1954): every start is refused by
//! [`crate::platform::process_start`], so no owner value can exist (D-NOPROC). The signatures
//! are those of the Unix owners.
use super::OwnedCommand;
use crate::{
    ledger::{Admission, ChildKind, SpawnLedger},
    platform,
};
use std::{
    convert::Infallible,
    io,
    process::{ChildStderr, ChildStdin, ChildStdout, ExitStatus},
};

/// The end of every launch: the description's own error, then the refusal.
fn refused(command: &OwnedCommand) -> io::Result<Infallible> {
    command.check_nul()?;
    platform::process_start(command.program())
        .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error))
}

#[derive(Clone, Debug)]
pub struct OwnedGroup(Infallible);
impl OwnedGroup {
    pub fn id(&self) -> Option<u32> {
        match self.0 {}
    }
    pub fn kill(&self) -> io::Result<()> {
        match self.0 {}
    }
    pub fn terminate(&self) -> io::Result<()> {
        match self.0 {}
    }
}

#[derive(Debug)]
pub struct OwnedChild(Infallible);
impl OwnedChild {
    pub fn spawn(command: &mut OwnedCommand) -> io::Result<Self> {
        Self::spawn_in(&Admission::unmanaged(), ChildKind::Other, None, command)
    }
    pub fn spawn_in(
        _admission: &Admission<'_>,
        _kind: ChildKind,
        _label: Option<&str>,
        command: &mut OwnedCommand,
    ) -> io::Result<Self> {
        refused(command).map(Self)
    }
    pub async fn spawn_blocking_until(
        _ledger: SpawnLedger,
        _kind: ChildKind,
        command: OwnedCommand,
        _cancel: tokio::sync::watch::Receiver<bool>,
        _deadline: tokio::time::Instant,
    ) -> io::Result<Self> {
        refused(&command).map(Self)
    }
    pub fn id(&self) -> Option<u32> {
        match self.0 {}
    }
    pub fn group(&self) -> &OwnedGroup {
        match self.0 {}
    }
    pub fn kill(&self) -> io::Result<()> {
        match self.0 {}
    }
    pub fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        match self.0 {}
    }
    pub fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        match self.0 {}
    }
    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        match self.0 {}
    }
    pub async fn exited(&self) -> io::Result<()> {
        match self.0 {}
    }
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        match self.0 {}
    }
    pub async fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
        match self.0 {}
    }
    pub fn kill_and_reap_blocking(&mut self) -> io::Result<()> {
        match self.0 {}
    }
}

#[derive(Debug)]
pub struct OwnedSession(Infallible);
impl OwnedSession {
    pub fn spawn(command: &mut OwnedCommand) -> io::Result<Self> {
        Self::spawn_in(&Admission::unmanaged(), ChildKind::Other, None, command)
    }
    pub fn spawn_in(
        _admission: &Admission<'_>,
        _kind: ChildKind,
        _label: Option<&str>,
        command: &mut OwnedCommand,
    ) -> io::Result<Self> {
        refused(command).map(Self)
    }
    pub fn id(&self) -> Option<u32> {
        match self.0 {}
    }
    pub fn group(&self) -> &OwnedGroup {
        match self.0 {}
    }
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        match self.0 {}
    }
    pub fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
        match self.0 {}
    }
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        match self.0 {}
    }
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        match self.0 {}
    }
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        match self.0 {}
    }
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match self.0 {}
    }
    pub fn output(self, _input: Option<&[u8]>) -> io::Result<std::process::Output> {
        match self.0 {}
    }
}

#[cfg(test)]
mod tests {
    use std::{io, sync::Arc};

    use super::*;
    use crate::{
        CommandSpec, PlannedSandbox, SandboxConfig, SandboxError, SessionError, ShellCpuBudget,
        composition::{production_sandbox, unsandboxed},
    };

    fn assert_refused<T: std::fmt::Debug>(result: io::Result<T>) {
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(matches!(
            error
                .get_ref()
                .and_then(|source| source.downcast_ref::<SandboxError>()),
            Some(SandboxError::Unavailable { .. })
        ));
    }

    fn spec() -> CommandSpec {
        CommandSpec {
            program: "cmd".into(),
            args: vec!["/c".into(), "exit".into()],
            cwd: None,
            extra_env: vec![],
        }
    }

    // Given: a ledger with an open fence / When: every launch entry of the typed owners is used /
    // Then: each is refused as unavailable, nothing is registered, and no admission is left, so
    // the fence closes.
    #[tokio::test]
    async fn every_launch_entry_refuses_and_registers_nothing() {
        let ledger = SpawnLedger::new();
        let mut command = OwnedCommand::new("cmd");
        assert_refused(OwnedChild::spawn(&mut command));
        {
            let admission = ledger.admit().unwrap();
            assert_refused(OwnedChild::spawn_in(
                &admission,
                ChildKind::Other,
                None,
                &mut command,
            ));
        }
        assert_refused(
            OwnedChild::spawn_blocking(
                Some(ledger.clone()),
                ChildKind::Other,
                None,
                OwnedCommand::new("cmd"),
            )
            .await,
        );
        let budget = Arc::new(ShellCpuBudget::new(
            "refused",
            None,
            Arc::new(|_: &std::path::Path| None),
            ledger.clone(),
        ));
        assert_refused(
            OwnedChild::spawn_blocking_with_cpu(
                Some(ledger.clone()),
                ChildKind::ShellJob,
                None,
                OwnedCommand::new("cmd"),
                Some(budget.for_project(None)),
            )
            .await,
        );
        let (_cancel, receiver) = tokio::sync::watch::channel(false);
        assert_refused(
            OwnedChild::spawn_blocking_until(
                ledger.clone(),
                ChildKind::Other,
                OwnedCommand::new("cmd"),
                receiver,
                tokio::time::Instant::now(),
            )
            .await,
        );
        assert_refused(OwnedSession::spawn(&mut command));
        assert_refused(OwnedSession::spawn_owned(
            Some(&ledger),
            ChildKind::Other,
            None,
            &mut command,
        ));
        assert_eq!(ledger.child_stats().registered, 0);
        ledger.close_fence();
    }

    // Given: the direct, the production and the planned sandbox / When: a command is wrapped and
    // started / Then: the direct description is still built but its session is refused, the
    // production sandbox is unavailable, and an uninitialized planned one refuses at wrap.
    #[test]
    fn a_wrapped_command_cannot_start() {
        let wrapped = unsandboxed().wrap(spec()).unwrap();
        assert_eq!(wrapped.program, "cmd");
        assert!(matches!(
            wrapped.preflight(),
            Err(SandboxError::Unavailable { .. })
        ));
        match OwnedSession::spawn_sandboxed(None, &*unsandboxed(), spec()) {
            Err(SessionError::Io(error)) => assert_refused::<()>(Err(error)),
            other => panic!("expected the refusal, got {other:?}"),
        }
        let dir = tempfile::tempdir().unwrap();
        let config = SandboxConfig::new(dir.path().into());
        assert!(matches!(
            production_sandbox(config.clone()),
            Err(SandboxError::Unavailable { .. })
        ));
        let planned = PlannedSandbox::new(config, SpawnLedger::new());
        assert!(matches!(
            OwnedSession::spawn_sandboxed(None, &planned, spec()),
            Err(SessionError::Sandbox(SandboxError::Unavailable { .. }))
        ));
    }
}
