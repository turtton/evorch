//! The two ends of the report a new window makes to the window it replaces.
//!
//! The old window starts the new one with the write end of a pipe (`--update-handoff-fd`) and
//! the pid of the core it started (`--expect-core-pid`). The new window connects to the core
//! only (it starts none) and, once its connection is usable, the connection's peer is that
//! core and its own window has been drawn, writes the pid and a newline and closes the pipe.
//! In any other case it writes nothing and exits with a code that says why; the old window
//! reads end-of-file and keeps itself open.
use super::hold::GuiChild;
use core_launcher::successor::EnvPolicy;
use std::{
    fs::File,
    io::{self, BufRead, BufReader, Write},
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::sync::oneshot;

/// How long the new window may take to report before it gives up.
pub const REPORT_WITHIN: Duration = Duration::from_secs(120);

/// Exit codes of a new window that did not report (any other code is a plain failure).
pub const EXIT_INCOMPATIBLE: i32 = 3;
pub const EXIT_TIMED_OUT: i32 = 4;
pub const EXIT_OTHER_CORE: i32 = 5;

/// What the old window is told of the new one.
#[derive(Debug, PartialEq, Eq)]
pub enum Report {
    Pid(u32),
    /// The pipe ended without a pid.
    Ended,
}

/// Start the new window. The returned receiver yields what it reports (or that it ended).
pub fn spawn_gui(
    gui: &Path,
    config_dir: &Path,
    core_pid: u32,
    env: &EnvPolicy,
) -> io::Result<(GuiChild, oneshot::Receiver<Report>)> {
    let (read, write) = std::io::pipe()?;
    let (read, write) = (OwnedFd::from(read), OwnedFd::from(write));
    let fd = write.as_raw_fd();
    let mut command = Command::new(gui);
    command
        .arg("--config-dir")
        .arg(config_dir)
        .arg("--update-handoff-fd")
        .arg(fd.to_string())
        .arg("--expect-core-pid")
        .arg(core_pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    env.apply(&mut command);
    // SAFETY: the closure only calls async-signal-safe functions (setsid, fcntl) and touches
    // no memory that another thread of this process could hold locked.
    unsafe {
        command.pre_exec(move || {
            rustix::process::setsid().map_err(io::Error::from)?;
            // Only the write end is passed on; the guard's descriptor stays close-on-exec.
            rustix::io::fcntl_setfd(BorrowedFd::borrow_raw(fd), rustix::io::FdFlags::empty())
                .map_err(io::Error::from)?;
            Ok(())
        });
    }
    let child = command.spawn()?;
    drop(write);
    let (tx, rx) = oneshot::channel();
    // A blocking read on a thread: the pipe is the only thing that can say, and it says it by
    // a line or by closing. It ends with the new window's process at the latest.
    std::thread::spawn(move || {
        let mut line = String::new();
        let read = BufReader::new(File::from(read)).read_line(&mut line);
        let report = match (read, line.trim().parse::<u32>()) {
            (Ok(n), Ok(pid)) if n > 0 => Report::Pid(pid),
            _ => Report::Ended,
        };
        let _ = tx.send(report);
    });
    Ok((GuiChild::new(child), rx))
}

/// What the new window knows about the report it owes.
pub struct Expect {
    pid: u32,
    pipe: Option<File>,
    /// The first session is usable; the peer the kernel named for the connection.
    session: Option<Option<u32>>,
    window_drawn: bool,
    incompatible: bool,
}

/// What the new window does next.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Wait,
    /// Report and go on as an ordinary window.
    Report,
    Exit(i32),
}

impl Expect {
    /// Take over `fd`, which must be a pipe at 3 or above; it is made close-on-exec.
    pub fn from_fd(fd: i32, pid: u32) -> io::Result<Self> {
        let invalid = |reason: &str| io::Error::new(io::ErrorKind::InvalidInput, reason.to_owned());
        if fd < 3 {
            return Err(invalid("the handoff descriptor must be 3 or above"));
        }
        // SAFETY: only borrowed here, to look at it: an invalid number fails `fstat` and is never
        // turned into an owner. The descriptor was passed to this process for this purpose.
        let stat = rustix::fs::fstat(unsafe { BorrowedFd::borrow_raw(fd) })?;
        if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::Fifo {
            return Err(invalid("the handoff descriptor is not a pipe"));
        }
        // SAFETY: it is open and a pipe, and nothing else in this process owns it.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        rustix::io::fcntl_setfd(&owned, rustix::io::FdFlags::CLOEXEC)?;
        Ok(Self::new(File::from(owned), pid))
    }

    pub fn new(pipe: File, pid: u32) -> Self {
        Self {
            pid,
            pipe: Some(pipe),
            session: None,
            window_drawn: false,
            incompatible: false,
        }
    }

    pub fn session_usable(&mut self, peer: Option<u32>) {
        self.session.get_or_insert(peer);
    }

    /// The first frame was drawn: `true` when that is news.
    pub fn window_drawn(&mut self) -> bool {
        !std::mem::replace(&mut self.window_drawn, true)
    }

    pub fn incompatible(&mut self) {
        self.incompatible = true;
    }

    pub fn decide(&self) -> Decision {
        if self.incompatible {
            return Decision::Exit(EXIT_INCOMPATIBLE);
        }
        match self.session {
            Some(peer) if peer != Some(self.pid) => Decision::Exit(EXIT_OTHER_CORE),
            Some(_) if self.window_drawn => Decision::Report,
            _ => Decision::Wait,
        }
    }

    /// Write the report and close the pipe. A failure means the old window is gone, which is
    /// no reason not to carry on.
    pub fn report(&mut self) {
        if let Some(mut pipe) = self.pipe.take()
            && let Err(error) = writeln!(pipe, "{}", self.pid)
        {
            tracing::info!(%error, "the update report could not be written; going on");
        }
    }
}

/// Drive the report of a window an update started: wait for what it needs, then report and
/// go on as an ordinary window, or exit without a report. Runs until one of those happens.
pub async fn drive(shared: std::sync::Arc<std::sync::Mutex<crate::core_client::Shared>>) {
    let changed = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .changed
        .clone();
    let deadline = tokio::time::sleep(REPORT_WITHIN);
    tokio::pin!(deadline);
    loop {
        let notified = changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let mut state = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(expect) = state.update.handoff.as_mut() else {
                return;
            };
            match expect.decide() {
                Decision::Wait => {}
                Decision::Report => {
                    expect.report();
                    state.update.handoff = None;
                    // A reconnect after this may start a core like any other window.
                    drop(state);
                    changed.notify_waiters();
                    return;
                }
                Decision::Exit(code) => {
                    tracing::error!(code, "the update's new window cannot take over; exiting");
                    std::process::exit(code);
                }
            }
        }
        tokio::select! {
            () = &mut notified => {}
            () = &mut deadline => {
                tracing::error!("the update's new window was not ready in time; exiting");
                std::process::exit(EXIT_TIMED_OUT);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn pipe() -> (File, File) {
        let (read, write) = rustix::pipe::pipe().unwrap();
        (File::from(read), File::from(write))
    }

    #[test]
    fn it_reports_only_for_the_expected_core_and_only_once_the_window_is_drawn() {
        let (mut read, write) = pipe();
        let mut expect = Expect::new(write, 77);
        assert_eq!(expect.decide(), Decision::Wait);
        expect.session_usable(Some(77));
        assert_eq!(
            expect.decide(),
            Decision::Wait,
            "the window is not drawn yet"
        );
        expect.window_drawn();
        assert_eq!(expect.decide(), Decision::Report);
        expect.report();
        let mut text = String::new();
        read.read_to_string(&mut text).unwrap();
        assert_eq!(text, "77\n");
    }

    #[test]
    fn another_core_or_an_incompatible_one_is_never_reported() {
        let (_read, write) = pipe();
        let mut other = Expect::new(write, 77);
        other.window_drawn();
        other.session_usable(Some(78));
        assert_eq!(other.decide(), Decision::Exit(EXIT_OTHER_CORE));
        let (_read, write) = pipe();
        let mut unknown = Expect::new(write, 77);
        unknown.window_drawn();
        unknown.session_usable(None);
        assert_eq!(unknown.decide(), Decision::Exit(EXIT_OTHER_CORE));
        let (_read, write) = pipe();
        let mut incompatible = Expect::new(write, 77);
        incompatible.incompatible();
        assert_eq!(incompatible.decide(), Decision::Exit(EXIT_INCOMPATIBLE));
    }

    #[test]
    fn the_descriptor_must_be_a_pipe_of_three_or_above() {
        assert!(Expect::from_fd(1, 1).is_err());
        assert!(
            Expect::from_fd(1_000_000, 1).is_err(),
            "a descriptor that is not open is refused, not owned"
        );
        let file = File::open("/dev/null").unwrap();
        let regular = rustix::io::dup(&file).unwrap();
        assert!(Expect::from_fd(std::os::fd::IntoRawFd::into_raw_fd(regular), 1).is_err());
        let (read, write) = rustix::pipe::pipe().unwrap();
        let _keep = read;
        let fd = std::os::fd::IntoRawFd::into_raw_fd(write);
        assert!(Expect::from_fd(fd, 1).is_ok());
    }
}
