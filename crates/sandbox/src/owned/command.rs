//! Typed target-only configuration. No raw Command or pre_exec conversion.
use std::{
    ffi::OsStr,
    path::Path,
    process::{Command, Stdio},
};

#[cfg(all(test, target_os = "linux"))]
#[test]
fn bounded_management_command_captures_failure_stderr_without_mixing_streams() {
    use std::time::{Duration, Instant};
    let shell = std::env::var_os("EVORCH_TEST_SHELL").unwrap_or_else(|| "/bin/sh".into());
    let mut command = OwnedCommand::new(shell);
    command.args(["-c", "printf out; printf 'Access denied' >&2; exit 1"]);
    let deadline = Instant::now() + Duration::from_secs(2);
    let output = command
        .bounded_output(deadline, deadline + Duration::from_millis(100))
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"out");
    assert_eq!(output.stderr, b"Access denied");
}

/// A non-PTY launch. Inherited closed stdio is normalized to /dev/null by
/// helper startup; explicit pipes/null/files retain their usual semantics.
///
/// Raw commands cannot cross the ownership boundary:
/// ```compile_fail
/// let mut raw = tokio::process::Command::new("true");
/// let _ = sandbox::owned::OwnedChild::spawn(&mut raw);
/// ```
#[derive(Debug)]
pub struct OwnedCommand {
    command: Command,
    inherit_env: bool,
    /// std replaces an argument holding a NUL with a placeholder and only fails
    /// at spawn; the owner API keeps the failure rather than run the placeholder.
    saw_nul: bool,
    #[cfg(target_os = "linux")]
    runtime: Option<process_guard::GuardRuntime>,
    #[cfg(target_os = "linux")]
    cpu: Option<crate::cpu_budget::linux::Placement>,
    stdio: [Option<Stdio>; 3],
    #[cfg(unix)]
    /// See [`OwnedCommand::inherit_fds`].
    fds: Vec<std::sync::Arc<std::os::fd::OwnedFd>>,
}
impl OwnedCommand {
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        let program = program.as_ref();
        Self {
            command: Command::new(program),
            inherit_env: true,
            saw_nul: has_nul(program),
            #[cfg(target_os = "linux")]
            runtime: None,
            #[cfg(target_os = "linux")]
            cpu: None,
            stdio: [None, None, None],
            #[cfg(unix)]
            fds: Vec::new(),
        }
    }
    #[cfg(unix)]
    /// Descriptors the target inherits as 3, 4, ... in this order, and no
    /// others. Only the guarded Linux launch supports them; elsewhere a launch
    /// with any is refused.
    pub fn inherit_fds(
        &mut self,
        fds: impl IntoIterator<Item = std::sync::Arc<std::os::fd::OwnedFd>>,
    ) -> &mut Self {
        self.fds.extend(fds);
        self
    }
    /// Explicit library runtime takes precedence over installed/inherited policy.
    #[cfg(target_os = "linux")]
    pub fn guard_runtime(&mut self, runtime: &process_guard::GuardRuntime) -> &mut Self {
        self.runtime = Some(runtime.clone());
        self
    }
    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.saw_nul |= has_nul(arg.as_ref());
        self.command.arg(arg);
        self
    }
    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for arg in args {
            self.arg(arg);
        }
        self
    }
    pub fn env(&mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> &mut Self {
        self.saw_nul |= has_nul(key.as_ref()) || has_nul(value.as_ref());
        self.command.env(key, value);
        self
    }
    pub fn envs<I, K, V>(&mut self, env: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        for (key, value) in env {
            self.env(key, value);
        }
        self
    }
    /// Clear inherited Git settings before supplying the caller's explicit
    /// overrides. A project reader, snapshot or replay must not inherit a
    /// Git directory or index selected for an unrelated parent process.
    pub fn remove_inherited_git_environment(&mut self) -> &mut Self {
        for (name, _) in std::env::vars_os() {
            if crate::exec::environment::key_starts_with(&name, "GIT_") {
                self.env_remove(name);
            }
        }
        self
    }
    pub fn env_clear(&mut self) -> &mut Self {
        self.inherit_env = false;
        self.command.env_clear();
        self
    }
    pub fn env_remove(&mut self, key: impl AsRef<OsStr>) -> &mut Self {
        self.saw_nul |= has_nul(key.as_ref());
        self.command.env_remove(key);
        self
    }
    pub fn current_dir(&mut self, dir: impl AsRef<Path>) -> &mut Self {
        self.saw_nul |= has_nul(dir.as_ref().as_os_str());
        self.command.current_dir(dir);
        self
    }
    pub fn stdin(&mut self, fd: impl Into<Stdio>) -> &mut Self {
        self.stdio[0] = Some(fd.into());
        self
    }
    pub fn stdout(&mut self, fd: impl Into<Stdio>) -> &mut Self {
        self.stdio[1] = Some(fd.into());
        self
    }
    pub fn stderr(&mut self, fd: impl Into<Stdio>) -> &mut Self {
        self.stdio[2] = Some(fd.into());
        self
    }
    pub(super) fn prepare_shell_cpu(
        &mut self,
        placement: Option<crate::ShellCpuPlacement>,
    ) -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            self.cpu = placement.map(|p| p.prepare()).transpose()?.flatten();
        }
        #[cfg(not(target_os = "linux"))]
        let _ = placement;
        Ok(())
    }
    /// The error std reports at spawn for a NUL in any argument, name or path.
    pub(super) fn check_nul(&self) -> std::io::Result<()> {
        if self.saw_nul {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "nul byte found in provided data",
            ));
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    pub(super) fn launch_spec(&self) -> std::io::Result<process_guard::LaunchSpec> {
        use std::{collections::BTreeMap, os::unix::ffi::OsStrExt};
        self.check_nul()?;
        let mut env = if self.inherit_env {
            std::env::vars_os().collect::<BTreeMap<_, _>>()
        } else {
            BTreeMap::new()
        };
        for (key, value) in self.command.get_envs() {
            if let Some(value) = value {
                env.insert(key.to_owned(), value.to_owned());
            } else {
                env.remove(key);
            }
        }
        let cwd = self
            .command
            .get_current_dir()
            .map(Path::to_path_buf)
            .map(Ok)
            .unwrap_or_else(std::env::current_dir)?;
        let cwd = if cwd.is_absolute() {
            cwd
        } else {
            std::env::current_dir()?.join(cwd)
        };
        Ok(process_guard::LaunchSpec {
            argv: std::iter::once(self.command.get_program())
                .chain(self.command.get_args())
                .map(|v| v.as_bytes().to_vec())
                .collect(),
            env: env
                .into_iter()
                .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
                .collect(),
            cwd: cwd.as_os_str().as_bytes().to_vec(),
            fds: self.fds.clone(),
        })
    }
    #[cfg(target_os = "linux")]
    pub(super) fn launch(&mut self) -> std::io::Result<process_guard::GuardChild> {
        self.launch_with(None)
    }
    #[cfg(target_os = "linux")]
    pub(super) fn launch_with(
        &mut self,
        control: Option<process_guard::LaunchControl<'_>>,
    ) -> std::io::Result<process_guard::GuardChild> {
        let spec = self.launch_spec()?;
        let runtime = process_guard::GuardRuntime::for_library(self.runtime.as_ref())?;
        let stdio = self
            .stdio
            .each_mut()
            .map(|fd| fd.take().unwrap_or_else(Stdio::inherit));
        match (control, &self.cpu) {
            (Some(control), _) => runtime.spawn_controlled(&spec, stdio, control),
            (None, Some(cpu)) => {
                runtime.spawn_with_placement(&spec, stdio, &|helper, ready, deadline| {
                    cpu.place(helper, ready, deadline)
                })
            }
            (None, None) => runtime.spawn(&spec, stdio),
        }
    }
    #[cfg(target_os = "linux")]
    pub(super) fn launch_pty(
        &self,
        size: portable_pty::PtySize,
    ) -> std::io::Result<(process_guard::GuardChild, process_guard::PtyMaster)> {
        let spec = self.launch_spec()?;
        let runtime = process_guard::GuardRuntime::for_library(self.runtime.as_ref())?;
        if let Some(cpu) = &self.cpu {
            runtime.spawn_pty_with_placement(
                &spec,
                size,
                Some(&|helper, ready, deadline| cpu.place(helper, ready, deadline)),
            )
        } else {
            runtime.spawn_pty(&spec, size)
        }
    }

    /// For trusted management commands only. A finite, unregistered launch
    /// cannot take a second admission while a shell already holds the fence.
    #[cfg(target_os = "linux")]
    pub(crate) fn bounded_output(
        &self,
        deadline: std::time::Instant,
        reap_deadline: std::time::Instant,
    ) -> std::io::Result<std::process::Output> {
        use process_guard::{GuardRuntime, wire};
        use std::{
            io::{self, Read},
            os::fd::AsRawFd,
            time::Instant,
        };

        fn nonblocking(fd: i32) -> io::Result<()> {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        let runtime = GuardRuntime::for_library(self.runtime.as_ref())?;
        let mut child = runtime.spawn_until(
            &self.launch_spec()?,
            [Stdio::null(), Stdio::piped(), Stdio::piped()],
            deadline,
            reap_deadline,
        )?;
        let result = (|| {
            let mut stdout = child
                .take_stdout()
                .ok_or_else(|| io::Error::other("missing management stdout"))?;
            let mut stderr = child
                .take_stderr()
                .ok_or_else(|| io::Error::other("missing management stderr"))?;
            let fds = [stdout.as_raw_fd(), stderr.as_raw_fd()];
            for fd in fds {
                nonblocking(fd)?;
            }
            let pipes: [&mut dyn Read; 2] = [&mut stdout, &mut stderr];
            child.request_wait()?;
            let mut data = [Vec::new(), Vec::new()];
            let mut eof = [false; 2];
            let monitor = child.monitor()?;
            loop {
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let mut read = false;
                for i in 0..2 {
                    if eof[i] {
                        continue;
                    }
                    let mut buf = [0; 1024];
                    match pipes[i].read(&mut buf) {
                        Ok(0) => eof[i] = true,
                        Ok(n) => {
                            if data[0].len() + data[1].len() + n > 8192 {
                                return Err(io::Error::other("management output exceeds 8 KiB"));
                            }
                            data[i].extend_from_slice(&buf[..n]);
                            read = true;
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ) => {}
                        Err(e) => return Err(e),
                    }
                }
                let status = child.poll_status()?;
                if let Some(status) = status
                    && eof == [true; 2]
                {
                    let [stdout, stderr] = data;
                    return Ok(std::process::Output {
                        status,
                        stdout,
                        stderr,
                    });
                }
                if !read {
                    wire::poll(
                        &mut [
                            wire::fd(if eof[0] { -1 } else { fds[0] }, libc::POLLIN),
                            wire::fd(if eof[1] { -1 } else { fds[1] }, libc::POLLIN),
                            wire::fd(
                                if status.is_some() {
                                    -1
                                } else {
                                    child.control().as_raw_fd()
                                },
                                libc::POLLIN,
                            ),
                            wire::fd(
                                if status.is_some() {
                                    -1
                                } else {
                                    monitor.as_raw_fd()
                                },
                                libc::POLLIN,
                            ),
                        ],
                        Some(deadline),
                    )?;
                }
            }
        })();
        if result.is_err() {
            let _ = child.force_kill();
            if child.wait().is_err() {
                return Err(io::Error::other(process_guard::LaunchCleanupUnconfirmed));
            }
        }
        result
    }
    #[cfg(windows)]
    pub(super) fn pty(&self) -> std::io::Result<(&Command, bool)> {
        self.check_nul()?;
        Ok((&self.command, self.inherit_env))
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    fn check_no_fds(&self) -> std::io::Result<()> {
        if self.fds.is_empty() {
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "inherited descriptors need the guarded Linux launch",
            ))
        }
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    pub(super) fn pty(&self) -> std::io::Result<portable_pty::CommandBuilder> {
        self.check_nul()?;
        self.check_no_fds()?;
        let mut command = portable_pty::CommandBuilder::new(self.command.get_program());
        command.args(self.command.get_args());
        if !self.inherit_env {
            command.env_clear();
        }
        for (key, value) in self.command.get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        command.cwd(
            self.command
                .get_current_dir()
                .map(Path::to_path_buf)
                .map(Ok)
                .unwrap_or_else(std::env::current_dir)?,
        );
        Ok(command)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn raw(&mut self) -> std::io::Result<Command> {
        self.check_nul()?;
        #[cfg(unix)]
        self.check_no_fds()?;
        let mut command = Command::new(self.command.get_program());
        command.args(self.command.get_args());
        self.configure(&mut command);
        Ok(command)
    }
    /// The command that starts `program` with `leading` arguments followed by
    /// this command's program and arguments, with this command's environment,
    /// directory and standard streams: how the macOS launcher is started.
    #[cfg(target_os = "macos")]
    pub(super) fn raw_through(
        &mut self,
        program: &std::path::Path,
        leading: &[&OsStr],
    ) -> std::io::Result<Command> {
        self.check_nul()?;
        self.check_no_fds()?;
        let mut command = Command::new(program);
        command
            .args(leading)
            .arg(self.command.get_program())
            .args(self.command.get_args());
        self.configure(&mut command);
        Ok(command)
    }
    /// The command that starts `program` with `leading` arguments followed by
    /// this command's program and arguments, with this command's environment
    /// and directory, and `terminal` (a pseudo-terminal's device) as its
    /// standard streams: how the macOS launcher starts a PTY job.
    #[cfg(target_os = "macos")]
    pub(super) fn pty_through(
        &self,
        program: &std::path::Path,
        leading: &[&OsStr],
        terminal: &std::fs::File,
    ) -> std::io::Result<Command> {
        self.check_nul()?;
        self.check_no_fds()?;
        let mut command = Command::new(program);
        command
            .args(leading)
            .arg(self.command.get_program())
            .args(self.command.get_args());
        self.configure_environment(&mut command);
        command
            .stdin(terminal.try_clone()?)
            .stdout(terminal.try_clone()?)
            .stderr(terminal.try_clone()?);
        Ok(command)
    }
    #[cfg(not(target_os = "linux"))]
    fn configure(&mut self, command: &mut Command) {
        self.configure_environment(command);
        let [input, output, error] = self
            .stdio
            .each_mut()
            .map(|fd| fd.take().unwrap_or_else(Stdio::inherit));
        command.stdin(input).stdout(output).stderr(error);
    }
    #[cfg(not(target_os = "linux"))]
    fn configure_environment(&self, command: &mut Command) {
        if !self.inherit_env {
            command.env_clear();
        }
        for (key, value) in self.command.get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        if let Some(cwd) = self.command.get_current_dir() {
            command.current_dir(cwd);
        }
    }
}

fn has_nul(value: &OsStr) -> bool {
    value.as_encoded_bytes().contains(&0)
}

#[cfg(all(test, windows))]
#[test]
fn git_environment_is_removed_before_explicit_overrides() {
    const STEP: &str = "EVORCH_TEST_GIT_ENV_STEP";
    let exe = std::env::current_exe().unwrap();
    let args = [
        "--exact",
        "owned::command::git_environment_is_removed_before_explicit_overrides",
        "--nocapture",
    ];
    let output = match std::env::var(STEP).as_deref() {
        Ok("launch") => {
            assert_eq!(std::env::var("GIT_INDEX_FILE").unwrap(), "stale");
            let mut cmd = OwnedCommand::new(&exe);
            cmd.args(args)
                .remove_inherited_git_environment()
                .env(STEP, "verify")
                .env("GIT_DIR", "chosen")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            cmd.raw().unwrap().output().unwrap()
        }
        Ok("verify") => {
            assert!(std::env::var_os("GIT_INDEX_FILE").is_none());
            assert_eq!(std::env::var("GIT_DIR").unwrap(), "chosen");
            assert_eq!(std::env::var("GITFIXTURE").unwrap(), "preserved");
            return;
        }
        _ => Command::new(exe)
            .args(args)
            .env(STEP, "launch")
            .env("git_Dir", "stale")
            .env("Git_Index_File", "stale")
            .env("GITFIXTURE", "preserved")
            .output()
            .unwrap(),
    };
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn a_launcher_cannot_silently_drop_inherited_descriptors() {
    let mut command = OwnedCommand::new("/usr/bin/true");
    command.inherit_fds([std::sync::Arc::new(
        std::fs::File::open("/dev/null").unwrap().into(),
    )]);
    let error = command.raw_through(Path::new("/unused"), &[]).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
}
