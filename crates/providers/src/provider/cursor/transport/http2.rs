//! An HTTP/2 Run owns one TLS connection and one duplex stream.
use super::{
    Proto, ResponseEnd,
    outbound::{Outbound, Pending},
    protocol_error, run_rpc,
    selection::{H2Failure, H2Target, Lease},
    wire,
};
use crate::{ProviderError, http::map_request_error, observe::CursorTelemetry};
use bytes::Bytes;
use event_bus::CursorHttpVersion;
use h2::{RecvStream, SendStream, client};
use std::{
    future::poll_fn,
    io,
    pin::Pin,
    sync::{Arc, LazyLock, Mutex},
    task::Poll,
    time::Duration,
};
use tokio::{net::TcpStream, sync::mpsc, task::JoinSet, time::Instant};
use tokio_rustls::{
    TlsConnector,
    client::TlsStream,
    rustls::{self, ClientConfig, RootCertStore, pki_types::ServerName},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(90);
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
const DATA_CHUNK: usize = 16 * 1024;

static TLS: LazyLock<Arc<ClientConfig>> = LazyLock::new(|| {
    // webpki-root-certs supplies the DER form of reqwest's Mozilla WebPKI roots.
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());
    tls_config(roots)
});

pub(in crate::provider::cursor) fn tls_config(roots: RootCertStore) -> Arc<ClientConfig> {
    let mut config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("ring supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Arc::new(config)
}

async fn connect(
    target: &H2Target,
    tls: Arc<ClientConfig>,
) -> Result<
    (
        client::SendRequest<Bytes>,
        client::Connection<TlsStream<TcpStream>, Bytes>,
    ),
    H2Failure,
> {
    let host = target.endpoint.host_str().expect("validated endpoint");
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let name = ServerName::try_from(host.to_owned()).map_err(|_| H2Failure::Certificate)?;
    let port = target
        .endpoint
        .port_or_known_default()
        .expect("HTTPS endpoint");
    let tcp = TcpStream::connect((host, port))
        .await
        .map_err(|_| H2Failure::Negotiation)?;
    tcp.set_nodelay(true).map_err(|_| H2Failure::Negotiation)?;
    let socket = TlsConnector::from(tls)
        .connect(name, tcp)
        .await
        .map_err(classify_tls)?;
    if socket.get_ref().1.alpn_protocol() != Some(b"h2") {
        return Err(H2Failure::Negotiation);
    }
    let (sender, mut connection) = client::Builder::new()
        .initial_max_send_streams(0)
        .handshake(socket)
        .await
        .map_err(pre_headers_error)?;
    wait_peer_settings(&mut connection).await?;
    Ok((sender, connection))
}

async fn wait_peer_settings<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    connection: &mut client::Connection<T, Bytes>,
) -> Result<(), H2Failure> {
    // Do not send DATA against the default window before the peer's SETTINGS.
    // This also keeps a broken connection preface on the pre-POST side of the
    // fallback boundary. No extra request or PING is sent.
    poll_fn(|cx| match Pin::new(&mut *connection).poll(cx) {
        Poll::Ready(_) => Poll::Ready(Err(H2Failure::Negotiation)),
        Poll::Pending if connection.max_concurrent_send_streams() > 0 => Poll::Ready(Ok(())),
        Poll::Pending => Poll::Pending,
    })
    .await
}

fn classify_tls(error: io::Error) -> H2Failure {
    match error
        .get_ref()
        .and_then(|error| error.downcast_ref::<rustls::Error>())
    {
        Some(
            rustls::Error::InvalidCertificate(_)
            | rustls::Error::NoCertificatesPresented
            | rustls::Error::UnsupportedNameType,
        ) => H2Failure::Certificate,
        _ => H2Failure::Negotiation,
    }
}

