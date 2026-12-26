//! Fakes: wiremock for documented answers, a raw listener for broken transfers, and the
//! capture of everything logged.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once, PoisonError};
use std::time::UNIX_EPOCH;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::super::rest::FlyClient;
use crate::token::Token;
use crate::{
    CheckpointId, CheckpointRef, CloudError, CreateSpec, EnvironmentId, EnvironmentName, Op,
    UsageQuery,
};

pub(super) const TOKEN: &str = "test-token-value";

pub(super) const MUTATING: [Op; 6] = [
    Op::Create,
    Op::Fork,
    Op::Checkpoint,
    Op::Sleep,
    Op::Wake,
    Op::Destroy,
];
pub(super) const READING: [Op; 3] = [Op::List, Op::Usage, Op::SpendLimit];

pub(super) fn all_ops() -> impl Iterator<Item = Op> {
    MUTATING.into_iter().chain(READING)
}

pub(super) fn token() -> Token {
    Token::parse(TOKEN).expect("token")
}

pub(super) fn env(name: &str) -> EnvironmentId {
    EnvironmentId::new(name)
}

pub(super) fn spec(name: &str) -> CreateSpec {
    CreateSpec {
        name: EnvironmentName::new(name).expect("name"),
    }
}

pub(super) fn checkpoint_ref(environment: &str, checkpoint: &str) -> CheckpointRef {
    CheckpointRef {
        environment: env(environment),
        checkpoint: CheckpointId::new(checkpoint),
    }
}

/// A sprite record in the documented shape.
pub(super) fn record(name: &str) -> Value {
    json!({
        "name": name,
        "ref": format!("spr-{name}"),
        "status": "cold",
        "config": {"max_ram_gb": 32, "ephemeral_disk": false},
    })
}

pub(super) fn ndjson(events: &[Value]) -> String {
    events.iter().map(|event| format!("{event}\n")).collect()
}

/// The answer that completes `op` in [`run`]; destroy has none, so this is its 204.
pub(super) fn completion(op: Op) -> (u16, String) {
    let body = match op {
        Op::Create => return (201, record("box").to_string()),
        Op::Fork => ndjson(&[json!({
            "type": "fork", "sprite": record("copy"), "sprite_name": "copy"
        })]),
        Op::Checkpoint => ndjson(&[json!({"type": "info", "data": "  ID: v1"})]),
        Op::Sleep => ndjson(&[json!({"type": "sprite_stopped", "status": "stopped"})]),
        Op::Wake => ndjson(&[json!({"type": "sprite_resumed", "status": "running"})]),
        Op::Destroy => return (204, String::new()),
        Op::List => json!({"sprites": [record("box")], "has_more": false}).to_string(),
        Op::Usage => json!({"usage": [], "partial": false}).to_string(),
        Op::SpendLimit => {
            let mut body = record("box");
            body["spend_limit"] = json!({"amount_cents": 500});
            body.to_string()
        }
        Op::Exec | Op::Upload => unreachable!("not a control operation"),
    };
    (200, body)
}

/// One call of `op` on fixed arguments, keeping only how it ended.
pub(super) async fn run(client: &FlyClient, token: &Token, op: Op) -> Result<(), CloudError> {
    let target = env("box");
    match op {
        Op::Create => client.create(token, &spec("box")).await.map(drop),
        Op::Fork => client
            .fork(token, &checkpoint_ref("box", "v1"), &spec("copy"))
            .await
            .map(drop),
        Op::Checkpoint => client.checkpoint(token, &target, None).await.map(drop),
        Op::Sleep => client.sleep(token, &target).await,
        Op::Wake => client.wake(token, &target).await,
        Op::Destroy => client.destroy(token, &target).await,
        Op::List => client.list(token).await.map(drop),
        Op::Usage => {
            let query = UsageQuery {
                environment: Some(target),
                start: UNIX_EPOCH,
            };
            client.usage(token, &query).await.map(drop)
        }
        Op::SpendLimit => client.spend_limit(token, &target).await.map(drop),
        Op::Exec | Op::Upload => unreachable!("not a control operation"),
    }
}

/// The classification of a result; `CloudError` prints fixed words and typed fields only.
pub(super) fn outcome<T>(result: &Result<T, CloudError>) -> String {
    match result {
        Ok(_) => "Ok".to_owned(),
        Err(error) => format!("{error:?}"),
    }
}

/// A wiremock server that answers every request with `answer`, and a client of it.
pub(super) async fn answering(answer: ResponseTemplate) -> (MockServer, FlyClient) {
    let server = MockServer::start().await;
    Mock::given(any()).respond_with(answer).mount(&server).await;
    let client = FlyClient::for_test(&server.uri());
    (server, client)
}

pub(super) fn reply(status: u16, body: impl Into<String>) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_string(body)
}

pub(super) async fn request_count(server: &MockServer) -> usize {
    server.received_requests().await.expect("recording").len()
}

/// What the listener does once a whole request has arrived.
#[derive(Clone)]
pub(super) struct Fault {
    bytes: Vec<u8>,
    hold: bool,
}

/// How a faulty answer ends.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    /// The chunked body is terminated properly.
    Clean,
    /// The connection closes in the middle of the body.
    Cut,
    /// The connection stays open and nothing more is sent.
    Hold,
}

