//! The single-use handoff ticket as a pipe (ADR 0054 D1, "Ticket"), replacing the Linux sealed
//! `memfd`. macOS has no file seals; a pipe whose write end the predecessor closed before the
//! exec cannot change afterwards, because `POSIX_SPAWN_CLOEXEC_DEFAULT` passes only the read end.
use super::cvt;
use std::{
    fs::File,
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::FileTypeExt,
    },
};

/// The largest ticket, as on Linux (`TICKET_LIMIT`). The default pipe buffer (16 KiB) holds it
/// without a reader.
pub const TICKET_LIMIT: usize = 8192;

fn refused(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn set_nonblocking(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: F_GETFL/F_SETFL only read and change the descriptor's status flags.
    let flags = cvt(unsafe { libc::fcntl(fd, libc::F_GETFL) })?;
    cvt(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) }).map(|_| ())
}

/// Writes `ticket` into a new pipe, closes the write end, and returns the read end with
/// `FD_CLOEXEC` set (the exec passes it explicitly). The write never blocks: a ticket that does
/// not fit in one write is refused.
///
/// # Errors
/// The ticket is longer than [`TICKET_LIMIT`], or the pipe could not be made or filled.
pub fn write(ticket: &[u8]) -> io::Result<OwnedFd> {
    if ticket.len() > TICKET_LIMIT {
        return Err(refused("the handoff ticket is too long"));
    }
    let mut fds = [-1; 2];
    // SAFETY: writes two descriptors into `fds`. macOS has no pipe2; FD_CLOEXEC is set right
    // after, and the exec closes every descriptor it does not name anyway.
    cvt(unsafe { libc::pipe(fds.as_mut_ptr()) })?;
    // SAFETY: both descriptors were just created and are owned here.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&read, &write] {
        // SAFETY: F_SETFD only changes the descriptor flag.
        cvt(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
    }
    set_nonblocking(write.as_raw_fd())?;
    // One write of the whole ticket: a short write refuses (ADR 0054, "Ticket"); only an
    // interrupted call is retried.
    let written = loop {
        // SAFETY: reads at most `ticket.len()` bytes of `ticket`.
        let n = unsafe { libc::write(write.as_raw_fd(), ticket.as_ptr().cast(), ticket.len()) };
        if n >= 0 {
            break n as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    if written != ticket.len() {
        return Err(refused("the handoff ticket was written only in part"));
    }
    drop(write);
    Ok(read)
}

/// Reads an inherited ticket without ever blocking: the descriptor must be a pipe, and the whole
/// ticket followed by end of file must be there at once. A pipe whose writer is still open
/// elsewhere (no end of file yet), an empty or partial ticket, and anything longer than
/// [`TICKET_LIMIT`] are refused, so a wrong descriptor cannot hold the successor (and the
/// lifetime lock) before its adoption deadline starts.
///
/// # Errors
/// The descriptor is not a pipe, the ticket is incomplete or too long, or the read failed.
pub fn read(ticket: OwnedFd) -> io::Result<Vec<u8>> {
    let mut file = File::from(ticket);
    if !file.metadata()?.file_type().is_fifo() {
        return Err(refused("the handoff ticket is not a pipe"));
    }
    set_nonblocking(file.as_raw_fd())?;
    let mut data = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                data.extend_from_slice(&chunk[..n]);
                if data.len() > TICKET_LIMIT {
                    return Err(refused("the handoff ticket is too long"));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Err(refused("the handoff ticket's writer is still open"));
            }
            Err(error) => return Err(error),
        }
    }
    if data.is_empty() {
        return Err(refused("the handoff ticket is empty"));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ticket_up_to_the_limit_round_trips_and_a_longer_one_is_refused() {
        let full = vec![b'x'; TICKET_LIMIT];
        assert_eq!(read(write(&full).unwrap()).unwrap(), full);
        assert!(write(&vec![b'x'; TICKET_LIMIT + 1]).is_err());
    }

    #[test]
    fn a_regular_file_an_open_writer_and_an_empty_pipe_are_refused() {
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, b"{}").unwrap();
        std::io::Seek::rewind(&mut file).unwrap();
        let error = read(OwnedFd::from(file)).unwrap_err();
        assert_eq!(error.to_string(), "the handoff ticket is not a pipe");

        let mut fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        assert_eq!(
            unsafe { libc::write(w.as_raw_fd(), b"partial".as_ptr().cast(), 7) },
            7
        );
        // The writer stays open: refused at once, without waiting for end of file.
        let error = read(r).unwrap_err();
        assert!(
            error.to_string().contains("writer is still open"),
            "{error}"
        );
        drop(w);

        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        drop(w);
        assert!(read(r).is_err());
    }
}
