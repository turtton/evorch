//! Non-Linux PTY backend. No Linux guard guarantee is claimed here. On macOS a
//! PTY job starts through the launcher (ADR 0052, step 6), like every other
//! launch of the adapter. Windows uses ConPTY and other Unix targets use
//! portable-pty directly.
#[cfg(not(target_os = "macos"))]
use super::{OwnedGroup, OwnedPtyCommand};
#[cfg(not(target_os = "macos"))]
use crate::ledger::{Admission, ChildEntry, ChildKind};
#[cfg(all(unix, not(target_os = "macos")))]
use crate::process::ProcessGroup;
use std::io;
#[cfg(all(unix, not(target_os = "macos")))]
use std::os::unix::process::ExitStatusExt;
#[cfg(windows)]
use std::os::windows::process::ExitStatusExt;
#[cfg(not(target_os = "macos"))]
use std::process::ExitStatus;

#[cfg(windows)]
#[path = "conpty.rs"]
mod conpty;
#[cfg(windows)]
use conpty::{Child, Master};
#[cfg(all(unix, not(target_os = "macos")))]
type Child = Box<dyn portable_pty::Child + Send + Sync>;
#[cfg(unix)]
type Master = Box<dyn portable_pty::MasterPty + Send>;

pub struct OwnedPtyMaster(Master);
impl OwnedPtyMaster {
    #[cfg(windows)]
    pub(crate) fn from_terminal(master: Master) -> Self {
        Self(master)
    }

    pub fn try_clone_reader(&self) -> io::Result<Box<dyn io::Read + Send>> {
        self.0.try_clone_reader().map_err(io::Error::other)
    }
    pub fn take_writer(&self) -> io::Result<Box<dyn io::Write + Send>> {
        self.0.take_writer().map_err(io::Error::other)
    }
    pub fn resize(&self, size: portable_pty::PtySize) -> io::Result<()> {
        #[cfg(windows)]
        return self.0.resize(size.cols, size.rows);
        #[cfg(unix)]
        self.0.resize(size).map_err(io::Error::other)
    }
}
#[cfg(target_os = "macos")]
pub use launched::OwnedPtyChild;

/// A PTY job started through the macOS launcher. The launcher leads the new
/// session with the terminal as its controlling terminal, and its pipe-session
/// owner ([`crate::session::StdioSession`]) carries the handshake, the
/// forwarded status, the ledger entry and the stop of the group.
#[cfg(target_os = "macos")]
mod launched {
    use super::OwnedPtyMaster;
    use crate::owned::{OwnedGroup, OwnedPtyCommand};
    use crate::{
        ledger::{Admission, ChildKind},
        session::StdioSession,
    };
    use std::{io, os::unix::fs::OpenOptionsExt as _, process::ExitStatus};

    pub struct OwnedPtyChild {
        session: StdioSession,
        group: OwnedGroup,
    }

