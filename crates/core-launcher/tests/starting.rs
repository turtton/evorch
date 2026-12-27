//! A core that holds the handshake while it starts, against the launcher's
//! diagnostic deadline. The core is faked in this process (it holds the real
//! lifetime lock and socket) except where the launcher must own a process.
//!
//! Timed tests run on a paused clock that only `advance` moves (see
//! [`freeze`]); every other step is awaited on what the peer did.
#![cfg(target_os = "linux")]
use core_instance::{Instance, LaunchGuard};
use core_launcher::{CrashBudget, LaunchError, LaunchStage, Launcher};
use std::{fs, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::mpsc,
};
use workbench_protocol::{
    framing::encode_frame, handshake::*, ids::CoreIdentity, wire::InstanceEpoch,
};

mod support;
use support::*;

const PREPARING: StartupStep = StartupStep::PreparingRecovery;
const RESTORING: StartupStep = StartupStep::RestoringWork {
    current: 1,
    total: 1,
};
const AFTER: Duration = Duration::from_secs(30);

/// While a blocking task runs, the paused clock does not jump ahead of the
/// socket I/O; time moves only by `tokio::time::advance`.
fn freeze() -> std::sync::mpsc::Sender<()> {
    let (hold, held) = std::sync::mpsc::channel::<()>();
    tokio::task::spawn_blocking(move || {
        let _ = held.recv();
    });
    hold
}

/// Advance the clock and let every task run on it.
async fn advance(by: Duration) {
    tokio::time::advance(by).await;
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

struct FakeCore {
    instance: Instance,
    listener: UnixListener,
    identity: CoreIdentity,
}

impl FakeCore {
    fn lifetime(r: &Rig) -> Instance {
        let launch = LaunchGuard::acquire(&r.identity()).unwrap();
        Instance::acquire(&launch, &r.runtime).unwrap()
    }
    fn bind(r: &Rig) -> Self {
        let instance = Self::lifetime(r);
        let listener = instance.bind().unwrap();
        listener.set_nonblocking(true).unwrap();
        instance.publish(1).unwrap();
        Self {
            instance,
            listener: UnixListener::from_std(listener).unwrap(),
            identity: CoreIdentity::new(r.identity().identity()).unwrap(),
        }
    }
    /// Accept the next connection and read its hello.
    async fn hello(&self) -> UnixStream {
        let (mut stream, _) = self.listener.accept().await.unwrap();
        let mut hello = vec![0; stream.read_u32().await.unwrap() as usize];
        stream.read_exact(&mut hello).await.unwrap();
        serde_json::from_slice::<ClientHello>(&hello).unwrap();
        stream
    }
    fn accepted(&self, epoch: u64) -> HandshakeReply {
        HandshakeReply::Accepted(ServerHello {
            protocol_version: ProtocolVersion::CURRENT,
            capabilities: Capability::IMPLEMENTED.to_vec(),
            server_build: BuildInfo {
                name: "fake".into(),
                version: "1".into(),
                revision: None,
            },
            core: self.identity.clone(),
            instance_epoch: InstanceEpoch(epoch),
            limits: WireLimits::default(),
            status: CoreStatus {
                tool_sandbox: ToolSandbox::Unavailable,
                state: CoreState::Ready,
                retention_reasons: vec![],
                running: ActivityCounts::default(),
            },
        })
    }
}

async fn send(stream: &mut UnixStream, reply: &HandshakeReply) {
    stream
        .write_all(&encode_frame(reply, 1024 * 1024).unwrap())
        .await
        .unwrap();
}

/// The client has not closed its end.
fn still_open(stream: &UnixStream) -> bool {
    matches!(stream.try_read(&mut [0; 1]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
}

type Stages = mpsc::UnboundedReceiver<LaunchStage>;

fn launcher(r: &Rig, after: Duration) -> Arc<Launcher> {
    Arc::new(local_launcher(r).diagnostic_after(after))
}

fn connect_or_start(
    launcher: Arc<Launcher>,
) -> (
    tokio::task::JoinHandle<Result<core_launcher::ConnectedCore, LaunchError>>,
    Stages,
) {
    let (observed, stages) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        launcher
            .connect_or_start_with_endpoint_observed(move |stage| {
                let _ = observed.send(stage);
            })
            .await
    });
    (task, stages)
}

fn connect_existing(
    launcher: Arc<Launcher>,
) -> (
    tokio::task::JoinHandle<Result<Option<core_launcher::ConnectedCore>, LaunchError>>,
    Stages,
) {
    let (observed, stages) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        launcher
            .connect_existing_observed(Duration::from_secs(5), move |stage| {
                let _ = observed.send(stage);
            })
            .await
    });
    (task, stages)
}

