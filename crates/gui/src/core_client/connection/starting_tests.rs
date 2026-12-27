//! The connection actor against a core that is still starting, over a real
//! socket and the real launcher. Waits are on what the window shows and on what
//! the core saw; time is paused only to pass a deadline.
use std::{
    os::unix::fs::PermissionsExt,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use core_launcher::{CoreBinary, LaunchError, Launcher};
use tokio::sync::mpsc;
use workbench_client::ClientConfig;
use workbench_protocol::{
    events::{CloseReason, UiEvent},
    handshake::{BuildInfo, Capability, LocalSurface, StartupStep},
    ids::ClientId,
    namespaces::ProjectionEvent,
};

use super::serve;
use crate::core_client::{
    Action, CONNECTED, Draft, Shared, auto_reconnect,
    clean_stop::actor_core::{FakeCore, Startup},
    launch_progress::starting_text,
};

const RESTORING: StartupStep = StartupStep::RestoringWork {
    current: 1,
    total: 2,
};

struct Rig {
    dir: test_socket_dir::SplitDir,
    shared: Arc<Mutex<Shared>>,
    actions: mpsc::Sender<Action>,
    actor: Pin<Box<dyn Future<Output = ()>>>,
}

impl Rig {
    /// A window whose actor has not been polled yet, and the core it will meet.
    fn new(startup: Startup) -> (Self, FakeCore) {
        let dir = test_socket_dir::SplitDir::new();
        let core = fake_core(&dir, 7, startup);
        let identity = core_instance::ConfigIdentity::new(dir.path()).unwrap();
        // The window must never need to start a core here.
        let binary = dir.path().join("core");
        std::fs::write(&binary, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = ClientConfig::new(
            ClientId::new("starting-gui").unwrap(),
            BuildInfo {
                name: "starting".into(),
                version: "0".into(),
                revision: None,
            },
        );
        config.local_surface = Some(LocalSurface::Desktop);
        let launcher = Launcher::with_socket(
            identity,
            CoreBinary::explicit(&binary).unwrap(),
            config,
            dir.sockets().join("starting"),
        )
        .unwrap();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (actions, rx) = mpsc::channel(8);
        let actor = Box::pin(serve(
            launcher,
            rx,
            shared.clone(),
            egui::Context::default(),
        ));
        (
            Self {
                dir,
                shared,
                actions,
                actor,
            },
            core,
        )
    }

    /// Drive the actor until the window shows what `ready` asks for.
    async fn until(&mut self, ready: impl Fn(&Shared) -> bool) {
        let changed = self.shared.lock().unwrap().changed.clone();
        let shared = self.shared.clone();
        let seen = async {
            loop {
                let notified = changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if ready(&shared.lock().unwrap()) {
                    return;
                }
                notified.await;
            }
        };
        tokio::select! {
            biased;
            () = seen => {}
            () = &mut self.actor => panic!("the actor ended"),
        }
    }

    /// Drive the actor until the core saw what `ready` asks for.
    async fn core_saw(
        &mut self,
        core: &FakeCore,
        ready: impl Fn(&crate::core_client::clean_stop::actor_core::State) -> bool,
    ) {
        tokio::select! {
            biased;
            () = core.wait_for(ready) => {}
            () = &mut self.actor => panic!("the actor ended"),
        }
    }

    async fn close(mut self) {
        self.actions.send(Action::Shutdown).await.unwrap();
        (&mut self.actor).await;
    }
}

fn fake_core(dir: &test_socket_dir::SplitDir, epoch: u64, startup: Startup) -> FakeCore {
    let identity = core_instance::ConfigIdentity::new(dir.path()).unwrap();
    let core = FakeCore::start_as(
        &dir.sockets().join("starting"),
        epoch,
        Capability::IMPLEMENTED.to_vec(),
        identity.identity(),
    );
    core.state().startup = startup;
    core
}

fn covered_by(shared: &Shared, step: StartupStep) -> bool {
    shared.launch.covers(shared.projection)
        && shared.launch.headline().as_deref() == Some(starting_text(step).as_str())
}

#[tokio::test]
async fn a_core_that_never_answers_is_reported_as_possibly_older_and_still_starting() {
    let (mut rig, core) = Rig::new(Startup::Silent);
    rig.core_saw(&core, |s| s.hellos == 1).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(30)).await;
    let expected = auto_reconnect::launch_failure(&LaunchError::Unanswered);
    rig.until(|s| s.status == expected).await;
    {
        let shared = rig.shared.lock().unwrap();
        let hover = shared.status_detail.as_deref().expect("the full error");
        for text in [shared.status.as_str(), hover] {
            assert!(text.contains("older core"), "{text}");
            assert!(text.contains("version mismatch"), "{text}");
        }
        assert!(shared.launch.is_failed());
    }
    tokio::time::resume();
    rig.close().await;
}

#[tokio::test]
async fn a_first_connection_shows_each_step_on_the_splash() {
    let (mut rig, core) = Rig::new(Startup::Starting(StartupStep::PreparingRecovery));
    rig.until(|s| covered_by(s, StartupStep::PreparingRecovery))
        .await;
    assert_eq!(
        rig.shared.lock().unwrap().status,
        starting_text(StartupStep::PreparingRecovery)
    );
    core.release_startup();
    rig.until(|s| s.connected && s.status == CONNECTED).await;
    assert_eq!(core.state().hellos, 1);
    rig.close().await;
}

#[tokio::test]
async fn a_reconnect_shows_the_step_on_the_footer_and_keeps_the_conversation() {
    let (mut rig, core) = Rig::new(Startup::Ready);
    rig.until(|s| s.connected && s.status == CONNECTED).await;
    rig.shared.lock().unwrap().drafts.insert(
        "thr-1".into(),
        Draft {
            text: "unsent words".into(),
            revision: 1,
            ..Default::default()
        },
    );
    core.state().startup = Startup::Starting(RESTORING);
    rig.actions.send(Action::Reconnect).await.unwrap();
    let text = starting_text(RESTORING);
    rig.until(|s| s.status == text).await;
    {
        let shared = rig.shared.lock().unwrap();
        assert!(shared.projection > 0);
        assert!(!shared.launch.covers(shared.projection));
        assert!(!shared.connected);
        assert_eq!(shared.drafts["thr-1"].text, "unsent words");
    }
    core.release_startup();
    rig.until(|s| s.connected && s.status == CONNECTED).await;
    assert_eq!(
        rig.shared.lock().unwrap().drafts["thr-1"].text,
        "unsent words"
    );
    rig.close().await;
}

/// Another client stops the core cleanly: the window says so and only connects.
async fn stopped_by_another_client(rig: &mut Rig, core: FakeCore) {
    rig.until(|s| s.connected && s.status == CONNECTED).await;
    core.push(UiEvent::Projection(ProjectionEvent::SubscriptionClosed {
        reason: CloseReason::CoreShuttingDown,
    }));
    core.stop_after_flush();
    rig.until(|s| !s.connected && s.status == auto_reconnect::orderly_stop())
        .await;
}

#[tokio::test]
async fn a_connect_only_wait_holds_a_starting_core_past_its_first_deadline() {
    let (mut rig, first) = Rig::new(Startup::Ready);
    stopped_by_another_client(&mut rig, first).await;
    let core = fake_core(&rig.dir, 8, Startup::Starting(RESTORING));
    let text = starting_text(RESTORING);
    rig.until(|s| s.status == text).await;
    {
        let shared = rig.shared.lock().unwrap();
        assert!(!shared.launch.covers(shared.projection));
    }
    // Past the five seconds a silent core gets.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    std::future::poll_fn(|cx| {
        assert!(rig.actor.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    tokio::time::resume();
    assert_eq!(rig.shared.lock().unwrap().status, text);
    core.release_startup();
    rig.until(|s| s.connected && s.status == CONNECTED).await;
    assert_eq!(core.state().hellos, 1, "the same connection was accepted");
    rig.close().await;
}

#[tokio::test]
async fn a_starting_core_that_goes_away_leaves_no_progress_behind() {
    let (mut rig, first) = Rig::new(Startup::Ready);
    stopped_by_another_client(&mut rig, first).await;
    let core = fake_core(&rig.dir, 8, Startup::Starting(RESTORING));
    let text = starting_text(RESTORING);
    rig.until(|s| s.status == text).await;
    core.stop();
    rig.until(|s| s.status == auto_reconnect::orderly_stop())
        .await;
    assert!(!rig.shared.lock().unwrap().launch.is_core_starting());
    rig.close().await;
}
