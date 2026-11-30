//! Typed target-only configuration. No raw Command or pre_exec conversion.
use std::{
    ffi::OsStr,
    path::Path,
    process::{Command, Stdio},
};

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
        }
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
    pub(crate) fn bounded_output(&self, deadline: std::time::Instant) -> std::io::Result<Vec<u8>> {
        use process_guard::{GuardRuntime, wire};
        use std::{
            io::{self, Read},
            os::fd::AsRawFd,
            time::Instant,
        };

        let runtime = GuardRuntime::for_library(self.runtime.as_ref())?;
        let mut child = runtime.spawn_until(
            &self.launch_spec()?,
            [Stdio::null(), Stdio::piped(), Stdio::null()],
            deadline,
        )?;
        let result = (|| {
            let mut pipe = child
                .take_stdout()
                .ok_or_else(|| io::Error::other("missing management stdout"))?;
            let fd = pipe.as_raw_fd();
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                return Err(io::Error::last_os_error());
            }
            child.request_wait()?;
            let mut data = Vec::new();
            let mut eof = false;
            let mut status = None;
            let monitor = child.monitor()?;
            while !eof || status.is_none() {
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                if !eof {
                    let mut buf = [0; 1024];
                    match pipe.read(&mut buf) {
                        Ok(0) => eof = true,
                        Ok(n) => {
                            if data.len() + n > 8192 {
                                return Err(io::Error::other("management output exceeds 8 KiB"));
                            }
                            data.extend_from_slice(&buf[..n]);
                            continue;
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ) => {}
                        Err(e) => return Err(e),
                    }
                }
                status = child.poll_status()?;
                if eof && status.is_some() {
                    break;
                }
                wire::poll(
                    &mut [
                        wire::fd(if eof { -1 } else { fd }, libc::POLLIN),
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
            let status = status.expect("management child completed");
            if !status.success() {
                return Err(io::Error::other(format!(
                    "management command exited: {status}"
                )));
            }
            Ok(data)
        })();
        if result.is_err() {
            let _ = child.force_kill();
            if child.wait().is_err() {
                return Err(io::Error::other(process_guard::LaunchCleanupUnconfirmed));
            }
        }
        // GuardChild's synchronous Drop joins even if the protocol was lost.
        drop(child);
        result
    }
    #[cfg(not(target_os = "linux"))]
    pub(super) fn pty(&self) -> std::io::Result<portable_pty::CommandBuilder> {
        self.check_nul()?;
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
    #[cfg(not(target_os = "linux"))]
    pub(super) fn raw(&mut self) -> std::io::Result<Command> {
        self.check_nul()?;
        let mut command = Command::new(self.command.get_program());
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
        if let Some(cwd) = self.command.get_current_dir() {
            command.current_dir(cwd);
        }
        let [input, output, error] = self
            .stdio
            .each_mut()
            .map(|fd| fd.take().unwrap_or_else(Stdio::inherit));
        command.stdin(input).stdout(output).stderr(error);
        Ok(command)
    }
}

fn has_nul(value: &OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt;
    value.as_bytes().contains(&0)
}