async fn wait_for(stages: &mut Stages, wanted: LaunchStage) {
    while stages.recv().await.expect("the launcher ended") != wanted {}
}

fn uncontrolled(r: &Rig, mode: &str) {
    fs::write(r.config.join("uncontrolled"), mode).unwrap();
}

fn crashes(r: &Rig) -> u32 {
    CrashBudget::recent_crashes(r.identity().config_dir()).unwrap()
}

// (a) Probes that never hear a startup step keep the first deadline.
#[tokio::test(start_paused = true)]
async fn repeated_probes_without_a_step_end_at_the_first_deadline() {
    let r = Rig::new();
    let _owner = FakeCore::lifetime(&r);
    let started = tokio::time::Instant::now();
    let refused = launcher(&r, AFTER).connect_or_start().await.err().unwrap();
    assert!(matches!(refused, LaunchError::NotReady), "{refused}");
    let waited = started.elapsed();
    assert!(
        waited >= AFTER && waited < AFTER + Duration::from_secs(1),
        "{waited:?}"
    );
}

// (b) An earlier core that answers says so itself.
#[tokio::test]
async fn an_answering_earlier_core_is_incompatible() {
    let r = Rig::new();
    let core = FakeCore::bind(&r);
    let (connect, _stages) = connect_or_start(launcher(&r, Duration::MAX));
    let mut stream = core.hello().await;
    let rejected = HandshakeRejected {
        reason: RejectReason::UnsupportedVersion,
        message: "no protocol version is supported by both sides".into(),
        supported_versions: vec![ProtocolVersion(1)],
        missing_capabilities: vec![],
        recommended_action: RecommendedAction::UpgradeCore,
    };
    send(&mut stream, &HandshakeReply::Rejected(rejected)).await;
    let refused = connect.await.unwrap().err().unwrap();
    assert!(refused.is_incompatible(), "{refused}");
}

// (c) An earlier core that is still starting answers nothing.
#[tokio::test(start_paused = true)]
async fn a_silent_core_is_unanswered_at_the_deadline_and_the_diagnostic_says_why() {
    let _frozen = freeze();
    let r = Rig::new();
    let core = FakeCore::bind(&r);
    let (connect, _stages) = connect_or_start(launcher(&r, AFTER));
    let stream = core.hello().await;
    advance(AFTER - Duration::from_millis(1)).await;
    assert!(!connect.is_finished() && still_open(&stream));
    advance(Duration::from_millis(2)).await;
    let refused = connect.await.unwrap().err().unwrap();
    assert!(refused.is_unanswered(), "{refused}");
    let text = refused.to_string();
    assert!(
        text.contains("older core") && text.contains("explicit version mismatch"),
        "{text}"
    );
}

// (d) A held connection that is lost restarts the whole deadline.
#[tokio::test(start_paused = true)]
async fn losing_a_held_connection_restarts_the_deadline_from_then() {
    let _frozen = freeze();
    let r = Rig::new();
    let core = FakeCore::bind(&r);
    let (connect, mut stages) = connect_or_start(launcher(&r, AFTER));
    let mut stream = core.hello().await;
    send(&mut stream, &HandshakeReply::Starting(PREPARING)).await;
    wait_for(&mut stages, LaunchStage::CoreStarting(PREPARING)).await;
    let held = Duration::from_secs(10);
    advance(held).await;
    let FakeCore {
        instance: _lifetime,
        listener,
        ..
    } = core;
    drop(listener);
    drop(stream);
    // The next stage shows that the launcher saw the end of the connection.
    wait_for(&mut stages, LaunchStage::LifetimeBusy).await;
    advance(AFTER - held + Duration::from_secs(1)).await;
    assert!(
        !connect.is_finished(),
        "the first deadline no longer counts"
    );
    advance(held).await;
    let refused = connect.await.unwrap().err().unwrap();
    assert!(matches!(refused, LaunchError::NotReady), "{refused}");
}

// (e) The launcher's own core dying while it starts is a counted crash.
#[tokio::test]
async fn an_owned_core_that_dies_while_starting_is_a_crash() {
    let r = Rig::new();
    uncontrolled(&r, "die-while-starting");
    let (connect, mut stages) = connect_or_start(launcher(&r, Duration::MAX));
    wait_for(&mut stages, LaunchStage::CoreStarting(PREPARING)).await;
    let refused = connect.await.unwrap().err().unwrap();
    assert!(matches!(refused, LaunchError::Exited(_)), "{refused}");
    assert_eq!(crashes(&r), 1);
}

