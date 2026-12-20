//! `evorch-core connect-stdio`: the relay a federation peer runs through `kubectl exec`
//! (ADR 0050). It copies bytes between its own stdin/stdout and the socket of the core that
//! already runs for this config directory, so the frames the peer and the core exchange pass
//! untouched. It never starts a core, takes no lock, opens no database, and writes nothing but
//! those frames to stdout. The core decides what the connection may do from its own handshake.
use crate::instance::ConfigIdentity;
use std::{io, path::Path, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// A relay that has carried no byte in either direction for this long ends. This is a safety
/// valve for a peer that vanished without closing its end (a killed `kubectl`); a live
/// connection is ended by EOF, never by this limit, so it is far above any normal pause.
pub const IDLE_LIMIT: Duration = Duration::from_secs(600);

/// The exit status of a relay that found no core to relay to.
pub const EXIT_NO_CORE: u8 = 3;

#[derive(Debug)]
pub enum ConnectError {
    NoCore,
    Io(io::Error),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCore => {
                write!(
                    formatter,
                    "no evorch core is running for this configuration directory"
                )
            }
            Self::Io(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ConnectError {}

impl From<io::Error> for ConnectError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[cfg(unix)]
type Stream = std::os::unix::net::UnixStream;
#[cfg(windows)]
type Stream = tokio::net::windows::named_pipe::NamedPipeClient;

/// Connect to the running core of `config_dir`, or say there is none.
pub fn connect(config_dir: &Path) -> Result<Stream, ConnectError> {
    let identity = ConfigIdentity::new(config_dir)?;
    let socket = match identity.read_record()? {
        Some(record) => record.socket,
        None => identity.default_socket()?,
    };
    #[cfg(unix)]
    let connection = Stream::connect(&socket);
    #[cfg(windows)]
    let connection = core_instance::connect_pipe(&socket).map(|(client, _)| client);
    connection.map_err(|error| match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => ConnectError::NoCore,
        _ => ConnectError::Io(error),
    })
}

/// Relay stdin/stdout to the core until either side closes or the idle limit passes.
pub fn run(config_dir: &Path) -> Result<(), ConnectError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let stream = {
        let _guard = runtime.enter();
        connect(config_dir)?
    };
    let result = runtime.block_on(async {
        #[cfg(unix)]
        let (read, write) = {
            stream.set_nonblocking(true)?;
            tokio::net::UnixStream::from_std(stream)?.into_split()
        };
        #[cfg(windows)]
        let (read, write) = tokio::io::split(stream);
        relay(
            tokio::io::stdin(),
            tokio::io::stdout(),
            read,
            write,
            IDLE_LIMIT,
        )
        .await
    });
    // `tokio::io::stdin` reads on a blocking thread that nothing can cancel. Dropping the runtime
    // would wait for that read, so a relay whose core is gone would live as long as its peer keeps
    // stdin open. The process ends right after this returns; the read dies with it.
    runtime.shutdown_background();
    Ok(result?)
}

/// Run one write, giving up when it makes no progress for `idle`: a peer that stopped reading
/// must not keep a relay alive. `false` means it gave up.
async fn within(
    idle: Duration,
    write: impl std::future::Future<Output = io::Result<()>>,
) -> io::Result<bool> {
    match tokio::time::timeout(idle, write).await {
        Ok(done) => done.map(|()| true),
        Err(_) => Ok(false),
    }
}

/// Copy `input` to `to_core` and `from_core` to `output` until one side ends. An EOF from the
/// peer ends the relay at once; so does the core closing its end.
pub async fn relay(
    mut input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    mut from_core: impl AsyncRead + Unpin,
    mut to_core: impl AsyncWrite + Unpin,
    idle: Duration,
) -> io::Result<()> {
    let mut up = vec![0_u8; 16 * 1024];
    let mut down = vec![0_u8; 16 * 1024];
    loop {
        tokio::select! {
            read = input.read(&mut up) => {
                let n = read?;
                if n == 0 {
                    to_core.shutdown().await.ok();
                    return Ok(());
                }
                if !within(idle, async {
                    to_core.write_all(&up[..n]).await?;
                    to_core.flush().await
                })
                .await?
                {
                    return Ok(());
                }
            }
            read = from_core.read(&mut down) => {
                let n = read?;
                if n == 0 {
                    return Ok(());
                }
                if !within(idle, async {
                    output.write_all(&down[..n]).await?;
                    output.flush().await
                })
                .await?
                {
                    return Ok(());
                }
            }
            () = tokio::time::sleep(idle) => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: both ends of a relay are in-memory streams
    // When: the peer writes, the core answers and the peer closes
    // Then: each side receives exactly the other's bytes and the relay ends on the EOF
    #[tokio::test]
    async fn bytes_pass_in_both_directions_and_eof_ends_the_relay() {
        let (mut peer, peer_side) = tokio::io::duplex(64);
        let (core_side, mut core) = tokio::io::duplex(64);
        let (input, output) = tokio::io::split(peer_side);
        let (from_core, to_core) = tokio::io::split(core_side);
        let relay = tokio::spawn(relay(input, output, from_core, to_core, IDLE_LIMIT));
        peer.write_all(b"to-core").await.unwrap();
        let mut buf = [0_u8; 7];
        core.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"to-core");
        core.write_all(b"to-peer").await.unwrap();
        peer.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"to-peer");
        peer.shutdown().await.unwrap();
        relay.await.unwrap().unwrap();
    }

    // Given: a directory no core runs for
    // When: the relay connects
    // Then: it reports that no core is running, and starts nothing
    #[test]
    fn a_directory_without_a_core_is_reported_as_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(connect(dir.path()), Err(ConnectError::NoCore)));
    }

    // Given: the core sends more than the peer, which has stopped reading, will take
    // When: the idle limit passes
    // Then: the relay ends instead of waiting in the stalled write (virtual time)
    #[tokio::test(start_paused = true)]
    async fn a_stalled_write_does_not_keep_the_relay_alive() {
        let (_peer, peer_side) = tokio::io::duplex(64);
        let (input, _unused) = tokio::io::split(peer_side);
        let (stalled_out, _never_read) = tokio::io::duplex(8);
        let (core_side, mut core) = tokio::io::duplex(1024);
        let (from_core, to_core) = tokio::io::split(core_side);
        core.write_all(&[7_u8; 512]).await.unwrap();
        relay(input, stalled_out, from_core, to_core, IDLE_LIMIT)
            .await
            .unwrap();
    }

    // Given: nothing is sent in either direction
    // When: the idle limit passes
    // Then: the relay ends instead of waiting for ever (virtual time)
    #[tokio::test(start_paused = true)]
    async fn a_relay_without_traffic_ends_at_the_idle_limit() {
        let (_peer, peer_side) = tokio::io::duplex(64);
        let (core_side, _core) = tokio::io::duplex(64);
        let (input, output) = tokio::io::split(peer_side);
        let (from_core, to_core) = tokio::io::split(core_side);
        relay(input, output, from_core, to_core, IDLE_LIMIT)
            .await
            .unwrap();
    }
}
