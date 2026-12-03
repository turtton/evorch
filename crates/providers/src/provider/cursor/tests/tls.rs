//! Loopback TLS with independently observed ClientHello and one Run per H2 connection.
use super::*;
use bytes::Bytes;
use http::{Request, Response, StatusCode};
use std::{
    future::poll_fn,
    sync::atomic::{AtomicUsize, Ordering},
    task::Poll,
};
use tokio::{
    io::{self, AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use tokio_rustls::{
    LazyConfigAcceptor,
    rustls::{
        self, RootCertStore, ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer},
    },
};

pub(super) type Socket = tokio_rustls::server::TlsStream<TcpStream>;
pub(super) const CONNECT_END: &[u8] = &[2, 0, 0, 0, 2, b'{', b'}'];

#[derive(Default)]
pub(super) struct Stats {
    pub(super) offers: AtomicUsize,
    pub(super) runs: AtomicUsize,
}

pub(super) struct LoopbackTls {
    pub(super) url: String,
    pub(super) stats: Arc<Stats>,
    cert: CertificateDer<'static>,
    _server: JoinSet<()>,
}

impl LoopbackTls {
    pub(super) async fn start<H1, F1, H2, F2>(
        h1_only: bool,
        cut_first_h2_hello: bool,
        h1: H1,
        h2: H2,
    ) -> Self
    where
        H1: Fn(Socket) -> F1 + Send + Sync + 'static,
        F1: Future<Output = ()> + Send + 'static,
        H2: Fn(Incoming) -> F2 + Send + Sync + 'static,
        F2: Future<Output = Close> + Send + 'static,
    {
        Self::start_inner(h1_only, cut_first_h2_hello, false, h1, h2).await
    }

    pub(super) async fn buffered_h2<H1, F1, H2, F2>(h1: H1, h2: H2) -> Self
    where
        H1: Fn(Socket) -> F1 + Send + Sync + 'static,
        F1: Future<Output = ()> + Send + 'static,
        H2: Fn(Incoming) -> F2 + Send + Sync + 'static,
        F2: Future<Output = Close> + Send + 'static,
    {
        Self::start_inner(false, false, true, h1, h2).await
    }

    async fn start_inner<H1, F1, H2, F2>(
        h1_only: bool,
        cut_first_h2_hello: bool,
        buffered_h2: bool,
        h1: H1,
        h2: H2,
    ) -> Self
    where
        H1: Fn(Socket) -> F1 + Send + Sync + 'static,
        F1: Future<Output = ()> + Send + 'static,
        H2: Fn(Incoming) -> F2 + Send + Sync + 'static,
        F2: Future<Output = Close> + Send + 'static,
    {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let cert: CertificateDer<'static> = cert.into();
        let mut config =
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.clone()],
                    PrivateKeyDer::try_from(signing_key.serialize_der()).unwrap(),
                )
                .unwrap();
        config.alpn_protocols = if h1_only {
            vec![b"http/1.1".to_vec()]
        } else {
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        };
        let config = Arc::new(config);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}/cursor", listener.local_addr().unwrap());
        let stats = Arc::new(Stats::default());
        let shared = stats.clone();
        let mut server = JoinSet::new();
        let h1 = Arc::new(h1);
        let h2 = Arc::new(h2);
        server.spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (tcp, _) = accepted.unwrap();
                        let (config, stats, h1, h2) = (config.clone(), shared.clone(), h1.clone(), h2.clone());
                        connections.spawn(async move {
                            let Ok(start) = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), tcp).await else { return };
                            if start.client_hello().alpn().is_some_and(|mut alpn| alpn.any(|p| p == b"h2")) {
                                let offered = stats.offers.fetch_add(1, Ordering::SeqCst);
                                if cut_first_h2_hello && offered == 0 {
                                    return;
                                }
                            }
                            let Ok(mut socket) = start.into_stream(config).await else { return };
                            if socket.get_ref().1.alpn_protocol() == Some(b"h2") {
                                if buffered_h2 {
                                    let (server, mut relay) = io::duplex(64 * 1024);
                                    let _ = tokio::join!(
                                        serve_h2(server, &stats, &*h2, true),
                                        io::copy_bidirectional(&mut relay, &mut socket),
                                    );
                                } else {
                                    serve_h2(socket, &stats, &*h2, false).await;
                                }
                            } else {
                                h1(socket).await;
                            }
                        });
                    }
                    exit = connections.join_next(), if !connections.is_empty() => exit.unwrap().unwrap(),
                }
            }
        });
        Self {
            url,
            stats,
            cert,
            _server: server,
        }
    }

    pub(super) fn client(&self, bus: Option<Arc<EventBus>>, proxy: Option<&str>) -> CursorClient {
        let store = Arc::new(InMemoryCursorTokenStore::new());
        store.save(&token()).unwrap();
        let mut client = CursorClient::new(
            CursorConfig {
                base_url: self.url.clone(),
                event_bus: bus,
            },
            store,
        )
        .unwrap();
        let mut builder = client_builder(None)
            .no_proxy()
            .add_root_certificate(reqwest::Certificate::from_der(&self.cert).unwrap())
            .connector_layer(connections::ObserveConnections(client.connections.clone()));
        let mut matcher = hyper_util::client::proxy::matcher::Matcher::builder();
        if let Some(proxy) = proxy {
            matcher = matcher.https(proxy);
            builder = builder.proxy(reqwest::Proxy::https(proxy).unwrap());
        }
        client.http = builder.build().unwrap();
        client.run_transport =
            transport::Selection::with_matcher(self.url.parse().unwrap(), &matcher.build());
        let mut roots = RootCertStore::empty();
        roots.add(self.cert.clone()).unwrap();
        client.h2_tls = Some(transport::http2::tls_config(roots));
        client
    }

    pub(super) fn counts(&self) -> (usize, usize) {
        (
            self.stats.offers.load(Ordering::SeqCst),
            self.stats.runs.load(Ordering::SeqCst),
        )
    }
}

