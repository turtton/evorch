//! The accept task of a starting core, over real sockets and an isolated store.
use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::Notify,
};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost};
use workbench_protocol::{framing::encode_frame, handshake::*, ids::ClientId};

pub(crate) struct Client(pub(crate) UnixStream);

impl Client {
    /// Connect and send the hello of this build.
    pub(crate) async fn hello(path: &std::path::Path, name: &str) -> Self {
        let mut stream = UnixStream::connect(path).await.unwrap();
        let hello = ClientHello {
            supported_versions: vec![ProtocolVersion::CURRENT],
            required_capabilities: vec![],
            optional_capabilities: Capability::IMPLEMENTED
                .iter()
                .copied()
                .map(Into::into)
                .collect(),
            client_build: BuildInfo {
                name: "test".into(),
                version: "1".into(),
                revision: None,
            },
            client_instance_id: ClientId::new(name).unwrap(),
            desired_core: None,
            local_surface: None,
        };
        stream
            .write_all(&encode_frame(&hello, WireLimits::default().max_frame_bytes).unwrap())
            .await
            .unwrap();
        Self(stream)
    }
    /// The next handshake reply, or `None` at the end of the stream.
    pub(crate) async fn reply(&mut self) -> Option<HandshakeReply> {
        let length = match self.0.read_u32().await {
            Ok(length) => length,
            Err(error) => {
                assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "{error}");
                return None;
            }
        };
        let mut payload = vec![0; length as usize];
        self.0.read_exact(&mut payload).await.unwrap();
        Some(serde_json::from_slice(&payload).unwrap())
    }
    pub(crate) async fn starting(&mut self) {
        let reply = self.reply().await;
        assert!(
            matches!(reply, Some(HandshakeReply::Starting(_))),
            "{reply:?}"
        );
    }
}

struct Fixture {
    dir: test_socket_dir::SplitDir,
    host: BootstrappedHost,
    backend: Arc<HostBackend>,
}

impl Fixture {
    async fn new() -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let host = BootstrappedHost::open(BootstrapOptions {
            config_dir: dir.path().into(),
            project_root: dir.path().into(),
            ownership_root: dir.sockets().into(),
        })
        .await
        .unwrap();
        let backend = Arc::new(HostBackend::new(host.host.clone(), "startup-test".into()));
        Self { dir, host, backend }
    }
    fn listen(&self) -> (UnixListener, PathBuf) {
        let path = self.dir.sockets().join("startup.sock");
        (UnixListener::bind(&path).unwrap(), path)
    }
}

fn progress() -> Progress {
    Progress::new(ServeClock::start(), StartupStep::PreparingRecovery)
}

#[tokio::test]
async fn clients_that_left_free_their_place_under_the_connection_limit() {
    let mut f = Fixture::new().await;
    let progress = progress();
    let (listener, path) = f.listen();
    let early = EarlyAccept::start(listener, f.backend.clone(), progress.subscribe());
    for i in 0..CONNECTION_LIMIT + 6 {
        let mut client = Client::hello(&path, &format!("leaving-{i}")).await;
        client.starting().await;
        // The end of the stream says the held connection has finished.
        client.0.shutdown().await.unwrap();
        assert_eq!(client.reply().await, None);
    }
    Client::hello(&path, "after").await.starting().await;
    early.abort().await;
    assert_eq!(Arc::strong_count(&f.backend), 1);
    f.host.shutdown().await.unwrap();
}

/// Fails the first accept, and panics the accept task when told to.
struct Scripted {
    inner: UnixListener,
    fail_first: AtomicBool,
    panic: Arc<Notify>,
    panicking: std::sync::Mutex<Option<oneshot::Sender<()>>>,
}
impl Listener for Scripted {
    async fn accept(&self) -> io::Result<(UnixStream, tokio::net::unix::SocketAddr)> {
        if self.fail_first.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other("accept fault"));
        }
        tokio::select! {
            () = self.panic.notified() => {
                let _ = self.panicking.lock().unwrap().take().unwrap().send(());
                panic!("injected accept panic")
            }
            accepted = self.inner.accept() => accepted,
        }
    }
}

#[tokio::test]
async fn a_failed_accept_is_retried_and_a_lost_accept_task_ends_every_connection() {
    let mut f = Fixture::new().await;
    let progress = progress();
    let (inner, path) = f.listen();
    let panic = Arc::new(Notify::new());
    let (panicking, panicked) = oneshot::channel();
    let early = start_on(
        Scripted {
            inner,
            fail_first: AtomicBool::new(true),
            panic: panic.clone(),
            panicking: std::sync::Mutex::new(Some(panicking)),
        },
        f.backend.clone(),
        progress.subscribe(),
    );
    let mut client = Client::hello(&path, "held").await;
    client.starting().await;
    panic.notify_one();
    // Sent from the accept task's last run: the held connection has not run since.
    panicked.await.unwrap();
    assert_eq!(
        early.finish().await.err(),
        Some(StartupAcceptError::Panicked)
    );
    // Gone by the time `finish` returns, not merely told to stop.
    assert_eq!(Arc::strong_count(&f.backend), 1);
    assert_eq!(client.reply().await, None);
    f.host.shutdown().await.unwrap();
}