// (e) Another owner dying while it starts hands the election back.
#[tokio::test]
async fn another_core_dying_while_starting_is_replaced() {
    let r = Rig::new();
    let core = FakeCore::bind(&r);
    let (connect, mut stages) = connect_or_start(launcher(&r, Duration::MAX));
    let mut stream = core.hello().await;
    send(&mut stream, &HandshakeReply::Starting(PREPARING)).await;
    wait_for(&mut stages, LaunchStage::CoreStarting(PREPARING)).await;
    uncontrolled(&r, "serve");
    // The listener first: nothing accepts once the lifetime is free.
    let FakeCore {
        instance, listener, ..
    } = core;
    drop(listener);
    drop(instance);
    drop(stream);
    let connected = connect.await.unwrap().unwrap();
    assert_eq!(connected.client.server_hello().instance_epoch.0, 1);
    assert!(
        std::iter::from_fn(|| stages.try_recv().ok())
            .any(|stage| matches!(stage, LaunchStage::Spawned(_)))
    );
}

// (f) The epoch after a held handshake is checked as before.
#[tokio::test]
async fn an_epoch_behind_the_record_after_starting_is_not_attached() {
    let r = Rig::new();
    let core = FakeCore::bind(&r);
    let (connect, _stages) = connect_or_start(launcher(&r, Duration::MAX));
    let mut stream = core.hello().await;
    send(&mut stream, &HandshakeReply::Starting(PREPARING)).await;
    send(&mut stream, &core.accepted(2)).await;
    // The client drops the connection it may not attach.
    assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
    core.instance.publish(2).unwrap();
    // A probe that read the old record may still be on its way.
    let serving = async {
        let mut kept = Vec::new();
        loop {
            let mut stream = core.hello().await;
            send(&mut stream, &core.accepted(2)).await;
            kept.push(stream);
        }
    };
    tokio::select! {
        connected = connect => {
            assert_eq!(connected.unwrap().unwrap().client.server_hello().instance_epoch.0, 2);
        }
        () = serving => {}
    }
}

// (g) No limit on a held handshake: a long silent step stays connected.
#[tokio::test(start_paused = true)]
async fn a_long_step_keeps_the_same_connection_until_it_is_accepted() {
    let _frozen = freeze();
    let r = Rig::new();
    let core = FakeCore::bind(&r);
    let (connect, mut stages) = connect_or_start(launcher(&r, AFTER));
    let mut stream = core.hello().await;
    send(&mut stream, &HandshakeReply::Starting(PREPARING)).await;
    wait_for(&mut stages, LaunchStage::CoreStarting(PREPARING)).await;
    advance(Duration::from_secs(415)).await;
    assert!(!connect.is_finished() && still_open(&stream));
    send(&mut stream, &HandshakeReply::Starting(RESTORING)).await;
    wait_for(&mut stages, LaunchStage::CoreStarting(RESTORING)).await;
    send(&mut stream, &core.accepted(1)).await;
    // The only connection this core accepted.
    connect.await.unwrap().unwrap();
}

// (h) Connect-only: the first deadline, then as long as the start takes.
#[tokio::test(start_paused = true)]
async fn a_connect_only_wait_stops_its_deadline_only_for_a_starting_core() {
    let _frozen = freeze();
    let r = Rig::new();
    let core = FakeCore::bind(&r);
    let within = Duration::from_secs(5);

    let (silent, _stages) = connect_existing(launcher(&r, AFTER));
    let stream = core.hello().await;
    advance(within - Duration::from_millis(1)).await;
    assert!(!silent.is_finished());
    advance(Duration::from_millis(2)).await;
    assert!(matches!(silent.await.unwrap(), Err(LaunchError::NotReady)));
    drop(stream);

    let (held, mut stages) = connect_existing(launcher(&r, AFTER));
    let mut stream = core.hello().await;
    send(&mut stream, &HandshakeReply::Starting(PREPARING)).await;
    wait_for(&mut stages, LaunchStage::CoreStarting(PREPARING)).await;
    advance(within * 10).await;
    assert!(!held.is_finished() && still_open(&stream));
    send(&mut stream, &core.accepted(1)).await;
    assert!(held.await.unwrap().unwrap().is_some());

    let (lost, mut stages) = connect_existing(launcher(&r, AFTER));
    let mut stream = core.hello().await;
    send(&mut stream, &HandshakeReply::Starting(PREPARING)).await;
    wait_for(&mut stages, LaunchStage::CoreStarting(PREPARING)).await;
    drop(stream);
    assert!(lost.await.unwrap().unwrap().is_none());
    // Nothing was started and nothing was counted.
    assert!(
        std::iter::from_fn(|| stages.try_recv().ok())
            .next()
            .is_none()
    );
    assert_eq!(crashes(&r), 0);
}
