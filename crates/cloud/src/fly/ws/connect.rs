//! Opening the socket: TCP, TLS, the upgrade request and the classification of its answer.
//!
//! No error of a lower layer is kept or printed; it only selects the classification.

use std::io;
use std::pin::pin;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use http::header::{AUTHORIZATION, CONNECTION, HOST, UPGRADE};
use http::{HeaderMap, HeaderValue, Request, Response, StatusCode};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::Incoming;
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::{Instant, timeout_at};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore, pki_types::ServerName};
use url::{Position, Url};

use super::{ExecProbe, Probe, SessionKind, session};
use crate::fly::rest::{self, API_VERSION, API_VERSION_HEADER};
use crate::token::Token;
use crate::{CloudError, ExecStream, Op};

/// The only Fly host production exec traffic goes to.
const SERVER: &str = "api.sprites.dev";
const PORT: u16 = 443;
const ACCEPT_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

// Safety valves against a hang, far above what an answer takes. They never make an exec
// succeed, and there is no event to wait on instead: a silent server sends none.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// From the first packet until the session is open.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);

const EXEC: Op = Op::Exec;

/// A byte stream a socket can run on.
pub trait WsStream: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> WsStream for T {}

/// Makes the connection below TLS.
#[async_trait]
pub trait WsConnect: Send + Sync {
    async fn connect(&self) -> io::Result<Box<dyn WsStream>>;
}

/// The fixed origin, directly: no proxy and no redirect.
struct Tcp;

#[async_trait]
impl WsConnect for Tcp {
    async fn connect(&self) -> io::Result<Box<dyn WsStream>> {
        let socket = TcpStream::connect((SERVER, PORT)).await?;
        socket.set_nodelay(true)?;
        Ok(Box::new(socket))
    }
}

static PUBLIC_ROOTS: LazyLock<Arc<ClientConfig>> = LazyLock::new(|| {
    // webpki-root-certs supplies the DER form of reqwest's Mozilla WebPKI roots.
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());
    tls_config(roots)
});