impl Fault {
    pub(super) fn close() -> Self {
        Self {
            bytes: Vec::new(),
            hold: false,
        }
    }

    pub(super) fn silent() -> Self {
        Self {
            bytes: Vec::new(),
            hold: true,
        }
    }

    pub(super) fn close_in_headers() -> Self {
        Self {
            bytes: b"HTTP/1.1 200 OK\r\nContent-Ty".to_vec(),
            hold: false,
        }
    }

    /// A chunked answer of one chunk for each of `chunks`.
    pub(super) fn chunked(status: u16, chunks: &[&[u8]], end: End) -> Self {
        let mut bytes =
            format!("HTTP/1.1 {status} X\r\nTransfer-Encoding: chunked\r\n\r\n").into_bytes();
        for chunk in chunks {
            bytes.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
            bytes.extend_from_slice(chunk);
            bytes.extend_from_slice(b"\r\n");
        }
        if end == End::Clean {
            bytes.extend_from_slice(b"0\r\n\r\n");
        }
        Self {
            bytes,
            hold: end == End::Hold,
        }
    }

    /// Declares `declared` bytes and sends `sent` of them.
    pub(super) fn declaring(status: u16, declared: usize, sent: usize, hold: bool) -> Self {
        let mut bytes =
            format!("HTTP/1.1 {status} X\r\nContent-Length: {declared}\r\n\r\n").into_bytes();
        bytes.resize(bytes.len() + sent, b' ');
        Self { bytes, hold }
    }
}

/// A loopback listener that breaks transfers. It runs nothing and keeps accepting, so a
/// request sent again would be seen.
pub(super) struct Injector {
    pub(super) origin: String,
    address: SocketAddr,
    accepted: mpsc::UnboundedReceiver<SocketAddr>,
    received: mpsc::UnboundedReceiver<()>,
    requests: Arc<AtomicUsize>,
}

impl Injector {
    pub(super) async fn start(fault: Fault) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let (accepted_tx, accepted) = mpsc::unbounded_channel();
        let (received_tx, received) = mpsc::unbounded_channel();
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        tokio::spawn(async move {
            while let Ok((stream, peer)) = listener.accept().await {
                if accepted_tx.send(peer).is_err() {
                    break;
                }
                tokio::spawn(serve(
                    stream,
                    fault.clone(),
                    received_tx.clone(),
                    Arc::clone(&count),
                ));
            }
        });
        Self {
            origin: format!("http://{address}"),
            address,
            accepted,
            received,
            requests,
        }
    }

    /// Waits until a whole request (headers and body) has arrived.
    pub(super) async fn received(&mut self) {
        self.received.recv().await.expect("a request");
    }

    /// The connections and requests seen so far. A connection of its own is the barrier:
    /// the listener accepts in order, so every earlier connection is counted once that one
    /// is accepted.
    pub(super) async fn seen(&mut self) -> (usize, usize) {
        let barrier = TcpStream::connect(self.address).await.expect("barrier");
        let own = barrier.local_addr().expect("barrier address");
        let mut connections = 0;
        while self.accepted.recv().await.expect("accept") != own {
            connections += 1;
        }
        (connections, self.requests.load(Ordering::SeqCst))
    }
}

async fn serve(
    mut stream: TcpStream,
    fault: Fault,
    received: mpsc::UnboundedSender<()>,
    requests: Arc<AtomicUsize>,
) {
    if !read_request(&mut stream).await {
        return;
    }
    requests.fetch_add(1, Ordering::SeqCst);
    let _ = received.send(());
    // The client may stop reading first, for example at a size limit.
    let _ = stream.write_all(&fault.bytes).await;
    let _ = stream.flush().await;
    if fault.hold {
        std::future::pending::<()>().await;
    }
}

async fn read_request(stream: &mut TcpStream) -> bool {
    let mut seen = Vec::new();
    let mut buffer = [0; 1024];
    loop {
        if let Some(head) = seen.windows(4).position(|window| window == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&seen[..head]).to_ascii_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if seen.len() >= head + 4 + length {
                return true;
            }
        }
        match stream.read(&mut buffer).await {
            Ok(read) if read > 0 => seen.extend_from_slice(&buffer[..read]),
            _ => return false,
        }
    }
}

static CAPTURED: Mutex<Vec<u8>> = Mutex::new(Vec::new());

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        // The fake logs the requests it receives, token included; the product does not.
        if !record.target().starts_with("wiremock") {
            let line = format!("{} {}\n", record.target(), record.args());
            let _ = io::Write::write_all(&mut Capture, line.as_bytes());
        }
    }

    fn flush(&self) {}
}

impl io::Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        CAPTURED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Captures `log` and `tracing` at TRACE for the rest of the process.
pub(super) fn capture_logs() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        log::set_logger(&Capture).expect("logger");
        log::set_max_level(log::LevelFilter::Trace);
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter("trace,wiremock=off")
            .with_ansi(false)
            .with_writer(|| Capture)
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("subscriber");
    });
}

pub(super) fn captured_logs() -> String {
    String::from_utf8_lossy(&CAPTURED.lock().unwrap_or_else(PoisonError::into_inner)).into_owned()
}