pub(super) async fn start(
    http: &reqwest::Client,
    target: &H2Target,
    lease: &mut Lease,
    token: &str,
    first: &Proto,
    telemetry: &CursorTelemetry,
    tls_override: Option<Arc<ClientConfig>>,
) -> Result<(Body, Outbound), H2Failure> {
    let rpc = run_rpc(
        http,
        target.endpoint.as_str(),
        token,
        "/agent.v1.AgentService/Run",
        &uuid::Uuid::new_v4().to_string(),
    )
    .header(http::header::TE, "trailers")
    .build()
    .map_err(|error| H2Failure::Application(map_request_error(error)))?;
    let mut request = http::Request::builder()
        .method(http::Method::POST)
        .version(http::Version::HTTP_2)
        .uri(rpc.url().as_str())
        .body(())
        .map_err(|_| H2Failure::Application(protocol_error("Invalid Cursor H2 request")))?;
    *request.headers_mut() = rpc.headers().clone();
    let end = Instant::now() + CONNECT_TIMEOUT;
    let mut driver = JoinSet::new();
    let (response, send) = tokio::time::timeout_at(end, async {
        let (sender, connection) =
            connect(target, tls_override.unwrap_or_else(|| TLS.clone())).await?;
        driver.spawn(connection);
        let mut sender = sender.ready().await.map_err(pre_headers_error)?;
        // Once h2 accepts the HEADERS, any subsequent I/O error is ambiguous.
        sender
            .send_request(request, false)
            .map_err(pre_headers_error)
    })
    .await
    .map_err(|_| H2Failure::ConnectTimeout)??;
    let first = Bytes::from(wire::frame(&first.0));
    let send = SendHalf(Arc::new(Mutex::new(send)));
    let reset = ResetOnDrop(Some(send.clone()));
    let mut outbound = Outbound::spawn_h2(telemetry.clone(), target.clone(), |queue| {
        send.run(first, queue)
    });
    let response = tokio::select! {
        biased;
        response = tokio::time::timeout(READ_TIMEOUT, response) => response.map_err(|_| H2Failure::ReadTimeout)??,
        error = outbound.failure() => return Err(H2Failure::Application(error)),
    };
    telemetry.note_run_response(Some(CursorHttpVersion::Http2), Some(false));
    if !response.status().is_success() {
        return Err(H2Failure::OpeningStatus(response.status()));
    }
    check_status(response.headers())?;
    lease.supported();
    Ok((
        Body {
            recv: response.into_body(),
            reset,
            driver,
            target: target.clone(),
            deadline: None,
        },
        outbound,
    ))
}

fn pre_headers_error(error: h2::Error) -> H2Failure {
    if error.is_io() || error.reason().is_some() {
        H2Failure::Negotiation
    } else {
        H2Failure::Application(protocol_error("Invalid Cursor H2 request state"))
    }
}

#[derive(Clone)]
struct SendHalf(Arc<Mutex<SendStream<Bytes>>>);

// The Run/starting future, not the writer task, owns cancellation. A writer
// error must reach the reader before its own RST_STREAM can hide that error.
struct ResetOnDrop(Option<SendHalf>);

impl Drop for ResetOnDrop {
    fn drop(&mut self) {
        if let Some(send) = self.0.take() {
            send.with_stream(|stream| stream.send_reset(h2::Reason::CANCEL));
        }
    }
}

