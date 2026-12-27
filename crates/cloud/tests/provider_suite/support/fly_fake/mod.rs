//! A stand-in for Fly Sprites in the documented shapes: a stateful loopback REST server, and
//! a WebSocket server over in-memory pipes that runs the commands on this machine. The fake
//! without a listener is the only one that runs anything.

pub mod rest;
pub mod scripted;
pub mod ws;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cloud::{ExecProbe, FlyProvider, FlyTestEndpoints, WsConnect};
use sandbox::ledger::SpawnLedger;
use sandbox::{CredentialStore, FileCredentialStore};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc;
use url::Url;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer};

pub const TOKEN: &str = "test-token-value";
pub const IDENTITY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, Default)]
pub struct Sprite {
    pub running: bool,
    pub deleting: bool,
    pub checkpoints: u32,
}

/// One exec request the fake accepted.
#[derive(Debug, Clone)]
pub struct ExecRecord {
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub argv: Vec<String>,
    pub pid: Option<u32>,
    /// What the client sent on the socket: opcode and unmasked payload.
    pub frames: Vec<(u8, Vec<u8>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeEvent {
    RequestReceived {
        argv: Vec<String>,
    },
    KillReceived {
        argv: Vec<String>,
    },
    ChildExited {
        argv: Vec<String>,
        code: Option<i32>,
    },
}

/// What the fake does with a request that passed its checks.
#[derive(Debug, Clone, Copy)]
pub enum Action {
    Normal,
    /// Drops the connection before `session_info`, after running the command to its end and
    /// discarding its output, or without running it.
    CutAfterRequest {
        run_child: bool,
        send_101: bool,
    },
}

type Hook = Box<dyn Fn(usize, &[String]) -> Action + Send>;

pub struct Fake {
    /// The home of the sprite `name` is `base/name`.
    pub base: tempfile::TempDir,
    pub token: String,
    pub path_prefix: Option<PathBuf>,
    pub sprites: Mutex<BTreeMap<String, Sprite>>,
    /// DELETE is accepted and the sprite stays, as `deleting`.
    pub deleting_mode: AtomicBool,
    pub execs: Mutex<Vec<ExecRecord>>,
    pub spawns: AtomicUsize,
    pub connects: AtomicUsize,
    ledger: SpawnLedger,
    events: mpsc::UnboundedSender<FakeEvent>,
    received: Mutex<Option<mpsc::UnboundedReceiver<FakeEvent>>>,
    hook: Mutex<Option<Hook>>,
    fail_connect: Mutex<Option<usize>>,
}

impl Fake {
    pub fn new(token: &str, path_prefix: Option<PathBuf>) -> Arc<Self> {
        let (events, received) = mpsc::unbounded_channel();
        Arc::new(Self {
            base: tempfile::tempdir().unwrap(),
            token: token.to_owned(),
            path_prefix,
            sprites: Mutex::default(),
            deleting_mode: AtomicBool::new(false),
            execs: Mutex::default(),
            spawns: AtomicUsize::new(0),
            connects: AtomicUsize::new(0),
            ledger: SpawnLedger::new(),
            events,
            received: Mutex::new(Some(received)),
            hook: Mutex::new(None),
            fail_connect: Mutex::new(None),
        })
    }

    pub fn home(&self, name: &str) -> PathBuf {
        self.base.path().join(name)
    }

    pub fn workspace(&self, name: &str) -> PathBuf {
        self.home(name).join("workspace")
    }

    pub fn events(&self) -> mpsc::UnboundedReceiver<FakeEvent> {
        lock(&self.received).take().expect("events taken once")
    }

    fn event(&self, event: FakeEvent) {
        // Most tests do not listen.
        let _ = self.events.send(event);
    }

    /// Asked for every accepted exec request with its number, starting at 1.
    pub fn on_request(&self, hook: impl Fn(usize, &[String]) -> Action + Send + 'static) {
        *lock(&self.hook) = Some(Box::new(hook));
    }

    /// The `nth` connection from now fails before it reaches the fake.
    pub fn fail_connect_at(&self, nth: usize) {
        *lock(&self.fail_connect) = Some(nth);
    }

    /// The accepted requests whose command satisfies `wanted`.
    pub fn count_execs(&self, wanted: impl Fn(&[String]) -> bool) -> usize {
        lock(&self.execs)
            .iter()
            .filter(|record| wanted(&record.argv))
            .count()
    }
}

/// A provider over a [`Fake`], with the REST server kept alive beside it.
pub struct FlyFixture {
    pub provider: FlyProvider,
    pub fake: Arc<Fake>,
    pub rest: MockServer,
    /// Holds the credential file.
    pub store: tempfile::TempDir,
}

pub struct FixtureOptions {
    pub token: String,
    pub path_prefix: Option<PathBuf>,
    pub probe: Option<mpsc::UnboundedSender<ExecProbe>>,
}

impl Default for FixtureOptions {
    fn default() -> Self {
        Self {
            token: TOKEN.to_owned(),
            path_prefix: None,
            probe: None,
        }
    }
}

/// A credential store that holds `token` for the test identity.
pub fn credentials(token: &str) -> (Arc<dyn CredentialStore>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = FileCredentialStore::open(dir.path()).unwrap();
    cloud::token::store(
        &store,
        &cloud::token::key(cloud::ProviderKind::Fly, IDENTITY),
        &cloud::token::Token::parse(token).unwrap(),
    )
    .unwrap();
    (Arc::new(store), dir)
}

/// A provider whose exec sessions go to `connect` and whose REST requests go to `rest_base`.
pub fn provider(
    credentials: Arc<dyn CredentialStore>,
    rest_base: &str,
    connect: Arc<dyn WsConnect>,
    workspace_base: PathBuf,
    probe: Option<mpsc::UnboundedSender<ExecProbe>>,
) -> FlyProvider {
    FlyProvider::with_test_endpoints(
        credentials,
        IDENTITY,
        FlyTestEndpoints {
            rest_base: Url::parse(rest_base).unwrap(),
            ws: connect,
            workspace_base,
            tls_roots: None,
            probe,
        },
    )
}

pub async fn fixture(options: FixtureOptions) -> FlyFixture {
    let fake = Fake::new(&options.token, options.path_prefix);
    let rest = MockServer::start().await;
    Mock::given(any())
        .respond_with(rest::Rest(Arc::clone(&fake)))
        .mount(&rest)
        .await;
    let (credentials, store) = credentials(&options.token);
    let provider = provider(
        credentials,
        &rest.uri(),
        Arc::new(ws::FakeWs(Arc::clone(&fake))),
        fake.base.path().to_owned(),
        options.probe,
    );
    FlyFixture {
        provider,
        fake,
        rest,
        store,
    }
}

/// The head of an upgrade or refused request.
#[derive(Debug)]
pub struct Request {
    pub method: String,
    pub target: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    /// Names are lowercase.
    pub headers: Vec<(String, String)>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn values(&self, key: &str) -> Vec<String> {
        self.query
            .iter()
            .filter(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
            .collect()
    }
}

/// Reads one request head, a byte at a time so that nothing after it is taken.
pub async fn read_request(stream: &mut (impl AsyncRead + Unpin)) -> Option<Request> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= 16 * 1024 {
            return None;
        }
        head.push(stream.read_u8().await.ok()?);
    }
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut parsed = httparse::Request::new(&mut headers);
    parsed.parse(&head).ok()?;
    let target = parsed.path?.to_owned();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    Some(Request {
        method: parsed.method?.to_owned(),
        path: path.to_owned(),
        query: url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect(),
        headers: parsed
            .headers
            .iter()
            .map(|header| {
                (
                    header.name.to_ascii_lowercase(),
                    String::from_utf8_lossy(header.value).into_owned(),
                )
            })
            .collect(),
        target,
    })
}

pub fn accept_of(request: &Request) -> String {
    let key = request.header("sec-websocket-key").unwrap_or_default();
    STANDARD.encode(Sha1::digest(format!(
        "{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
    )))
}

pub fn switching(request: &Request) -> Vec<u8> {
    format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {}\r\n\r\n",
        accept_of(request)
    )
    .into_bytes()
}