pub(in crate::fly) fn tls_config(roots: RootCertStore) -> Arc<ClientConfig> {
    let mut config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("ring supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

/// How a connection is made. `tls` is `None` only for an in-memory fake.
pub(in crate::fly) struct Dialer {
    pub(in crate::fly) connect: Arc<dyn WsConnect>,
    pub(in crate::fly) tls: Option<Arc<ClientConfig>>,
}

impl Dialer {
    pub(in crate::fly) fn production() -> Self {
        Self {
            connect: Arc::new(Tcp),
            tls: Some(Arc::clone(&PUBLIC_ROOTS)),
        }
    }

    async fn dial(&self) -> io::Result<Box<dyn WsStream>> {
        let socket = self.connect.connect().await?;
        let Some(tls) = &self.tls else {
            return Ok(socket);
        };
        let name = ServerName::try_from(SERVER).map_err(io::Error::other)?;
        let socket = TlsConnector::from(Arc::clone(tls))
            .connect(name, socket)
            .await?;
        Ok(Box::new(socket))
    }
}

/// Where exec sessions are opened.
pub(in crate::fly) struct Endpoint {
    pub(in crate::fly) dialer: Dialer,
    pub(in crate::fly) probe: Option<UnboundedSender<ExecProbe>>,
}

impl Endpoint {
    /// Sends one request for `url` and returns the stream once the session is open.
    ///
    /// [`CloudError::OutcomeUnknown`] means that the request may have arrived.
    pub(in crate::fly) async fn open(
        &self,
        url: &Url,
        token: &Token,
        session: SessionKind,
    ) -> Result<ExecStream, CloudError> {
        let start = Instant::now();
        let deadline = start + OPEN_TIMEOUT;
        let key = STANDARD.encode(uuid::Uuid::new_v4().as_bytes());
        let request = request(url, token, &key)?;
        let socket = timeout_at(start + CONNECT_TIMEOUT, self.dialer.dial())
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(CloudError::Unreachable { op: EXEC })?;
        let upgraded = upgrade(socket, request, &key, deadline).await?;
        let probe = Probe {
            session,
            sender: self.probe.clone(),
        };
        session::start(upgraded, deadline, probe).await
    }
}

fn request(url: &Url, token: &Token, key: &str) -> Result<Request<Empty<Bytes>>, CloudError> {
    let invalid = |what| CloudError::InvalidInput { what };
    let mut authorization = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
        .map_err(|_| invalid("token"))?;
    authorization.set_sensitive(true);
    Request::builder()
        .uri(&url[Position::BeforePath..Position::AfterQuery])
        .header(HOST, SERVER)
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "Upgrade")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", key)
        .header(AUTHORIZATION, authorization)
        .header(API_VERSION_HEADER, API_VERSION)
        .body(Empty::new())
        .map_err(|_| invalid("command"))
}

/// The answer to the request was not the upgrade.
fn unknown() -> CloudError {
    CloudError::OutcomeUnknown { op: EXEC }
}

async fn upgrade(
    socket: Box<dyn WsStream>,
    request: Request<Empty<Bytes>>,
    key: &str,
    deadline: Instant,
) -> Result<Upgraded, CloudError> {
    let (mut sender, connection) = timeout_at(
        deadline,
        hyper::client::conn::http1::handshake(TokioIo::new(socket)),
    )
    .await
    .map_err(|_| unknown())?
    .map_err(|_| unknown())?;
    // Only a connection with upgrades gives up its IO, and it has to be polled to do so.
    let mut connection = pin!(connection.with_upgrades());
    let mut exchange = pin!(async {
        let response = timeout_at(deadline, sender.send_request(request))
            .await
            .map_err(|_| unknown())?
            .map_err(|_| unknown())?;
        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            return Err(refusal(response, deadline).await);
        }
        if !switched(response.headers(), key) {
            return Err(unknown());
        }
        timeout_at(deadline, hyper::upgrade::on(response))
            .await
            .map_err(|_| unknown())?
            .map_err(|_| unknown())
    });
    let mut connected = true;
    loop {
        tokio::select! {
            biased;
            result = &mut exchange => return result,
            // Its error reaches the exchange too.
            _ = &mut connection, if connected => connected = false,
        }
    }
}

/// Whether a `101` is the WebSocket upgrade that was asked for, without extensions.
fn switched(headers: &HeaderMap, key: &str) -> bool {
    let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let accept = STANDARD.encode(Sha1::digest(format!("{key}{ACCEPT_GUID}")));
    text("upgrade").is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
        && text("connection").is_some_and(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        })
        && text("sec-websocket-accept") == Some(accept.as_str())
        && !headers.contains_key("sec-websocket-extensions")
        && !headers.contains_key("sec-websocket-protocol")
}

/// The error for an answer that is not `101`. A refusal means that nothing was started.
async fn refusal(response: Response<Incoming>, deadline: Instant) -> CloudError {
    let status = response.status().as_u16();
    let plain = CloudError::Provider {
        op: EXEC,
        status: Some(status),
    };
    let error = match status {
        401 | 403 => CloudError::Unauthorized { op: EXEC },
        404 => {
            let body = Limited::new(response.into_body(), rest::MAX_ERROR_BODY).collect();
            let code = timeout_at(deadline, body)
                .await
                .ok()
                .and_then(Result::ok)
                .and_then(|body| rest::allowed_code(&body.to_bytes()));
            match code {
                Some("not_found") => CloudError::NotFound { op: EXEC },
                _ => plain,
            }
        }
        429 => CloudError::RateLimited {
            op: EXEC,
            retry_after: rest::retry_after(response.headers()),
        },
        400..=499 => plain,
        _ => unknown(),
    };
    tracing::debug!(
        op = EXEC.as_str(),
        status,
        kind = error.kind().as_str(),
        "fly refused the exec"
    );
    error
}