impl SendHalf {
    fn with_stream<T>(&self, f: impl FnOnce(&mut SendStream<Bytes>) -> T) -> T {
        f(&mut self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    async fn run(self, first: Bytes, mut queue: mpsc::Receiver<Pending>) -> Result<(), H2Failure> {
        self.send(first).await?;
        while let Some(pending) = queue.recv().await {
            match pending {
                Pending::Reply(message, receipt) => {
                    self.send(Bytes::from(wire::frame(&message.0))).await?;
                    // Like a write receipt, not a per-message server ACK.
                    if let Some(receipt) = receipt {
                        let _ = receipt.send(());
                    }
                }
                Pending::Heartbeat(_permit) => {
                    let heartbeat = Proto::new().message(7, Proto::new());
                    self.send(Bytes::from(wire::frame(&heartbeat.0))).await?;
                }
            }
        }
        Ok(())
    }

    async fn send(&self, mut frame: Bytes) -> Result<(), H2Failure> {
        while !frame.is_empty() {
            let chunk = frame.len().min(DATA_CHUNK);
            self.with_stream(|stream| stream.reserve_capacity(chunk));
            tokio::time::timeout(
                SEND_TIMEOUT,
                poll_fn(|cx| {
                    self.with_stream(|stream| {
                        loop {
                            let len = chunk.min(stream.capacity());
                            if len != 0 {
                                return Poll::Ready(stream.send_data(frame.split_to(len), false));
                            }
                            match stream.poll_capacity(cx) {
                                Poll::Ready(Some(Ok(_))) => continue,
                                Poll::Ready(Some(Err(error))) => return Poll::Ready(Err(error)),
                                Poll::Ready(None) => {
                                    return Poll::Ready(Err(h2::Reason::STREAM_CLOSED.into()));
                                }
                                Poll::Pending => return Poll::Pending,
                            }
                        }
                    })
                }),
            )
            .await
            .map_err(|_| H2Failure::SendTimeout)??;
        }
        Ok(())
    }
}

pub(super) struct Body {
    recv: RecvStream,
    // Queue a reset before dropping the driver; closing the dedicated
    // connection also cancels the exchange if the peer cannot receive it.
    reset: ResetOnDrop,
    driver: JoinSet<Result<(), h2::Error>>,
    target: H2Target,
    deadline: Option<Instant>,
}

impl Body {
    pub(super) async fn next(&mut self) -> Result<Option<Bytes>, ProviderError> {
        // A heartbeat can interrupt this future but cannot reset its read budget.
        let deadline = *self
            .deadline
            .get_or_insert_with(|| Instant::now() + READ_TIMEOUT);
        loop {
            let bytes = tokio::time::timeout_at(deadline, self.recv.data())
                .await
                .map_err(|_| self.target.fail(H2Failure::ReadTimeout))?
                .transpose()
                .map_err(|error| self.target.fail(error.into()))?;
            if let Some(bytes) = &bytes {
                if bytes.is_empty() {
                    continue;
                }
                self.recv
                    .flow_control()
                    .release_capacity(bytes.len())
                    .map_err(|error| self.target.fail(error.into()))?;
            }
            self.deadline = None;
            return Ok(bytes);
        }
    }

    pub(super) async fn finish(
        mut self,
        end: ResponseEnd,
        drain_remaining: Duration,
    ) -> Result<(), ProviderError> {
        // The writer has drained every queued reply. Keep the outcome of just
        // the empty END_STREAM separate: an RFC 9113 §8.1 reset can close the
        // send half before this write, without invalidating the response.
        let close_request = self
            .reset
            .0
            .as_ref()
            .expect("send half lives through drain")
            .with_stream(|stream| stream.send_data(Bytes::new(), true));
        if self.next().await?.is_some() {
            return Err(protocol_error("Cursor data after Connect end frame"));
        }
        let peer_reset = tokio::time::timeout(READ_TIMEOUT, self.check_response_end(end))
            .await
            .map_err(|_| self.target.fail(H2Failure::ReadTimeout))??;
        // h2 does not expose InactiveStreamId. The empty write (with no prior
        // local END_STREAM) can only ignore its user error if the receiver
        // independently confirmed the remote reset after a complete response.
        if let Err(error) = close_request
            && (!peer_reset || error.is_io() || error.reason().is_some())
        {
            return Err(self.target.fail(error.into()));
        }
        // Release the last stream reference before waiting for the driver to
        // flush local END_STREAM and close this Run's connection.
        drop(self.reset.0.take());
        drop(self.recv);
        match tokio::time::timeout(drain_remaining, self.driver.join_next()).await {
            Ok(Some(Ok(Ok(())))) => Ok(()),
            Ok(Some(Ok(Err(error)))) => Err(self.target.fail(error.into())),
            Ok(_) => Err(protocol_error("Cursor H2 driver stopped unexpectedly")),
            Err(_) => Err(self.target.fail(H2Failure::DrainTimeout)),
        }
    }

    async fn check_response_end(&mut self, end: ResponseEnd) -> Result<bool, ProviderError> {
        match self.recv.trailers().await {
            Ok(Some(trailers)) => {
                check_status(&trailers).map_err(|error| self.target.fail(error))?
            }
            Ok(None) => {}
            // data() already returned EOF. Queued trailers would have been
            // returned ahead of a reset, so this is a trailers-free response
            // whose END_STREAM was observed just before the reset.
            Err(error) if end == ResponseEnd::Connect && remote_no_error(&error) => {
                return Ok(true);
            }
            Err(error) => return Err(self.target.fail(error.into())),
        }
        // h2 returns queued trailers before reporting a reset. Now that the
        // response is validated, distinguish that reset from a lost response.
        match self.recv.data().await {
            None => Ok(false),
            Some(Err(error)) if end == ResponseEnd::Connect && remote_no_error(&error) => Ok(true),
            Some(Err(error)) => Err(self.target.fail(error.into())),
            Some(Ok(_)) => Err(protocol_error("Cursor data after Connect end frame")),
        }
    }
}

fn remote_no_error(error: &h2::Error) -> bool {
    error.is_reset() && error.is_remote() && error.reason() == Some(h2::Reason::NO_ERROR)
}

fn check_status(headers: &http::HeaderMap) -> Result<(), H2Failure> {
    if headers
        .get_all("grpc-status")
        .iter()
        .any(|status| status != "0")
    {
        return Err(H2Failure::Application(protocol_error(
            "Cursor Run returned an error in gRPC status",
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::cursor::transport::selection::Selection;
    use hyper_util::client::proxy::matcher::Matcher;
    use tokio::sync::oneshot;

    #[tokio::test(start_paused = true)]
    async fn blocked_capacity_times_out_at_thirty_seconds_but_interrupted_reads_keep_ninety() {
        let (io, peer) = tokio::io::duplex(64 * 1024);
        let (stop, stopped) = oneshot::channel::<()>();
        let mut server = JoinSet::new();
        server.spawn(async move {
            let mut connection = h2::server::Builder::new()
                .initial_window_size(0)
                .handshake::<_, Bytes>(peer)
                .await
                .unwrap();
            let (request, mut respond) = connection.accept().await.unwrap().unwrap();
            let _send = respond
                .send_response(http::Response::<()>::new(()), false)
                .unwrap();
            let _recv = request.into_body();
            tokio::select! {
                _ = poll_fn(|cx| connection.poll_closed(cx)) => {},
                _ = stopped => {},
            }
        });
        let (sender, mut connection) = client::Builder::new()
            .initial_max_send_streams(0)
            .handshake(io)
            .await
            .unwrap();
        wait_peer_settings(&mut connection).await.unwrap();
        let mut driver = JoinSet::new();
        driver.spawn(connection);
        let (response, sender) = sender
            .ready()
            .await
            .unwrap()
            .send_request(
                http::Request::post("https://localhost/Run")
                    .body(())
                    .unwrap(),
                false,
            )
            .unwrap();
        let recv = response.await.unwrap().into_body();
        let Selection::H2(target) = Selection::with_matcher(
            "https://localhost/virtual-read".parse().unwrap(),
            &Matcher::builder().build(),
        ) else {
            unreachable!()
        };
        let lease = target.acquire().unwrap();
        let send = SendHalf(Arc::new(Mutex::new(sender)));
        let mut body = Body {
            recv,
            reset: ResetOnDrop(Some(send.clone())),
            driver,
            target: target.clone(),
            deadline: None,
        };
        let mut frame = std::pin::pin!(send.send(Bytes::from_static(b"blocked")));
        assert!(futures_util::poll!(&mut frame).is_pending());
        assert!(futures_util::poll!(std::pin::pin!(body.next())).is_pending());
        tokio::time::advance(SEND_TIMEOUT - Duration::from_secs(1)).await;
        assert!(futures_util::poll!(&mut frame).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(matches!(frame.await, Err(H2Failure::SendTimeout)));
        assert!(futures_util::poll!(std::pin::pin!(body.next())).is_pending());
        tokio::time::advance(READ_TIMEOUT - SEND_TIMEOUT).await;
        assert!(matches!(body.next().await, Err(ProviderError::Timeout)));
        drop(lease);
        assert!(target.acquire().is_ok(), "read timeout must not latch");
        // No socket timing is involved; keep both halves open until the checks finish.
        stop.send(()).unwrap();
        server.join_next().await.unwrap().unwrap();
    }
}