    impl OwnedPtyChild {
        pub fn spawn_in(
            admission: &Admission<'_>,
            kind: ChildKind,
            label: Option<&str>,
            command: &OwnedPtyCommand,
            size: portable_pty::PtySize,
        ) -> io::Result<(Self, OwnedPtyMaster)> {
            let pair = portable_pty::native_pty_system()
                .openpty(size)
                .map_err(io::Error::other)?;
            let device = pair
                .master
                .tty_name()
                .ok_or_else(|| io::Error::other("the pseudo-terminal has no device name"))?;
            // Opened again by name, as the launcher's standard streams; not as
            // this process's controlling terminal.
            let terminal = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOCTTY)
                .open(&device)?;
            let launch = crate::owned::launcher::prepare_pty(command.target(), &terminal)?;
            let session = StdioSession::spawn_command_in(admission, kind, label, launch)?;
            // Only the job holds the terminal now. The session keeps it as its
            // controlling terminal too (XNU holds the device for the session),
            // so the master reads end-of-file (EIO) once the job's processes
            // are gone and the launcher, which leads the session, is reaped.
            drop((terminal, pair.slave));
            let group = OwnedGroup(session.owned_group().clone());
            Ok((Self { session, group }, OwnedPtyMaster(pair.master)))
        }
        pub fn id(&self) -> Option<u32> {
            self.group.id()
        }
        pub fn group(&self) -> &OwnedGroup {
            &self.group
        }
        pub fn wait(&mut self) -> io::Result<ExitStatus> {
            self.session.wait_for_status()
        }
        pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            self.session.try_wait()
        }
        pub fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
            self.group.kill()?;
            self.wait()
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub struct OwnedPtyChild {
    child: Option<Child>,
    group: OwnedGroup,
    entry: Option<ChildEntry>,
    status: Option<ExitStatus>,
}
#[cfg(not(target_os = "macos"))]
impl OwnedPtyChild {
    pub fn spawn_in(
        admission: &Admission<'_>,
        kind: ChildKind,
        label: Option<&str>,
        command: &OwnedPtyCommand,
        size: portable_pty::PtySize,
    ) -> io::Result<(Self, OwnedPtyMaster)> {
        #[cfg(unix)]
        let (child, group, master) = {
            let pair = portable_pty::native_pty_system()
                .openpty(size)
                .map_err(io::Error::other)?;
            let (child, group) = ProcessGroup::spawn_pty(&*pair.slave, command.target().pty()?)?;
            (child, group, pair.master)
        };
        #[cfg(windows)]
        let (child, group, master) = conpty::spawn(command.target().pty()?, size)?;
        let mut owner = Self {
            child: Some(child),
            group: OwnedGroup(group),
            entry: None,
            status: None,
        };
        owner.entry = admission.register_pty_group(kind, label, &owner.group.0);
        Ok((owner, OwnedPtyMaster(master)))
    }
    pub fn id(&self) -> Option<u32> {
        self.group.id()
    }
    pub fn group(&self) -> &OwnedGroup {
        &self.group
    }
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        let pid = self
            .group
            .0
            .leader()
            .ok_or_else(|| io::Error::other("PTY leader unavailable without status"))?;
        crate::process::wait_for_exit(pid)?;
        let result = self
            .group
            .0
            .kill_and_reap(|| self.child.as_mut().expect("child").wait().map(Some))?
            .ok_or_else(|| io::Error::other("PTY not reaped"))?;
        if let Some(entry) = self.entry.take() {
            entry.reaped();
        }
        let status = status(result);
        self.status = Some(status);
        Ok(status)
    }
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self
            .group
            .0
            .leader()
            .map(crate::process::has_exited)
            .transpose()?
            .unwrap_or(true)
        {
            self.wait().map(Some)
        } else {
            Ok(None)
        }
    }
    pub fn kill_and_wait(&mut self) -> io::Result<ExitStatus> {
        self.group.kill()?;
        self.wait()
    }
}
#[cfg(not(target_os = "macos"))]
fn status(value: portable_pty::ExitStatus) -> ExitStatus {
    #[cfg(unix)]
    {
        ExitStatus::from_raw((value.exit_code() as i32) << 8)
    }
    #[cfg(windows)]
    {
        ExitStatus::from_raw(value.exit_code())
    }
}
#[cfg(not(target_os = "macos"))]
impl Drop for OwnedPtyChild {
    fn drop(&mut self) {
        if self.status.is_some() {
            return;
        }
        self.group.0.kill();
        if let Some(mut child) = self.child.take() {
            let group = self.group.0.clone();
            let entry = self.entry.take();
            let _ = std::thread::Builder::new()
                .name("pty-reaper".into())
                .spawn(move || {
                    if matches!(group.kill_and_reap(|| child.wait().map(Some)), Ok(Some(_)))
                        && let Some(entry) = entry
                    {
                        entry.reaped();
                    }
                });
        }
    }
}
