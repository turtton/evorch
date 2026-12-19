//! How frames reach the core.
//!
//! A transport is split into a sink and a source so one task can write while
//! another reads; neither blocks the other. Both deal in whole frames: the
//! sink receives an already encoded frame (length prefix included) and the
//! source returns payloads with the prefix removed and the size checked.

use crate::error::TransportError;
use std::future::Future;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(not(target_arch = "wasm32"))]
use tokio::net::UnixStream;
#[cfg(not(target_arch = "wasm32"))]
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use workbench_protocol::framing::{FrameDecoder, FramingError};
use workbench_protocol::limits::DEFAULT_FRAME_BYTES;

/// Writes encoded frames. Called from exactly one task.
pub trait FrameSink: Send + 'static {
    /// Write one complete frame. A failure means the connection is unusable.
    fn send_frame(
        &mut self,
        frame: &[u8],
    ) -> impl Future<Output = Result<(), TransportError>> + Send;
}

/// Reads frame payloads. Called from exactly one task.
pub trait FrameSource: Send + 'static {
    /// The next payload, or `None` when the peer closed cleanly between frames.
    fn recv_frame(
        &mut self,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, TransportError>> + Send;

    /// Apply the limit negotiated by the handshake to later frames.
    fn set_max_frame_bytes(&mut self, max_frame_bytes: u32);
}

/// A bidirectional frame channel to a core.
pub trait Transport: Send + 'static {
    type Sink: FrameSink;
    type Source: FrameSource;

    fn split(self) -> (Self::Sink, Self::Source);
}

pub(crate) fn framing_error(error: FramingError) -> TransportError {
    match error {
        FramingError::FrameTooLarge { len, max } => TransportError::FrameTooLarge { len, max },
        other => TransportError::ProtocolViolation(other.to_string()),
    }
}

/// The socket error is not part of [`TransportError`] (every one is `Disconnected`),
/// so it is recorded here, where it is still known: it is the only trace of why
/// the core connection was lost.
fn io_failure(operation: &str, error: &std::io::Error, level: tracing::Level) -> TransportError {
    if level == tracing::Level::DEBUG {
        tracing::debug!(operation, kind = ?error.kind(), os_error = ?error.raw_os_error(), %error, "core socket I/O failed");
    } else {
        tracing::warn!(operation, kind = ?error.kind(), os_error = ?error.raw_os_error(), %error, "core socket I/O failed");
    }
    TransportError::Disconnected
}

#[cfg(not(target_arch = "wasm32"))]
/// Frames over a Unix domain socket (desktop GUI and CLI to the core).
#[derive(Debug)]
pub struct UnixTransport {
    stream: UnixStream,
}

#[cfg(not(target_arch = "wasm32"))]
impl UnixTransport {
    pub fn new(stream: UnixStream) -> Self {
        Self { stream }
    }

    /// Connect to the core's socket. Whether a core is actually behind it is
    /// decided by the handshake, not by the socket file existing.
    pub async fn connect(path: impl AsRef<Path>) -> Result<Self, TransportError> {
        UnixStream::connect(path)
            .await
            .map(Self::new)
            .map_err(|error| io_failure("connect", &error, tracing::Level::DEBUG))
    }

