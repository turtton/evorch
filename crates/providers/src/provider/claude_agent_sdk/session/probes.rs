//! The host's side of the bridge's self-check on macOS (ADR 0053 D3).
//!
//! Seatbelt gives the child no private loopback, so what the check probes is this launch's own:
//! a canary port on `127.0.0.1` and a Unix socket outside the boundary, on both of which the host
//! listens for the check alone. The profile must refuse both, so a connection that reaches either
//! listener means the boundary did not hold, whatever the bridge reported. The relay's loopback
//! port and the bundle's `security` stand-in complete the `boundary` frame.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::net::{TcpListener, UnixListener};

use super::super::protocol::{BoundaryFrame, PROTOCOL_VERSION};

/// The two listeners of one launch's check. Dropping it closes both and removes the socket.
pub(super) struct BoundaryProbes {
    canary_port: u16,
    unix_probe: PathBuf,
    /// Connections either listener accepted.
    reached: Arc<AtomicU64>,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

impl BoundaryProbes {
    /// Binds the canary on a fresh loopback port and the Unix probe at `unix_probe`, in a private
    /// directory that the boundary does not open. Must run inside a Tokio runtime.
    ///
    /// # Errors
    /// Either listener cannot be bound.
    pub(super) fn bind(unix_probe: &Path) -> io::Result<Self> {
        let canary = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        canary.set_nonblocking(true)?;
        let canary = TcpListener::from_std(canary)?;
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
        let reached = Arc::new(AtomicU64::new(0));
        let count = |reached: &Arc<AtomicU64>| {
            let reached = Arc::clone(reached);
            move || {
                reached.fetch_add(1, Ordering::Relaxed);
            }
        };
        let (on_canary, on_unix) = (count(&reached), count(&reached));
        let tasks = [
            tokio::spawn(async move {
                while canary.accept().await.is_ok() {
                    on_canary();
                }
            }),
            tokio::spawn(async move {
                while unix.accept().await.is_ok() {
                    on_unix();
                }
            }),
        ];
        Ok(Self {
            canary_port,
            unix_probe,
            reached,
            tasks,
        })
    }

    /// The `boundary` frame of a launch whose relay listens on `proxy_port` and whose bundle's
    /// stand-in is `standin`.
    pub(super) fn frame(&self, proxy_port: u16, standin: &Path) -> BoundaryFrame {
        BoundaryFrame {
            protocol: PROTOCOL_VERSION,
            proxy_port,
            canary_port: self.canary_port,
            unix_probe: self.unix_probe.to_string_lossy().into_owned(),
            standin: standin.to_string_lossy().into_owned(),
        }
    }

    /// How many connections reached a probe. Anything but zero refuses the launch.
    pub(super) fn reached(&self) -> u64 {
        self.reached.load(Ordering::Relaxed)
    }
}

impl Drop for BoundaryProbes {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        let _ = std::fs::remove_file(&self.unix_probe);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: the probes of a launch
    // When: the frame is built and a local process connects to each probe
    // Then: the frame names the canary port, the socket and the stand-in with the current
    //       protocol, every connection is counted, and the drop removes the socket
    #[tokio::test]
    async fn every_connection_to_a_probe_is_counted_and_the_frame_names_them() {
        let dir = tempfile::tempdir().unwrap();
        let probes = BoundaryProbes::bind(&dir.path().join("p.sock")).unwrap();
        let frame = probes.frame(40001, Path::new("/bundle/standin/security"));
        assert_eq!(frame.protocol, PROTOCOL_VERSION);
        assert_eq!(frame.proxy_port, 40001);
        assert_ne!(frame.canary_port, 0);
        assert_eq!(
            frame.unix_probe,
            dir.path().join("p.sock").to_string_lossy()
        );
        assert_eq!(frame.standin, "/bundle/standin/security");
        assert_eq!(probes.reached(), 0);

        let _tcp = tokio::net::TcpStream::connect(("127.0.0.1", frame.canary_port))
            .await
            .unwrap();
        let _unix = tokio::net::UnixStream::connect(&frame.unix_probe)
            .await
            .unwrap();
        // The accept tasks run on this test's runtime: yielding lets them count the connections.
        for _ in 0..10_000 {
            if probes.reached() == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(probes.reached(), 2);

        drop(probes);
        assert!(!dir.path().join("p.sock").exists());
    }
}
