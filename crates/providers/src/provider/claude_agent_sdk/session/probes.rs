//! The host's side of the bridge's self-check on macOS (ADR 0053 D3).
//!
//! Seatbelt gives the child no private loopback, so what the check probes is this launch's own:
//! a canary port on `127.0.0.1` and a Unix socket outside the boundary, on both of which the host
//! listens for the check alone. The profile must refuse both, so a connection that reaches either
//! listener means the boundary did not hold, whatever the bridge reported. The relay's loopback
//! port and the bundle's `security` stand-in complete the `boundary` frame.
//!
//! The listeners accept nothing while the check runs: a connection that reaches one waits in its
//! queue. When `hello` arrives the host takes everything queued, counting each connection, and
//! closes both listeners, so the window is exactly the check: nothing that reached a probe before
//! `hello` can be missed for not having been accepted yet, and nothing after it is listened for.
//! A listener that cannot be read refuses the launch as well: its queue is then unknown.

use std::{
    io,
    net::TcpListener,
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
};

use super::super::protocol::{BoundaryFrame, PROTOCOL_VERSION};

/// The two listeners of one launch's check. Closing or dropping them removes the socket.
pub struct BoundaryProbes {
    canary_port: u16,
    unix_probe: PathBuf,
    canary: TcpListener,
    unix: UnixListener,
}

/// Why the probes refuse the launch.
#[derive(Debug, thiserror::Error)]
pub enum ProbeFinding {
    #[error("{0} connection(s) reached a probe of the macOS boundary: the boundary did not hold")]
    Reached(u64),
    #[error("a probe of the macOS boundary could not be read, so what reached it is unknown")]
    Unreadable(#[source] std::io::Error),
}

impl BoundaryProbes {
    /// Binds the canary on a fresh loopback port and the Unix probe at `unix_probe`, in a private
    /// directory that the boundary does not open.
    ///
    /// # Errors
    /// Either listener cannot be bound.
    pub fn bind(unix_probe: &Path) -> io::Result<Self> {
        let canary = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        canary.set_nonblocking(true)?;
        let canary_port = canary.local_addr()?.port();
        let unix_probe = unix_probe.to_path_buf();
        let unix = UnixListener::bind(&unix_probe).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "the boundary probe socket {} cannot be bound: {error}",
                    unix_probe.display()
                ),
            )
        })?;
        let probes = Self {
            canary_port,
            unix_probe,
            canary,
            unix,
        };
        probes.unix.set_nonblocking(true)?;
        Ok(probes)
    }

    /// The `boundary` frame of a launch whose relay listens on `proxy_port` and whose bundle's
    /// stand-in is `standin`.
    pub fn frame(&self, proxy_port: u16, standin: &Path) -> BoundaryFrame {
        BoundaryFrame {
            protocol: PROTOCOL_VERSION,
            proxy_port,
            canary_port: self.canary_port,
            unix_probe: self.unix_probe.to_string_lossy().into_owned(),
            standin: standin.to_string_lossy().into_owned(),
        }
    }

    /// Ends the window: takes every connection queued on either probe, closes both and removes
    /// the socket. `Ok` only when nothing reached a probe and both could be read.
    ///
    /// # Errors
    /// [`ProbeFinding`].
    pub fn close(self) -> Result<(), ProbeFinding> {
        let canary = drain(|| self.canary.accept().map(drop));
        let unix = drain(|| self.unix.accept().map(drop));
        match (canary, unix) {
            (Ok(0), Ok(0)) => Ok(()),
            (Ok(canary), Ok(unix)) => Err(ProbeFinding::Reached(canary + unix)),
            (Err(error), _) | (_, Err(error)) => Err(ProbeFinding::Unreadable(error)),
        }
    }
}

/// Accepts until the queue is empty, counting each connection. A connection aborted while it
/// was queued still reached the listener, so it counts.
fn drain(mut accept: impl FnMut() -> io::Result<()>) -> io::Result<u64> {
    let mut reached = 0;
    loop {
        match accept() {
            Ok(()) => reached += 1,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(reached),
            Err(error) if error.kind() == io::ErrorKind::ConnectionAborted => reached += 1,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

impl Drop for BoundaryProbes {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.unix_probe);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: the probes of a launch
    // When: the frame is built and nothing connects before the window closes
    // Then: the frame names the canary port, the socket and the stand-in with the current
    //       protocol, the close finds nothing, and the socket is gone and the port refuses after it
    #[test]
    fn probes_that_nothing_reached_close_clean_and_stop_listening() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("p.sock");
        let probes = BoundaryProbes::bind(&socket).unwrap();
        let frame = probes.frame(40001, Path::new("/bundle/standin/security"));
        assert_eq!(frame.protocol, PROTOCOL_VERSION);
        assert_eq!(frame.proxy_port, 40001);
        assert_ne!(frame.canary_port, 0);
        assert_eq!(frame.unix_probe, socket.to_string_lossy());
        assert_eq!(frame.standin, "/bundle/standin/security");

        let closed = probes.close();

        assert!(matches!(closed, Ok(())), "{closed:?}");
        assert!(!socket.exists());
        assert!(std::net::TcpStream::connect(("127.0.0.1", frame.canary_port)).is_err());
    }

    // Given: the probes of a launch, and connections to both that nobody has accepted yet
    // When: the window closes
    // Then: every queued connection is counted and the launch is refused
    #[test]
    fn connections_still_queued_when_the_window_closes_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("p.sock");
        let probes = BoundaryProbes::bind(&socket).unwrap();
        let frame = probes.frame(40001, Path::new("/standin"));
        let _tcp = std::net::TcpStream::connect(("127.0.0.1", frame.canary_port)).unwrap();
        let _second = std::net::TcpStream::connect(("127.0.0.1", frame.canary_port)).unwrap();
        let _unix = std::os::unix::net::UnixStream::connect(&socket).unwrap();

        let finding = probes.close();

        assert!(
            matches!(finding, Err(ProbeFinding::Reached(3))),
            "{finding:?}"
        );
        assert!(!socket.exists());
    }

    // Given: a probe queue that yields a connection, an aborted one and then nothing, and one
    //        that fails to be read
    // When: each is drained
    // Then: both connections count, and the failure is an error, never an empty queue
    #[test]
    fn an_aborted_connection_counts_and_an_unreadable_queue_is_an_error() {
        let mut script = vec![
            Err(io::Error::from(io::ErrorKind::WouldBlock)),
            Err(io::Error::from(io::ErrorKind::ConnectionAborted)),
            Ok(()),
        ];
        let mut broken = vec![Err(io::Error::other("broken")), Ok(())];

        let counted = drain(|| script.pop().unwrap());
        let failed = drain(|| broken.pop().unwrap());

        assert_eq!(counted.unwrap(), 2);
        assert!(failed.is_err());
    }
}
