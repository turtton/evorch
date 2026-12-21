//! Trusted Git for *preparing* a private replay, before dispatch. No Git
//! process ever opens the source checkout or a replayed workspace here.
use super::{ENV, GitError, ISOLATED_CONFIG_ENV, OPTIONS, finish};
use sandbox::owned::{OwnedCommand, OwnedSession};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
    process::{Output, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};
use windows_security::{
    installation::{Directory, MachineGit},
    relative,
};

const TEXT_LIMIT: u64 = 16 << 20;
const ERROR_LIMIT: u64 = 64 << 10;

pub(crate) struct Git {
    machine: MachineGit,
    pub(crate) deadline: Instant,
}

impl Git {
    pub(crate) fn new(deadline: Instant) -> io::Result<Self> {
        Ok(Self {
            machine: MachineGit::pin()?,
            deadline,
        })
    }

    pub(crate) fn check(&self) -> io::Result<()> {
        if Instant::now() >= self.deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    // Start the loader in the pinned installation. -C is processed by the
    // builtin only after startup. No repository controls PATH or HOME.
    fn command(&self, cwd: &Directory, args: &[&str]) -> io::Result<OwnedCommand> {
        self.check()?;
        let image = self.machine.path();
        let system = windows_security::system_directory()?;
        let mut git = OwnedCommand::new(image);
        git.stdin(Stdio::null());
        git.env_clear()
            .env(
                "SystemRoot",
                system.parent().ok_or(io::ErrorKind::InvalidData)?,
            )
            .env("PATH", system)
            .envs(ENV)
            .envs(ISOLATED_CONFIG_ENV)
            .env(
                "GIT_CEILING_DIRECTORIES",
                cwd.dos_path()?.parent().ok_or(io::ErrorKind::InvalidData)?,
            )
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_ALLOC_LIMIT", "134217728")
            .current_dir(image.parent().ok_or(io::ErrorKind::InvalidData)?)
            .args(["--no-pager", "--no-replace-objects"])
            .args(OPTIONS)
            .args([
                "-c",
                "core.protectNTFS=true",
                "-c",
                "core.attributesFile=/dev/null",
                "-c",
                "core.longpaths=true",
                "-c",
                "core.autocrlf=false",
                "-c",
                "core.symlinks=false",
                "-c",
                "pack.threads=1",
                "-c",
                "pack.windowMemory=64m",
                "-c",
                "core.deltaBaseCacheLimit=32m",
                "-c",
                "gc.auto=0",
                "-c",
                "maintenance.auto=false",
            ])
            .arg("-C")
            .arg(cwd.dos_path()?)
            .args(args);
        if args.first() == Some(&"init") {
            git.arg("--template=");
        }
        Ok(git)
    }

    pub(crate) fn run(&self, dir: &Path, args: &[&str]) -> Result<Vec<u8>, GitError> {
        self.input(dir, args, &[], None)
    }

    pub(crate) fn input(
        &self,
        dir: &Path,
        args: &[&str],
        bytes: &[u8],
        index: Option<&Path>,
    ) -> Result<Vec<u8>, GitError> {
        let result = (|| {
            let pin = Directory::pin(dir)?;
            let mut command = self.command(&pin, args)?;
            if let Some(index) = index {
                command.env("GIT_INDEX_FILE", index);
            }
            let mut stdout = Vec::new();
            let mut output = run_until(command, bytes, &mut stdout, TEXT_LIMIT, self.deadline)?;
            output.stdout = stdout;
            Ok(output)
        })();
        finish(args, result)
    }

    pub(crate) fn export(
        &self,
        dir: &Path,
        head: &str,
        pack: &mut File,
        limit: u64,
    ) -> Result<(), GitError> {
        let args = [
            "pack-objects",
            "--revs",
            "--stdout",
            "--no-reuse-delta",
            "--no-reuse-object",
            "--no-use-bitmap-index",
        ];
        let result = (|| {
            let pin = Directory::pin(dir)?;
            let command = self.command(&pin, &args)?;
            run_until(
                command,
                format!("{head}\n").as_bytes(),
                pack,
                limit,
                self.deadline,
            )
        })();
        finish(&args, result).map(drop)
    }

    pub(crate) fn import(&self, dir: &Path, pack: File) -> Result<(), GitError> {
        let args = ["index-pack", "--stdin", "--strict"];
        let result = (|| {
            let pin = Directory::pin(dir)?;
            let mut command = self.command(&pin, &args)?;
            command.stdin(pack);
            run_until(command, &[], io::sink(), ERROR_LIMIT, self.deadline)
        })();
        finish(&args, result).map(drop)
    }
}

// All streams are bounded and drained concurrently, including a binary
// patch on stdin and the private pack on stdout. Drop the session *inside*
// the scope on error, so it closes the Job before the pipe workers join.
fn run_until(
    mut command: OwnedCommand,
    input: &[u8],
    mut out: impl Write + Send,
    limit: u64,
    deadline: Instant,
) -> io::Result<Output> {
    if !input.is_empty() {
        command.stdin(Stdio::piped());
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut stderr = Vec::new();
    let status = std::thread::scope(|scope| {
        let mut child = OwnedSession::spawn(&mut command)?;
        let (send, done) = mpsc::channel();
        let mut count = 2;
        if !input.is_empty() {
            let mut pipe = child.take_stdin().ok_or(io::ErrorKind::BrokenPipe)?;
            let signed = send.clone();
            std::thread::Builder::new().spawn_scoped(scope, move || {
                let _ = signed.send(pipe.write_all(input));
            })?;
            count += 1;
        }
        let stdout = child.take_stdout().ok_or(io::ErrorKind::BrokenPipe)?;
        let errors = child.take_stderr().ok_or(io::ErrorKind::BrokenPipe)?;
        let target = &mut out;
        let messages = &mut stderr;
        let signed = send.clone();
        std::thread::Builder::new().spawn_scoped(scope, move || {
            let _ = signed.send(copy_bounded(stdout, target, limit));
        })?;
        std::thread::Builder::new().spawn_scoped(scope, move || {
            let _ = send.send(copy_bounded(errors, messages, ERROR_LIMIT));
        })?;
        for _ in 0..count {
            done.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| io::ErrorKind::TimedOut)??;
        }
        loop {
            if Instant::now() >= deadline {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    })?;
    Ok(Output {
        status,
        stdout: Vec::new(),
        stderr,
    })
}

fn copy_bounded(source: impl Read, target: &mut impl Write, limit: u64) -> io::Result<()> {
    if io::copy(&mut source.take(limit + 1), target)? > limit {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(())
}

/// Ignore project overrides and includes when selecting the replay author.
/// An absent or unreadable personal configuration uses the fixed identity.
pub(crate) fn user_config(_: &Path, key: &str) -> Option<String> {
    let home = Directory::pin(Path::new(&std::env::var_os("USERPROFILE")?)).ok()?;
    let config = relative::open_source(home.handle(), Path::new(".gitconfig")).ok()?;
    let mut input = Vec::new();
    copy_bounded(config, &mut input, 1 << 20).ok()?;
    let git = Git::new(Instant::now() + Duration::from_secs(5)).ok()?;
    let data = git
        .input(
            git.machine.path().parent()?,
            &["config", "--file", "-", "--no-includes", "--get", key],
            &input,
            None,
        )
        .ok()?;
    let value = String::from_utf8(data).ok()?.trim().to_owned();
    (!value.is_empty() && !value.contains(['\r', '\n', '\0'])).then_some(value)
}