    /// The process id the kernel reports for the other end (`SO_PEERCRED`).
    /// Read it before [`Transport::split`] consumes the transport.
    pub fn peer_pid(&self) -> Option<u32> {
        self.stream
            .peer_cred()
            .ok()
            .and_then(|cred| cred.pid())
            .and_then(|pid| u32::try_from(pid).ok())
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub struct UnixSink {
    write: OwnedWriteHalf,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub struct UnixSource {
    read: OwnedReadHalf,
    decoder: FrameDecoder,
}

#[cfg(not(target_arch = "wasm32"))]
impl Transport for UnixTransport {
    type Sink = UnixSink;
    type Source = UnixSource;

    fn split(self) -> (UnixSink, UnixSource) {
        let (read, write) = self.stream.into_split();
        (
            UnixSink { write },
            UnixSource {
                read,
                decoder: FrameDecoder::new(DEFAULT_FRAME_BYTES),
            },
        )
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl FrameSink for UnixSink {
    async fn send_frame(&mut self, frame: &[u8]) -> Result<(), TransportError> {
        self.write
            .write_all(frame)
            .await
            .map_err(|error| io_failure("write", &error, tracing::Level::WARN))?;
        self.write
            .flush()
            .await
            .map_err(|error| io_failure("flush", &error, tracing::Level::WARN))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl FrameSource for UnixSource {
    async fn recv_frame(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            if let Some(payload) = self.decoder.next_payload().map_err(framing_error)? {
                return Ok(Some(payload));
            }
            let read = self
                .read
                .read(&mut chunk)
                .await
                .map_err(|error| io_failure("read", &error, tracing::Level::WARN))?;
            if read == 0 {
                return if self.decoder.buffered() == 0 {
                    Ok(None)
                } else {
                    Err(TransportError::ProtocolViolation(
                        "connection closed in the middle of a frame".to_owned(),
                    ))
                };
            }
            self.decoder.push(&chunk[..read]);
        }
    }

    fn set_max_frame_bytes(&mut self, max_frame_bytes: u32) {
        self.decoder.set_max_frame_bytes(max_frame_bytes);
    }
}

/// Frames over any pair of byte streams: a child process's stdin and stdout (the federation relay,
/// ADR 0050), or in-memory pipes in tests.
#[derive(Debug)]
pub struct StreamTransport<R, W> {
    read: R,
    write: W,
}

impl<R, W> StreamTransport<R, W>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    /// `read` yields what the core sent; `write` takes what is sent to it.
    pub fn new(read: R, write: W) -> Self {
        Self { read, write }
    }
}

#[derive(Debug)]
pub struct StreamSink<W> {
    write: W,
}

#[derive(Debug)]
pub struct StreamSource<R> {
    read: R,
    decoder: FrameDecoder,
}

impl<R, W> Transport for StreamTransport<R, W>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    type Sink = StreamSink<W>;
    type Source = StreamSource<R>;

    fn split(self) -> (StreamSink<W>, StreamSource<R>) {
        (
            StreamSink { write: self.write },
            StreamSource {
                read: self.read,
                decoder: FrameDecoder::new(DEFAULT_FRAME_BYTES),
            },
        )
    }
}

impl<W: tokio::io::AsyncWrite + Unpin + Send + 'static> FrameSink for StreamSink<W> {
    async fn send_frame(&mut self, frame: &[u8]) -> Result<(), TransportError> {
        self.write
            .write_all(frame)
            .await
            .map_err(|error| io_failure("write", &error, tracing::Level::WARN))?;
        self.write
            .flush()
            .await
            .map_err(|error| io_failure("flush", &error, tracing::Level::WARN))
    }
}

impl<R: tokio::io::AsyncRead + Unpin + Send + 'static> FrameSource for StreamSource<R> {
    async fn recv_frame(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            if let Some(payload) = self.decoder.next_payload().map_err(framing_error)? {
                return Ok(Some(payload));
            }
            let read = self
                .read
                .read(&mut chunk)
                .await
                .map_err(|error| io_failure("read", &error, tracing::Level::WARN))?;
            if read == 0 {
                return if self.decoder.buffered() == 0 {
                    Ok(None)
                } else {
                    Err(TransportError::ProtocolViolation(
                        "connection closed in the middle of a frame".to_owned(),
                    ))
                };
            }
            self.decoder.push(&chunk[..read]);
        }
    }

    fn set_max_frame_bytes(&mut self, max_frame_bytes: u32) {
        self.decoder.set_max_frame_bytes(max_frame_bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn peer_pid_is_the_process_at_the_other_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (client, accepted) = tokio::join!(UnixTransport::connect(&path), listener.accept());
        let (server, _) = accepted.unwrap();
        // Both ends live in this process, so each sees this process's id.
        let client = client.unwrap();
        assert_eq!(client.peer_pid(), Some(std::process::id()));
        assert_eq!(
            UnixTransport::new(server).peer_pid(),
            Some(std::process::id())
        );
    }
}
