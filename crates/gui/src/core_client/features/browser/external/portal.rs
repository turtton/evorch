//! What the worker does with a verified page or image: a private file, the checked descriptor
//! of it, and the portal call that hands the descriptor to the system.
use std::{
    fs::File,
    future::Future,
    io::{self, Write},
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    pin::Pin,
    time::Duration,
};

use rustix::fs::{FileType, Mode, OFlags, fcntl_getfl, fcntl_setfl, fstat, open};

use super::Portal;

/// How long the system has to answer the call (libdbus's own default). It only bounds the wait
/// for the acceptance; nothing that happens after it is followed.
const REPLY_TIMEOUT: Duration = Duration::from_secs(25);

const DESTINATION: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const INTERFACE: &str = "org.freedesktop.portal.OpenURI";

/// Writes `bytes` to a new private file in `dir`, named with `suffix` (the extension the
/// system picks the program by), and returns a read-only descriptor of it that was checked to
/// be that file.
pub(super) fn prepare(dir: &Path, bytes: &[u8], suffix: &str) -> io::Result<OwnedFd> {
    let (written, path) = write_page(dir, bytes, suffix)?;
    reopen_verified(&written, &path)
}

/// A new file (made exclusively, readable and writable by the owner alone) holding `bytes`. It
/// is kept: the program that opens it may read it later.
pub(super) fn write_page(dir: &Path, bytes: &[u8], suffix: &str) -> io::Result<(File, PathBuf)> {
    let mut file = tempfile::Builder::new()
        .prefix("evorch-")
        .suffix(suffix)
        .tempfile_in(dir)?;
    file.write_all(bytes)?;
    file.flush()?;
    file.keep().map_err(|error| error.error)
}

/// The file at `path` opened again for reading only, if it is still the file `written` and a
/// regular one. A path that was replaced meanwhile (another file, a link, a pipe) is refused,
/// and opening never waits on it.
pub(super) fn reopen_verified(written: &File, path: &Path) -> io::Result<OwnedFd> {
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let opened = fstat(&fd)?;
    if FileType::from_raw_mode(opened.st_mode) != FileType::RegularFile {
        return Err(io::Error::other("the temporary file was replaced"));
    }
    let original = fstat(written)?;
    if (opened.st_dev, opened.st_ino) != (original.st_dev, original.st_ino) {
        return Err(io::Error::other("the temporary file was replaced"));
    }
    // NONBLOCK only kept the open from waiting; the system reads the file as any other.
    fcntl_setfl(&fd, fcntl_getfl(&fd)? - OFlags::NONBLOCK)?;
    Ok(fd)
}

/// The desktop portal, on a session bus connection of its own that this keeps for as long as it
/// lives: a portal may treat the caller's disconnect as the end of what it was asked.
struct Session {
    connection: Option<ashpd::zbus::Connection>,
}

pub(super) fn system() -> Box<dyn Portal> {
    Box::new(Session { connection: None })
}

impl Session {
    async fn connect() -> ashpd::zbus::Result<ashpd::zbus::Connection> {
        ashpd::zbus::connection::Builder::session()?
            .method_timeout(REPLY_TIMEOUT)
            .build()
            .await
    }

    async fn ask(&mut self, file: OwnedFd) -> Result<(), String> {
        let connection = match &self.connection {
            Some(connection) => connection.clone(),
            None => {
                let connection = Self::connect()
                    .await
                    .map_err(|error| format!("no session bus ({error})"))?;
                self.connection = Some(connection.clone());
                connection
            }
        };
        let options = std::collections::HashMap::<&str, ashpd::zvariant::Value<'_>>::new();
        let result = connection
            .call_method(
                Some(DESTINATION),
                PATH,
                Some(INTERFACE),
                "OpenFile",
                &("", ashpd::zvariant::Fd::from(&file), options),
            )
            .await;
        match result {
            Ok(_) => Ok(()),
            Err(error) => {
                // A refusal is the portal's answer on a connection that works; anything else may
                // have broken it, and the next request makes another.
                if !matches!(error, ashpd::zbus::Error::MethodError(..)) {
                    self.connection = None;
                }
                Err(error.to_string())
            }
        }
    }
}

impl Portal for Session {
    fn open_file(
        &mut self,
        file: OwnedFd,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + '_>> {
        Box::pin(self.ask(file))
    }
}
