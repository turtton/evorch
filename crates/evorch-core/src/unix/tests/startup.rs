//! The handshake of a connection accepted while the core still starts.
use super::*;
use crate::startup_gate::Progress;
use crate::startup_timing::ServeClock;
use workbench_protocol::handshake::StartupStep;

const SECOND: StartupStep = StartupStep::RestoringWork {
    current: 1,
    total: 2,
};

fn progress() -> Progress {
    Progress::new(ServeClock::start(), StartupStep::PreparingRecovery)
}

struct Held {
    peer: Peer,
    stop: watch::Sender<bool>,
    server: tokio::task::JoinHandle<io::Result<()>>,
}

async fn held(f: &Fixture, name: &str, progress: &Progress) -> Held {
    let socket = f.dir.sockets().join(name);
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let stream = UnixStream::connect(&socket).await.unwrap();
    let (server_stream, _) = listener.accept().await.unwrap();
    let (stop, stopped) = watch::channel(false);
    let server = tokio::spawn(connection_during_startup(
        server_stream,
        f.backend.clone(),
        stopped,
        progress.subscribe(),
    ));
    Held {
        peer: Peer(stream),
        stop,
        server,
    }
}

fn hello(name: &str, version: ProtocolVersion) -> ClientHello {
    ClientHello {
        supported_versions: vec![version],
        required_capabilities: vec![],
        optional_capabilities: vec![],
        client_build: build(),
        client_instance_id: ClientId::new(name).unwrap(),
        desired_core: None,
        local_surface: None,
    }
}

impl Peer {
    async fn handshake_reply(&mut self) -> HandshakeReply {
        serde_json::from_slice(&payload(&mut self.0, 1024 * 1024).await.unwrap()).unwrap()
    }
    /// The next thing on the stream is its end.
    async fn closed_without_a_frame(&mut self) {
        let error = payload(&mut self.0, 1024 * 1024).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "{error}");
    }
}

#[tokio::test]
async fn a_held_handshake_reports_each_step_and_is_accepted_once_ready() {
    let mut f = Fixture::new().await;
    let progress = progress();
    let mut conn = held(&f, "steps", &progress).await;
    // The held handshake needs no host lock: another thread keeps it meanwhile.
    let (locked, holding) = oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let host = f.backend.host.clone();
    let holder = std::thread::spawn(move || {
        let _guard = host.lock().unwrap();
        locked.send(()).unwrap();
        let _ = released.recv();
    });
    holding.await.unwrap();
    conn.peer
        .send(&hello("steps", ProtocolVersion::CURRENT))
        .await;
    assert_eq!(
        conn.peer.handshake_reply().await,
        HandshakeReply::Starting(StartupStep::PreparingRecovery)
    );
    progress.set(SECOND);
    assert_eq!(
        conn.peer.handshake_reply().await,
        HandshakeReply::Starting(SECOND)
    );
    release.send(()).unwrap();
    holder.join().unwrap();
    progress.ready();
    let HandshakeReply::Accepted(server) = conn.peer.handshake_reply().await else {
        panic!("not accepted after ready");
    };
    assert_eq!(server.status.state, CoreState::Ready);
    conn.peer
        .request(
            "ping",
            RequestBody::Control(Control::Ping { nonce: Nonce(7) }),
        )
        .await;
    assert!(matches!(
        conn.peer.reply("ping").await,
        ReplyResult::Success(ReplyPayload::Pong { nonce: Nonce(7) })
    ));
    conn.stop.send(true).unwrap();
    conn.server.await.unwrap().unwrap();
    f.host.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_earlier_client_is_rejected_at_once_and_is_never_told_the_core_is_starting() {
    let mut f = Fixture::new().await;
    let progress = progress();
    let mut conn = held(&f, "earlier", &progress).await;
    let earlier = ProtocolVersion(ProtocolVersion::CURRENT.0 - 1);
    conn.peer.send(&hello("earlier", earlier)).await;
    let HandshakeReply::Rejected(rejected) = conn.peer.handshake_reply().await else {
        panic!("the first frame must be the rejection");
    };
    assert_eq!(rejected.reason, RejectReason::UnsupportedVersion);
    assert_eq!(
        rejected.recommended_action,
        RecommendedAction::UpgradeClient
    );
    conn.peer.closed_without_a_frame().await;
    conn.server.await.unwrap().unwrap();
    f.host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_held_handshake_ends_on_shutdown_failure_or_a_client_that_leaves() {
    let mut f = Fixture::new().await;
    for case in ["shutdown", "failed", "left", "spoke"] {
        let progress = progress();
        let mut conn = held(&f, case, &progress).await;
        conn.peer.send(&hello(case, ProtocolVersion::CURRENT)).await;
        assert!(matches!(
            conn.peer.handshake_reply().await,
            HandshakeReply::Starting(_)
        ));
        match case {
            "shutdown" => conn.stop.send(true).unwrap(),
            "failed" => progress.fail(),
            "spoke" => conn.peer.0.write_all(&[0]).await.unwrap(),
            _ => {
                drop(conn.peer);
                conn.server.await.unwrap().unwrap();
                continue;
            }
        }
        conn.peer.closed_without_a_frame().await;
        conn.server.await.unwrap().unwrap();
    }
    f.host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_renderer_data_hello_is_held_without_any_answer_until_ready() {
    use workbench_protocol::namespaces::browser::data::{MAGIC, PREFIX_LEN, Prefix, encode_hello};
    let mut f = Fixture::new().await;
    let progress = progress();
    let mut conn = held(&f, "renderer", &progress).await;
    conn.peer.0.write_all(&encode_hello()).await.unwrap();
    progress.set(SECOND);
    progress.ready();
    // The stream is ordered: anything sent while the core started would come
    // before this data record.
    let mut first = [0; PREFIX_LEN];
    conn.peer.0.read_exact(&mut first).await.unwrap();
    assert_eq!(first[..4], MAGIC);
    Prefix::parse(&first).unwrap();
    drop(conn.peer);
    conn.server.await.unwrap().unwrap();
    f.host.shutdown().await.unwrap();
}
