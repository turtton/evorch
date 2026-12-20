//! Explicitly configured, trusted host action. Never an isolation fallback.
//! There is no PATH lookup, command interpreter or inherited environment.
use super::{
    JobSession, Pipes, Retired, kill_on_close,
    suspended::{Authority, Launch, Streams, Suspended},
};
use crate::{
    denied, executable::system_directory, installation::pin_executable, startup::command_line,
};
use std::{ffi::OsStr, fs::File, io, os::windows::ffi::OsStrExt, path::PathBuf, time::Duration};

pub struct Resolver {
    job: JobSession,
    executable: PathBuf,
    line: Option<Vec<u16>>,
    env: Vec<u16>,
    _image: File,
    _parents: Vec<File>,
}

impl Resolver {
    /// argv[0] and every argument must come from trusted local settings.
    pub fn prepare(argv: &[String]) -> io::Result<Self> {
        let (program, args) = argv.split_first().ok_or_else(denied)?;
        let executable = PathBuf::from(program);
        let line = command_line(executable.as_os_str(), args.iter().map(OsStr::new))?;
        let (image, parents) = pin_executable(&executable)?;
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
        Ok(Self {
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
            authority: Authority::ConfiguredResolver,
        };
        let stdin = File::open(r"\\.\NUL")?;
        self.job.start(
            |_, output, error| {
                Suspended::spawn(
                    launch,
                    Streams::redirected(&stdin, output, error)?,
                    kill_on_close()?,
                )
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
