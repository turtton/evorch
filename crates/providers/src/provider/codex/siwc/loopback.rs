//! The 127.0.0.1 listener that receives the browser's redirect.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

use super::SIWC_CALLBACK_PATH;
use super::error::SiwcError;
use super::login::{LoginCallback, LoginRequest};

/// Largest request head that is read.
const MAX_HEAD_BYTES: usize = 8192;

/// The listener could not be set up.
#[derive(Debug, thiserror::Error)]
pub enum LoopbackError {
    /// Every candidate port is taken.
    #[error("the sign-in callback ports are busy")]
    PortBusy,
    /// The address is not 127.0.0.1.
    #[error("the sign-in callback must listen on 127.0.0.1")]
    NotLoopback,
    /// The listener failed.
    #[error("the sign-in callback listener failed")]
    Io(#[from] io::Error),
}

/// A bound 127.0.0.1 listener. Dropping it frees the port.
pub struct LoopbackServer {
    listener: TcpListener,
    port: u16,
}

impl LoopbackServer {
    /// Binds the first free port of `ports`.
    ///
    /// # Errors
    /// [`LoopbackError::PortBusy`] when all are taken.
    pub fn bind_ports(ports: &[u16]) -> Result<Self, LoopbackError> {
        for port in ports {
            match Self::bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, *port))) {
                Err(LoopbackError::Io(error)) if error.kind() == io::ErrorKind::AddrInUse => {}
                other => return other,
            }
        }
        Err(LoopbackError::PortBusy)
    }

    /// Binds exactly `addr`, which must be 127.0.0.1 (port 0 picks a free one).
    ///
    /// # Errors
    /// [`LoopbackError::NotLoopback`] for any other address.
    pub fn bind_addr(addr: SocketAddr) -> Result<Self, LoopbackError> {
        if addr.ip() != Ipv4Addr::LOCALHOST {
            return Err(LoopbackError::NotLoopback);
        }
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        Ok(Self { listener, port })
    }

    /// The redirect URI to register with the authorize request.
    #[must_use]
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}{SIWC_CALLBACK_PATH}", self.port)
    }

    /// Waits for one browser request. A well-formed callback for `request` answers 200; any
    /// other request answers 400 and is returned as [`SiwcError::CallbackRejected`] so that the
    /// caller may wait again.
    ///
    /// # Errors
    /// [`SiwcError::Timeout`] after `timeout`, [`SiwcError::CallbackRejected`] for a bad request.
    pub async fn wait_for_callback(
        &self,
        request: &LoginRequest,
        timeout: Duration,
    ) -> Result<LoginCallback, SiwcError> {
        let deadline = Instant::now() + timeout;
        let listener = self
            .listener
            .try_clone()
            .and_then(tokio::net::TcpListener::from_std)
            .map_err(|_| SiwcError::Transport)?;
        let (mut stream, _) = tokio::time::timeout_at(deadline, listener.accept())
            .await
            .map_err(|_| SiwcError::Timeout)?
            .map_err(|_| SiwcError::Transport)?;
        let outcome = match tokio::time::timeout_at(deadline, read_head(&mut stream)).await {
            Ok(Ok(head)) => {
                parse_head(&head).and_then(|target| request.parse_callback_target(target))
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err(SiwcError::Timeout),
        };
        let status = if outcome.is_ok() {
            "200 OK"
        } else {
            "400 Bad Request"
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: 0\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
        );
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            stream.write_all(response.as_bytes()),
        )
        .await;
        outcome
    }
}

async fn read_head(stream: &mut tokio::net::TcpStream) -> Result<String, SiwcError> {
    let mut head = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        if head.len() >= MAX_HEAD_BYTES {
            return Err(SiwcError::CallbackRejected);
        }
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|_| SiwcError::CallbackRejected)?;
        if read == 0 {
            return Err(SiwcError::CallbackRejected);
        }
        head.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8(head).map_err(|_| SiwcError::CallbackRejected)
}

fn parse_head(head: &str) -> Result<&str, SiwcError> {
    let mut line = head
        .lines()
        .next()
        .ok_or(SiwcError::CallbackRejected)?
        .split_whitespace();
    match (line.next(), line.next(), line.next(), line.next()) {
        (Some("GET"), Some(target), Some("HTTP/1.1"), None) => Ok(target),
        _ => Err(SiwcError::CallbackRejected),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: request heads / When: parsed / Then: only a one-line GET HTTP/1.1 yields its target
    #[test]
    fn only_a_plain_get_has_a_target() {
        assert_eq!(
            parse_head("GET /auth/callback?code=a HTTP/1.1\r\nHost: x\r\n\r\n"),
            Ok("/auth/callback?code=a")
        );
        for bad in [
            "POST /auth/callback HTTP/1.1\r\n\r\n",
            "GET /a HTTP/1.0\r\n\r\n",
            "GET /a HTTP/1.1 extra\r\n\r\n",
            "GET\r\n\r\n",
            "",
        ] {
            assert_eq!(parse_head(bad), Err(SiwcError::CallbackRejected), "{bad:?}");
        }
    }

    // Given: a non-loopback address / When: bind_addr / Then: refused without binding
    #[test]
    fn only_127_0_0_1_is_bound() {
        for addr in ["0.0.0.0:0", "[::1]:0", "192.0.2.1:0"] {
            assert!(matches!(
                LoopbackServer::bind_addr(addr.parse().unwrap()),
                Err(LoopbackError::NotLoopback)
            ));
        }
        let server = LoopbackServer::bind_addr("127.0.0.1:0".parse().unwrap()).unwrap();
        assert!(server.redirect_uri().starts_with("http://127.0.0.1:"));
        assert!(server.redirect_uri().ends_with("/auth/callback"));
    }

    // Given: a bound port / When: bind_ports with it first / Then: the next free port is used, busy list is an error
    #[test]
    fn a_busy_port_is_skipped() {
        let first = LoopbackServer::bind_addr("127.0.0.1:0".parse().unwrap()).unwrap();
        let busy = first.port;
        let second = LoopbackServer::bind_ports(&[busy, 0]).unwrap();
        assert_ne!(second.port, busy);
        assert!(matches!(
            LoopbackServer::bind_ports(&[busy]),
            Err(LoopbackError::PortBusy)
        ));
    }
}
