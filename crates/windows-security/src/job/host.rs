//! Trusted host actions. Neither uses PATH lookup or a command interpreter.
//! Keep each action's environment, arguments and stdin policy separate.
mod issue;
use super::{
    JobSession, Pipes, Retired, kill_on_close,
    suspended::{Authority, Launch, Streams, Suspended},
};
use crate::{
    denied, executable::system_directory, installation::pin_executable, startup::command_line,
};
pub use issue::IssueCommand;
use std::{ffi::OsStr, fs::File, io, os::windows::ffi::OsStrExt, path::PathBuf, time::Duration};

pub struct Host {
    piped: bool,
    job: JobSession,
    executable: PathBuf,
    line: Option<Vec<u16>>,
    env: Vec<u16>,
    _image: File,
    _parents: Vec<File>,
}

impl Host {
    /// argv[0] and every argument must come from trusted local settings.
    pub fn restart(argv: &[String]) -> io::Result<Self> {
        let (program, args) = argv.split_first().ok_or_else(denied)?;
        let executable = PathBuf::from(program);
        let system = system_directory()?;
        let root = system.parent().ok_or_else(denied)?;
        let mut env = vec![];
        for (name, value) in [
            ("PATH=", system.as_path()),
            ("SystemRoot=", root),
            ("windir=", root),
        ] {
            env.extend(name.encode_utf16());
            env.extend(value.as_os_str().encode_wide());
            env.push(0);
        }
        env.push(0);
        Self::prepare(executable, args, env, false)
    }
    fn prepare(
        executable: PathBuf,
        args: &[String],
        env: Vec<u16>,
        piped: bool,
    ) -> io::Result<Self> {
        let line = command_line(executable.as_os_str(), args.iter().map(OsStr::new))?;
        let (image, parents) = pin_executable(&executable)?;
        Ok(Self {
            piped,
            job: JobSession::default(),
            executable,
            line: Some(line),
            env,
            _image: image,
            _parents: parents,
        })
    }
    pub fn start(&mut self) -> io::Result<Pipes> {
        let launch = Launch {
            executable: &self.executable,
            cwd: self.executable.parent().ok_or_else(denied)?,
            line: self.line.take().ok_or_else(denied)?,
            env: std::mem::take(&mut self.env),
            authority: Authority::TrustedHost,
        };
        let piped = self.piped;
        self.job.start(
            |input, output, error| {
                let streams = if piped {
                    Streams::redirected(input, output, error)?
                } else {
                    Streams::redirected(&File::open(r"\\.\NUL")?, output, error)?
                };
                Suspended::spawn(launch, streams, kill_on_close()?)
            },
            Suspended::verify_job,
        )
    }
    pub fn resume(&mut self) -> io::Result<()> {
        self.job.resume()
    }
    pub fn wait(&self, timeout: Duration) -> io::Result<u32> {
        self.job.wait(timeout)
    }
    pub fn retire(mut self) -> io::Result<Retired> {
        self.job.finish()?;
        Ok(Retired { cleanup: Ok(()) })
    }
}
