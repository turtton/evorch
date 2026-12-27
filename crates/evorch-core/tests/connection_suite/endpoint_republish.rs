use std::sync::Arc;

use core_launcher::{CoreBinary, Launcher, Probe};
use evorch_core::{
    backend::HostBackend,
    instance::{ConfigIdentity, Instance, LaunchGuard},
    unix,
};
use tokio::sync::watch;
use workbench_client::ClientConfig;
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost};
use workbench_protocol::{handshake::BuildInfo, ids::ClientId};

struct Core {
    _dir: test_socket_dir::SplitDir,
    boot: BootstrappedHost,
    backend: Arc<HostBackend>,
    identity: ConfigIdentity,
    instance: Arc<Instance>,
    server: tokio::task::JoinHandle<()>,
    _stop: watch::Sender<bool>,
}

impl Core {
    async fn start() -> Self {
        Self::start_with(true).await
    }

    /// `republish` false publishes the booted epoch once and never follows the
    /// projection, so a test chooses when the record catches up (`catch_up`).
    async fn start_with(republish: bool) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let root = dir.path().canonicalize().unwrap();
        let boot = BootstrappedHost::open(BootstrapOptions {
            config_dir: root.clone(),
            project_root: root.clone(),
            ownership_root: dir.sockets().join("threads"),
        })
        .await
        .unwrap();
        let identity = ConfigIdentity::new(&root.join("core")).unwrap();
        let launch = LaunchGuard::acquire(&identity).unwrap();
        let instance = Arc::new(Instance::acquire(&launch, dir.sockets()).unwrap());
        drop(launch);
        let backend = Arc::new(HostBackend::new(
            boot.host.clone(),
            instance.identity.clone(),
        ));
        let listener = instance.bind().unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::UnixListener::from_std(listener).unwrap();
        let (stop, stopped) = watch::channel(false);
        let serving = backend.clone();
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(unix::connection(stream, serving.clone(), stopped.clone()));
            }
        });
        if republish {
            backend.publish_endpoint(instance.clone()).unwrap();
        } else {
            instance.publish(backend.instance_epoch()).unwrap();
        }
        Self {
            _dir: dir,
            boot,
            backend,
            identity,
            instance,
            server,
            _stop: stop,
        }
    }

    fn record_epoch(&self) -> u64 {
        self.identity.read_record().unwrap().unwrap().epoch
    }

    fn launcher(&self) -> Launcher {
        Launcher::with_socket(
            self.identity.clone(),
            CoreBinary::explicit(&std::env::current_exe().unwrap()).unwrap(),
            ClientConfig::new(
                ClientId::new("endpoint-test").unwrap(),
                BuildInfo {
                    name: "test".into(),
                    version: "1".into(),
                    revision: None,
                },
            ),
            self.instance.socket.clone(),
        )
        .unwrap()
    }

    async fn finish(mut self) {
        self.server.abort();
        self.boot.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launcher_attaches_after_the_projection_invalidates() {
    // Given: a core whose record holds the epoch it booted with.
    let core = Core::start().await;
    let booted = core.backend.instance_epoch();
    assert_eq!(core.record_epoch(), booted);
    let mut published = core.backend.endpoint_published().unwrap();

    // When: the projection invalidates, advancing the hello epoch.
    core.backend.projection.invalidate();
    let current = core.backend.instance_epoch();
    assert_ne!(current, booted);

    // Then: the record follows it, and a launcher attaches without launching.
    published.wait_for(|epoch| *epoch == current).await.unwrap();
    assert_eq!(core.record_epoch(), current);
    let client = core
        .launcher()
        .connect_or_start_observed(|stage| panic!("live core must not launch: {stage:?}"))
        .await
        .unwrap();
    assert_eq!(client.server_hello().instance_epoch.0, current);
    drop(client);
    core.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_stops_republishing_before_a_handoff() {
    // Given: a core republishing its record.
    let core = Core::start().await;
    let booted = core.backend.instance_epoch();
    let mut published = core.backend.endpoint_published().unwrap();

    // When: the core starts draining for a handoff, then invalidates.
    core.backend.close();
    core.backend.projection.invalidate();
    assert_ne!(core.backend.instance_epoch(), booted);

    // Then: the republisher ends without writing, so the record keeps the old epoch.
    assert!(published.changed().await.is_err());
    assert_eq!(core.record_epoch(), booted);
    core.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_probe_tells_a_record_that_lags_from_no_core_and_attaches_only_once_it_agrees() {
    // Given: a live core whose record still holds the epoch it booted with, while the
    // projection has invalidated and its hello says the next one. The record is written
    // by the test (there is no republisher), so the moment it catches up is the test's.
    let core = Core::start_with(false).await;
    let booted = core.backend.instance_epoch();
    core.backend.projection.invalidate();
    let current = core.backend.instance_epoch();
    assert_ne!(current, booted);
    assert_eq!(core.record_epoch(), booted);
    let within = std::time::Duration::from_secs(5);

    // When: the launcher probes without starting anything.
    // Then: the live core is reported with both epochs, nothing is attached, and the
    // connect-only answer used before this distinction still reads "none answered".
    match core.launcher().probe_existing(within).await.unwrap() {
        Probe::EpochMismatch { recorded, hello } => {
            assert_eq!((recorded, hello), (booted, current));
        }
        other => panic!(
            "a lagging record must be reported as such: {}",
            name(&other)
        ),
    }
    assert!(
        core.launcher()
            .connect_existing(within)
            .await
            .unwrap()
            .is_none()
    );

    // When: the record catches up with the same core and the same epoch.
    core.instance.publish(current).unwrap();

    // Then: the same socket is attached, at the epoch the hello and the record share.
    match core.launcher().probe_existing(within).await.unwrap() {
        Probe::Connected(connected) => {
            assert_eq!(connected.endpoint, core.instance.socket);
            assert_eq!(connected.client.server_hello().instance_epoch.0, current);
        }
        other => panic!("an agreeing record must attach: {}", name(&other)),
    }
    core.finish().await;
}

fn name(probe: &Probe) -> &'static str {
    match probe {
        Probe::Connected(_) => "connected",
        Probe::NoCore => "no core",
        Probe::EpochMismatch { .. } => "epoch mismatch",
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_probe_keeps_no_core_and_an_incompatible_core_apart_from_a_lagging_record() {
    // Given: a core whose record lags, probed by a launcher of another configuration.
    let mut core = Core::start_with(false).await;
    core.backend.projection.invalidate();
    let within = std::time::Duration::from_secs(5);
    let other =
        ConfigIdentity::new(&core._dir.path().canonicalize().unwrap().join("other")).unwrap();
    let foreign = Launcher::with_socket(
        other,
        CoreBinary::explicit(&std::env::current_exe().unwrap()).unwrap(),
        ClientConfig::new(
            ClientId::new("endpoint-test").unwrap(),
            BuildInfo {
                name: "test".into(),
                version: "1".into(),
                revision: None,
            },
        ),
        core.instance.socket.clone(),
    )
    .unwrap();

    // Then: a core of another identity is an error, not a lagging record.
    let error = foreign.probe_existing(within).await.err().unwrap();
    assert!(error.is_incompatible(), "{error}");

    // When: the owner accepts and closes before it says hello.
    core.server.abort();
    let _ = (&mut core.server).await;
    std::fs::remove_file(&core.instance.socket).unwrap();
    let listener = core_instance::bind_private_socket(&core.instance.socket).unwrap();
    let eof = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        drop(stream);
        listener
    });
    // Then: it went away during the handshake: no core.
    assert!(matches!(
        core.launcher().probe_existing(within).await.unwrap(),
        Probe::NoCore
    ));
    drop(eof.join().unwrap());

    // When: nothing listens on the socket any more.
    // Then: no core.
    assert!(matches!(
        core.launcher().probe_existing(within).await.unwrap(),
        Probe::NoCore
    ));
    core.boot.shutdown().await.unwrap();
}
