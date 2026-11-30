//! Private helper-process backend. Both launch modes share authentication and reap.
use crate::{
    image::GuardImage,
    wire::{self, LaunchMode},
};
use std::{
    io,
    os::fd::AsRawFd,
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio},
    time::Instant,
};

#[derive(Debug)]
pub(crate) struct HelperProcess(Child);
impl HelperProcess {
    pub(crate) fn spawn(
        image: &GuardImage,
        mode: LaunchMode,
        name: &str,
        nonce: &str,
        stdio: [Stdio; 3],
    ) -> io::Result<Self> {
        let (path, flag) = match mode {
            LaunchMode::Direct => (image.inherited_exec_path(), "--launch"),
            LaunchMode::Pty => (image.pty_exec_path(), "--launch-pty"),
        };
        let [dev, ino] = image.identity_args();
        let [stdin, stdout, stderr] = stdio;
        Command::new(path)
            .args([
                flag,
                &dev,
                &ino,
                &std::process::id().to_string(),
                &unsafe { libc::getuid() }.to_string(),
                name,
                nonce,
            ])
            // Do not use portable-pty's spawn_command: even env_clear there
            // adds SHELL. No loader/target environment reaches this helper.
            .env_clear()
            .current_dir("/")
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .map(Self)
    }
    pub(crate) fn id(&self) -> u32 {
        self.0.id()
    }
    pub(crate) fn kill(&mut self) -> io::Result<()> {
        self.0.kill()
    }
    pub(crate) fn wait(&mut self) -> io::Result<bool> {
        self.0.wait().map(|status| status.success())
    }
    pub(crate) fn wait_until(&mut self, end: Option<Instant>) -> io::Result<bool> {
        let Some(end) = end else {
            return self.wait();
        };
        if let Some(status) = self.0.try_wait()? {
            return Ok(status.success());
        }
        let pidfd = crate::pidfd_open(self.id() as i32)?;
        wire::poll(&mut [wire::fd(pidfd.as_raw_fd(), libc::POLLIN)], Some(end))?;
        self.0
            .try_wait()?
            .map(|status| status.success())
            .ok_or_else(|| io::ErrorKind::TimedOut.into())
    }
    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.0.stdin.take()
    }
    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.0.stdout.take()
    }
    pub(crate) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.0.stderr.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_expired_reap_deadline_never_joins_a_live_helper() {
        let shell = std::env::var_os("EVORCH_TEST_SHELL").unwrap_or_else(|| "/bin/sh".into());
        let mut child = HelperProcess(
            Command::new(shell)
                .args(["-c", "read -r release; exit 0"])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let timed_out = child.wait_until(Some(Instant::now()));
        drop(child.take_stdin());
        assert!(child.wait_until(None).unwrap());
        assert_eq!(timed_out.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(child.wait_until(Some(Instant::now())).unwrap());
    }
}