async fn serve_h2<F: Future<Output = Close> + Send>(
    socket: impl AsyncRead + AsyncWrite + Unpin,
    stats: &Stats,
    handler: &impl Fn(Incoming) -> F,
    buffered: bool,
) {
    let Ok(mut conn) = h2::server::Builder::new()
        .initial_window_size(1024)
        .handshake(socket)
        .await
    else {
        return;
    };
    let Some(Ok((request, respond))) = conn.accept().await else {
        return;
    };
    stats.runs.fetch_add(1, Ordering::SeqCst);
    assert_eq!(request.uri().path(), "/cursor/agent.v1.AgentService/Run");
    assert_eq!(request.method(), http::Method::POST);
    assert_eq!(request.headers()["te"], "trailers");
    assert_eq!(
        request.headers()["content-type"],
        "application/connect+proto"
    );
    assert_eq!(request.headers()["connect-accept-encoding"], "identity");
    assert_eq!(request.headers()["connect-protocol-version"], "1");
    assert_eq!(
        request.headers()["authorization"],
        format!("Bearer {}", token().access_token)
    );
    assert_eq!(request.headers()["x-cursor-client-type"], "cli");
    assert_eq!(request.headers()["x-cursor-client-version"], CLIENT_VERSION);
    assert_eq!(request.headers()["x-ghost-mode"], "true");
    uuid::Uuid::parse_str(request.headers()["x-request-id"].to_str().unwrap()).unwrap();
    let run = handler(Incoming { request, respond });
    tokio::pin!(run);
    tokio::select! {
        biased;
        result = &mut run => match result {
            Close::Cut => {},
            Close::Flush => { let _ = poll_fn(|cx| conn.poll_closed(cx)).await; }
            Close::FlushThenReset(mut send, reason) => {
                assert!(buffered);
                // send_reset drops unsent frames in h2. Flush the small fixture
                // response into the in-memory socket, then queue the reset
                // before yielding to the TLS relay in this task.
                poll_fn(|cx| {
                    assert!(conn.poll_closed(cx).is_pending());
                    Poll::Ready(())
                }).await;
                send.send_reset(reason);
                let _ = poll_fn(|cx| conn.poll_closed(cx)).await;
            }
        },
        _ = poll_fn(|cx| conn.poll_closed(cx)) => {
            // Wake the handler with the terminal stream error (e.g. client drop).
            let _ = run.await;
        }
    }
}

pub(super) enum Close {
    Flush,
    Cut,
    FlushThenReset(h2::SendStream<Bytes>, h2::Reason),
}

pub(super) struct Incoming {
    pub(super) request: Request<h2::RecvStream>,
    pub(super) respond: h2::server::SendResponse<Bytes>,
}

impl Incoming {
    pub(super) fn headers(
        &mut self,
        status: StatusCode,
        end_stream: bool,
    ) -> h2::SendStream<Bytes> {
        self.respond
            .send_response(
                Response::builder()
                    .status(status)
                    .header("content-type", "application/connect+proto")
                    .body(())
                    .unwrap(),
                end_stream,
            )
            .unwrap()
    }

    pub(super) fn split(mut self) -> Exchange {
        let send = self.headers(StatusCode::OK, false);
        Exchange {
            send,
            recv: RequestFrames::new(self.request.into_body()),
        }
    }
}

pub(super) struct RequestFrames {
    pub(super) recv: h2::RecvStream,
    pending: Vec<u8>,
}

impl RequestFrames {
    pub(super) fn new(recv: h2::RecvStream) -> Self {
        Self {
            recv,
            pending: Vec::new(),
        }
    }

    pub(super) async fn next(&mut self) -> Option<Vec<u8>> {
        loop {
            if self.pending.len() >= 5 {
                let len = u32::from_be_bytes(self.pending[1..5].try_into().unwrap()) as usize;
                assert!(len <= wire::MAX_FRAME);
                if self.pending.len() >= 5 + len {
                    let frame: Vec<_> = self.pending.drain(..5 + len).collect();
                    assert_eq!(frame[0], 0);
                    let message = frame[5..].to_vec();
                    if wire::nested(&message, 7).unwrap().is_some() {
                        continue; // Ignore heartbeats even if a shared runner is slow.
                    }
                    return Some(message);
                }
            }
            match self.recv.data().await {
                Some(Ok(bytes)) => {
                    self.recv
                        .flow_control()
                        .release_capacity(bytes.len())
                        .unwrap();
                    self.pending.extend_from_slice(&bytes);
                }
                Some(Err(e)) => panic!("request failed before END_STREAM: {e}"),
                None => {
                    assert!(self.pending.is_empty());
                    return None;
                }
            }
        }
    }
}

pub(super) struct Exchange {
    pub(super) send: h2::SendStream<Bytes>,
    pub(super) recv: RequestFrames,
}

pub(super) async fn send_data(send: &mut h2::SendStream<Bytes>, bytes: &[u8]) {
    for chunk in bytes.chunks(4096) {
        let mut data = Bytes::copy_from_slice(chunk);
        while !data.is_empty() {
            send.reserve_capacity(data.len());
            if send.capacity() == 0 {
                poll_fn(|cx| send.poll_capacity(cx)).await.unwrap().unwrap();
            }
            let size = data.len().min(send.capacity());
            send.send_data(data.split_to(size), false).unwrap();
        }
    }
}