pub fn http_answer(status: u16, headers: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// One final, unmasked frame of a server.
pub fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0x80 | opcode];
    match payload.len() {
        length @ 0..=125 => frame.push(u8::try_from(length).unwrap()),
        length @ 126..=65_535 => {
            frame.push(126);
            frame.extend_from_slice(&u16::try_from(length).unwrap().to_be_bytes());
        }
        length => {
            frame.push(127);
            frame.extend_from_slice(&(length as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(payload);
    frame
}

pub fn binary(payload: &[u8]) -> Vec<u8> {
    frame(2, payload)
}

/// A binary message of the stream `id`.
pub fn stream_message(id: u8, data: &[u8]) -> Vec<u8> {
    let mut payload = vec![id];
    payload.extend_from_slice(data);
    binary(&payload)
}

pub fn close(code: u16, reason: &[u8]) -> Vec<u8> {
    let mut payload = code.to_be_bytes().to_vec();
    payload.extend_from_slice(reason);
    frame(8, &payload)
}

pub fn session_info() -> Vec<u8> {
    frame(
        1,
        br#"{"type":"session_info","session_id":"8f1c2a7e","tty":false}"#,
    )
}

/// The exit message and the close that proves it.
pub fn exit(code: u8) -> Vec<u8> {
    let mut bytes = binary(&[3, code]);
    bytes.extend(close(1000, format!("exit {code}").as_bytes()));
    bytes
}

/// One frame of a client, which has to be masked. `None` at the end of the stream.
pub async fn read_frame(stream: &mut (impl AsyncRead + Unpin)) -> Option<(u8, Vec<u8>)> {
    let first = stream.read_u8().await.ok()?;
    let second = stream.read_u8().await.ok()?;
    assert_eq!(second & 0x80, 0x80, "a client masks its frames");
    let length = match second & 0x7f {
        126 => usize::from(stream.read_u16().await.ok()?),
        127 => usize::try_from(stream.read_u64().await.ok()?).unwrap(),
        short => usize::from(short),
    };
    let mut mask = [0; 4];
    stream.read_exact(&mut mask).await.ok()?;
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload).await.ok()?;
    for (index, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[index % 4];
    }
    Some((first & 0x0f, payload))
}
