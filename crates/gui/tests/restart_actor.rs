//! The desktop actor against a core over a real Unix socket: after the core's
//! own evidence of a planned restart the lost connection is waited out
//! connect-only and the successor's session is rebuilt; a lost connection
//! without that evidence (and without the core's goodbye) asks the launcher once,
//! within the shared crash budget, and nothing is ever resent.
//!
//! Real sockets and real time throughout: no paused clock. Every wait is on an
//! event (the state the actor published); nextest owns hang detection.
#![cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]

#[path = "../../evorch/tests/restart_admin/fake_core.rs"]
mod fake_core;

use core_launcher::{CoreBinary, Launcher};
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use fake_core::*;
use gui::core_client::{
    CoreClientScreen, Shared,
    connection::{Action, serve},
    features::{FeatureView, Selection},
};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;
use workbench_client::ClientConfig;
use workbench_protocol::{
    handshake::{BuildInfo, Capability, LocalSurface},
    ids::{ClientId, RestartId},
    namespaces::lifecycle::{
        RestartPhase,
        restart::{RestartCommand, RestartRequest},
    },
    wire::InstanceEpoch,
};

struct World {
    config: tempfile::TempDir,
    _sockets: tempfile::TempDir,
    socket: PathBuf,
    marker: PathBuf,
    binary: PathBuf,
    identity: String,
}

fn world() -> World {
    world_with(false).0
}

/// A world whose core directory is held the way a running core holds it: its lifetime
/// lock is taken, so a launcher never finds the core dead and starts none, and the
/// endpoint record is the owner's to write (`Instance::publish`, once a socket exists).
fn owned_world() -> (World, core_instance::Instance) {
    let (world, owner) = world_with(true);
    (world, owner.unwrap())
}

fn world_with(owned: bool) -> (World, Option<core_instance::Instance>) {
    let config = tempfile::tempdir().unwrap();
    let sockets = tempfile::Builder::new()
        .prefix("ga")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(
        sockets.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let owner = owned.then(|| {
        let identity = core_instance::ConfigIdentity::new(config.path()).unwrap();
        let launch = core_instance::LaunchGuard::acquire(&identity).unwrap();
        core_instance::Instance::acquire(&launch, &std::fs::canonicalize(sockets.path()).unwrap())
            .unwrap()
    });
    let socket = owner.as_ref().map_or_else(
        || std::fs::canonicalize(sockets.path()).unwrap().join("s"),
        |owner| owner.socket.clone(),
    );
    let marker = std::fs::canonicalize(sockets.path())
        .unwrap()
        .join("core-was-started");
    // A core binary that records that it was ever run: it must not be.
    let binary = std::fs::canonicalize(sockets.path()).unwrap().join("core");
    std::fs::write(
        &binary,
        format!("#!/bin/sh\necho started >> '{}'\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let identity = core_instance::ConfigIdentity::new(config.path())
        .unwrap()
        .identity()
        .to_owned();
    (
        World {
            config,
            _sockets: sockets,
            socket,
            marker,
            binary,
            identity,
        },
        owner,
    )
}

fn capabilities() -> Vec<Capability> {
    let mut all = Capability::IMPLEMENTED.to_vec();
    if !all.contains(&Capability::SafeRestart) {
        all.push(Capability::SafeRestart);
    }
    all
}

impl World {
    fn core(&self, epoch: u64) -> FakeCore {
        FakeCore::start_as(&self.socket, epoch, capabilities(), &self.identity)
    }

    fn launcher(&self) -> Launcher {
        let mut client = ClientConfig::new(
            ClientId::new("gui-test").unwrap(),
            BuildInfo {
                name: "evorch-gui".into(),
                version: "0".into(),
                revision: None,
            },
        );
        client.local_surface = Some(LocalSurface::Desktop);
        Launcher::with_socket(
            core_instance::ConfigIdentity::new(self.config.path()).unwrap(),
            CoreBinary::explicit(&self.binary).unwrap(),
            client,
            self.socket.clone(),
        )
        .unwrap()
    }
}

struct Gui {
    shared: Arc<Mutex<Shared>>,
    actions: mpsc::Sender<Action>,
    actor: tokio::task::JoinHandle<()>,
}

impl Gui {
    fn start(launcher: Launcher) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (actions, rx) = mpsc::channel(32);
        let actor = tokio::spawn(serve(
            launcher,
            rx,
            shared.clone(),
            egui::Context::default(),
        ));
        Self {
            shared,
            actions,
            actor,
        }
    }

    /// Wait until `ready` holds of what the actor published.
    async fn until(&self, ready: impl Fn(&Shared) -> bool) {
        let changed = self.shared.lock().unwrap().changed.clone();
        loop {
            let notified = changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if ready(&self.shared.lock().unwrap()) {
                return;
            }
            notified.await;
        }
    }

    /// One UI pass: what the features ask for goes to the actor, as the window would.
    async fn pass(&self) {
        let frame = {
            let mut state = self.shared.lock().unwrap();
            let Shared {
                features,
                cache,
                capabilities,
                connected,
                ..
            } = &mut *state;
            features.maintain_minimized(FeatureView {
                reads_held: false,
                connected: *connected,
                capabilities,
                cache,
                selection: &Selection::default(),
            })
        };
        for action in frame.actions {
            self.actions.send(Action::Feature(action)).await.unwrap();
        }
    }

    fn epoch(shared: &Shared) -> Option<u64> {
        shared
            .connected
            .then(|| shared.cache.cursor().map(|c| c.core_epoch.get()))
            .flatten()
    }
}

fn lifecycle_screen(gui: &Gui) -> Harness<'static, CoreClientScreen> {
    let screen = CoreClientScreen::new(gui.shared.clone(), gui.actions.clone(), None, None);
    let mut window = Harness::builder()
        // egui_dock 0.23 draws its separators as unnamed splitters.
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .with_size(egui::vec2(960.0, 600.0))
        .build_ui_state(|ui, screen: &mut CoreClientScreen| screen.ui(ui), screen);
    gui::theme::style::install_preset(&window.ctx, gui::theme::style::ThemePreset::Graphite);
    window.run_steps(3);
    window.get_by_label("⚙").click();
    window.run_steps(3);
    window.get_by_label("Restart · Stop · Update…").click();
    window.run_steps(3);
    window
}

async fn until_lifecycle_view(gui: &Gui, window: &mut Harness<'_, CoreClientScreen>, text: &str) {
    let changed = gui.shared.lock().unwrap().changed.clone();
    loop {
        let notified = changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        window.run_steps(3);
        if window.query_by_label_contains(text).is_some() {
            return;
        }
        notified.await;
    }
}

#[tokio::test]
async fn a_lost_stop_result_reopens_the_dismissed_lifecycle_modal() {
    let world = world();
    let core = world.core(7);
    let gui = Gui::start(world.launcher());
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    let mut window = lifecycle_screen(&gui);
    assert!(core.restart_commands().is_empty());

    window.get_by_label("Stop tab").click();
    window.run_steps(3);
    window.get_by_label("Confirm core stop").click();
    window.run_steps(3);
    window.get_by_label("Close").click();
    window.run_steps(3);
    assert!(window.query_by_label("Core").is_none());
    core.wait_for(|s| !s.operations.is_empty()).await;
    assert!(matches!(
        core.restart_commands().as_slice(),
        [RestartCommand::Request(RestartRequest::CleanStop(request))]
            if request.confirmed && request.expected_core_epoch == InstanceEpoch(7)
    ));
    core.stop_by_ref();
    gui.until(|s| !s.connected && s.status.contains("connection is paused"))
        .await;
    window.run_steps(3);
    window.get_by_label("Core");
    window.get_by_label(
        "Clean-stop result unconfirmed. No request was resent and no core was started.",
    );
    window.get_by_label("Restart tab").click();
    window.run_steps(3);
    window.get_by_label("Connect to the core to use Restart or Stop.");
    assert_eq!(core.restart_commands().len(), 1);
    assert!(!world.marker.exists());
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
}

#[tokio::test]
async fn the_lifecycle_modal_survives_a_planned_reconnect_but_the_stop_refusal_does_not() {
    use workbench_protocol::{ErrorCode, RetryAdvice, WorkbenchError};

    let world = world();
    let predecessor = world.core(7);
    predecessor.state().on_request = OnRequest::Reject(WorkbenchError::new(
        ErrorCode::UnsupportedCapability,
        "injected stop refusal",
        RetryAdvice::Never,
    ));
    let gui = Gui::start(world.launcher());
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    let mut window = lifecycle_screen(&gui);
    window.get_by_label("Stop tab").click();
    window.run_steps(3);
    window.get_by_label("Confirm core stop").click();
    until_lifecycle_view(&gui, &mut window, "Clean stop refused:").await;
    assert_eq!(predecessor.restart_commands().len(), 1);
    announce_restart(&gui, &predecessor).await;
    predecessor.stop();
    gui.until(|s| s.status.contains("Restarting")).await;
    window.run_steps(3);
    window.get_by_label("Core");

    let successor = world.core(8);
    gui.until(|s| Gui::epoch(s) == Some(8)).await;
    window.run_steps(3);
    window.get_by_label("Core");
    assert!(
        window
            .query_by_label_contains("Clean stop refused:")
            .is_none()
    );
    assert!(
        !window
            .get_by_label("Confirm core stop")
            .accesskit_node()
            .is_disabled()
    );
    window.get_by_label("Restart tab").click();
    until_lifecycle_view(&gui, &mut window, "Status: Running").await;
    assert!(successor.restart_commands().is_empty());
    assert!(!world.marker.exists());
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    successor.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_the_cores_own_restart_evidence_the_successor_is_waited_for_and_no_core_is_started() {
    {
        let world = world();
        let predecessor = world.core(7);
        let gui = Gui::start(world.launcher());
        gui.until(|s| Gui::epoch(s) == Some(7)).await;
        gui.pass().await;
        predecessor.state().restart_id = Some(RestartId::new("restart-1").unwrap());
        predecessor.set_phase(RestartPhase::Capturing);
        // The status the core serves is what makes it evidence; read it as the window does.
        let changed = gui.shared.lock().unwrap().changed.clone();
        loop {
            // Registered before the check, so a change in between is not missed.
            let notified = changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            gui.pass().await;
            let seen = gui
                .shared
                .lock()
                .unwrap()
                .features
                .planned_restart(InstanceEpoch(7), std::time::Instant::now())
                .is_some();
            if seen {
                break;
            }
            notified.await;
        }
        predecessor.stop();
        gui.until(|s| s.status.contains("Restarting")).await;
        let successor = world.core(8);
        gui.until(|s| Gui::epoch(s) == Some(8)).await;
        assert!(
            !world.marker.exists(),
            "the wait is connect-only: no core was started"
        );
        assert!(
            successor.commands().is_empty(),
            "nothing is resent to the successor: {:?}",
            successor.commands()
        );
        let evidence = gui
            .shared
            .lock()
            .unwrap()
            .features
            .planned_restart(InstanceEpoch(8), std::time::Instant::now());
        assert!(evidence.is_none(), "a new session starts from nothing");
        gui.actions.send(Action::Shutdown).await.unwrap();
        gui.actor.await.unwrap();
        successor.stop();
    }
}

/// How many times the core binary was started: it appends a line when run.
fn starts(world: &World) -> usize {
    std::fs::read_to_string(&world.marker).map_or(0, |text| text.lines().count())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abnormal_loss_attempts_one_start_then_recovers_connect_only_without_input() {
    let world = world();
    let first = world.core(7);
    let gui = Gui::start(world.launcher());
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    first.stop();
    gui.until(|s| {
        s.status_detail
            .as_deref()
            .is_some_and(|e| e.contains("core exited"))
    })
    .await;
    assert_eq!(starts(&world), 1, "one automatic start, no more");
    let config = core_instance::ConfigIdentity::new(world.config.path()).unwrap();
    assert_eq!(
        core_launcher::CrashBudget::recent_crashes(config.config_dir()).unwrap(),
        1
    );
    let second = world.core(8);
    gui.until(|s| Gui::epoch(s) == Some(8)).await;
    assert_eq!(
        starts(&world),
        1,
        "recovery only joins the externally started core"
    );
    assert!(gui.shared.lock().unwrap().status_detail.is_none());
    assert!(second.commands().is_empty());
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    second.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exhausted_budget_keeps_its_hover_reason_and_recovers_without_starting() {
    {
        let world = world();
        // Three crashes already on record for this config directory.
        let config = core_instance::ConfigIdentity::new(world.config.path()).unwrap();
        let ledger = world.config.path().join(".evorch-core.crash-budget");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        std::fs::write(
            &ledger,
            format!(r#"{{"version":1,"crashes_ms":[{now},{now},{now}]}}"#),
        )
        .unwrap();
        std::fs::set_permissions(&ledger, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let first = world.core(7);
        let gui = Gui::start(world.launcher());
        gui.until(|s| Gui::epoch(s) == Some(7)).await;
        first.stop();
        gui.until(|s| {
            s.status_detail
                .as_deref()
                .is_some_and(|e| e.contains("3 core crashes"))
        })
        .await;
        {
            let state = gui.shared.lock().unwrap();
            assert!(
                !state.status.contains("3 core crashes"),
                "details are hover-only"
            );
        }
        let second = world.core(8);
        gui.until(|s| Gui::epoch(s) == Some(8)).await;
        assert_eq!(
            starts(&world),
            0,
            "connect-only ignores no budget: it starts nothing"
        );
        assert_eq!(
            core_launcher::CrashBudget::recent_crashes(config.config_dir()).unwrap(),
            3
        );
        second.stop();
        gui.actions.send(Action::Shutdown).await.unwrap();
        gui.actor.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_goodbye_and_the_end_of_the_stream_arriving_together_is_still_a_goodbye() {
    // The actor's select may see the close first; the goodbye is already queued.
    // Repeated so that either order is taken, each time against a new core.
    for _ in 0..24 {
        {
            let world = world();
            let core = world.core(7);
            let gui = Gui::start(world.launcher());
            gui.until(|s| Gui::epoch(s) == Some(7)).await;
            // Match shutdown order: prevent new sessions before sending the goodbye.
            core.stop_admitting();
            core.push(workbench_protocol::events::UiEvent::Projection(
                workbench_protocol::namespaces::ProjectionEvent::SubscriptionClosed {
                    reason: workbench_protocol::events::CloseReason::CoreShuttingDown,
                },
            ));
            core.stop_after_flush();
            gui.until(|s| s.status.contains("announced its shutdown"))
                .await;
            assert_eq!(
                core.state().subscribes.len(),
                1,
                "goodbye must not resubscribe"
            );
            assert_eq!(starts(&world), 0, "a goodbye is not a crash");
            gui.actions.send(Action::Shutdown).await.unwrap();
            gui.actor.await.unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_goodbye_read_while_the_snapshot_is_paged_is_still_a_goodbye() {
    {
        let world = world();
        let core = world.core(7);
        core.state().hold_snapshot_page = true;
        let gui = Gui::start(world.launcher());
        // The actor has asked for the second page, so it holds its subscription and
        // is inside the snapshot paging. (The subscribe being recorded is not
        // enough: its reply may not have been read yet.)
        core.wait_for(|s| {
            s.seen.iter().any(|seen| {
                matches!(
                    seen.body,
                    workbench_protocol::envelope::RequestBody::Query(
                        workbench_protocol::queries::Query::Projection(
                            workbench_protocol::namespaces::projection::ProjectionQuery::ReadSnapshot(_)
                        )
                    )
                )
            })
        })
        .await;
        // Keep the paged subscription alive, but prevent a reconnect on goodbye.
        core.stop_admitting();
        core.push(workbench_protocol::events::UiEvent::Projection(
            workbench_protocol::namespaces::ProjectionEvent::SubscriptionClosed {
                reason: workbench_protocol::events::CloseReason::CoreShuttingDown,
            },
        ));
        core.stop_after_flush();
        gui.until(|s| s.status.contains("announced its shutdown"))
            .await;
        assert_eq!(
            core.state().subscribes.len(),
            1,
            "goodbye must not resubscribe"
        );
        assert_eq!(
            starts(&world),
            0,
            "a goodbye read while paging is not a crash"
        );
        gui.actions.send(Action::Shutdown).await.unwrap();
        gui.actor.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_core_that_said_goodbye_is_not_started_again() {
    {
        let world = world();
        let first = world.core(7);
        let gui = Gui::start(world.launcher());
        gui.until(|s| Gui::epoch(s) == Some(7)).await;
        // Match the real shutdown order: stop admitting clients while the
        // established connection can still deliver its goodbye.
        std::fs::remove_file(&world.socket).unwrap();
        first.push(workbench_protocol::events::UiEvent::Projection(
            workbench_protocol::namespaces::ProjectionEvent::SubscriptionClosed {
                reason: workbench_protocol::events::CloseReason::CoreShuttingDown,
            },
        ));
        gui.until(|s| s.status.contains("announced its shutdown"))
            .await;
        first.stop_after_flush();
        gui.actions.send(Action::Shutdown).await.unwrap();
        gui.actor.await.unwrap();
        assert_eq!(first.state().subscribes.len(), 1, "no resync on goodbye");
        assert_eq!(starts(&world), 0, "an orderly stop is not restarted");
    }
}

/// The core's own notice that this subscriber fell behind: the end of the
/// subscription, with a new snapshot as the way on.
fn slow_subscriber() -> workbench_protocol::events::UiEvent {
    workbench_protocol::events::UiEvent::Projection(
        workbench_protocol::namespaces::ProjectionEvent::ResyncRequired {
            reason: workbench_protocol::events::ResyncReason::SlowSubscriber,
        },
    )
}

fn read_a_snapshot_page(state: &fake_core::State) -> bool {
    state.seen.iter().any(|seen| {
        matches!(
            seen.body,
            workbench_protocol::envelope::RequestBody::Query(
                workbench_protocol::queries::Query::Projection(
                    workbench_protocol::namespaces::projection::ProjectionQuery::ReadSnapshot(_)
                )
            )
        )
    })
}

/// The lines `gui.log` would hold for a resync (`stage="resync"`), as the actor wrote them.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn count(&self, needle: &str) -> usize {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|line| line.contains(needle))
            .count()
    }

    fn resync_lines(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|line| line.contains("event=\"resubscribe_accepted\""))
            .map(str::to_owned)
            .collect()
    }

    /// The lines that name the epoch a subscription was ended by: the key that matches the
    /// core's own `previous_epoch` line.
    fn ended_epochs(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|line| line.contains("the core ended the subscription"))
            .map(|line| field(line, "ended_epoch"))
            .collect()
    }

    /// How many times the actor went into a pause before reading the session again.
    fn pauses(&self) -> usize {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|line| line.contains("event=\"pause\""))
            .count()
    }

    /// A read of the session failed and the connection is dealt with as before.
    fn rebuild_failed(&self) -> bool {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .any(|line| line.contains("could not rebuild the core session"))
    }

    /// The re-reads that ended in yet another one.
    fn retries(&self) -> Vec<String> {
        self.with_outcome("ended")
    }

    /// The re-read that installed the session; it carries the time of the whole episode.
    fn installed(&self) -> Vec<String> {
        self.with_outcome("installed")
    }

    fn with_outcome(&self, outcome: &str) -> Vec<String> {
        self.resync_lines()
            .into_iter()
            .filter(|line| line.contains(&format!("outcome=\"{outcome}\"")))
            .collect()
    }
}

fn field(line: &str, name: &str) -> String {
    let start = line
        .find(&format!("{name}="))
        .unwrap_or_else(|| panic!("no {name} in {line}"))
        + name.len()
        + 1;
    line[start..]
        .split_whitespace()
        .next()
        .unwrap()
        .trim_matches('"')
        .to_owned()
}

impl Gui {
    fn start_logged(launcher: Launcher) -> (Self, Log) {
        use tracing::instrument::WithSubscriber;
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.clone())
            .finish();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (actions, rx) = mpsc::channel(32);
        let actor = tokio::spawn(
            serve(launcher, rx, shared.clone(), egui::Context::default())
                .with_subscriber(subscriber),
        );
        (
            Self {
                shared,
                actions,
                actor,
            },
            log,
        )
    }
}

/// What the core saw of the connections and subscriptions a window made: the wire side of
/// "the same connection".
fn assert_one_connection(core: &FakeCore, world: &World, subscriptions: usize) {
    let state = core.state();
    assert_eq!(state.handshakes, 1, "no second connection, probe included");
    assert!(
        state.subscribes.iter().all(|(conn, ..)| *conn == 1),
        "{:?}",
        state.subscribes
    );
    assert_eq!(state.subscribes.len(), subscriptions);
    let mut ids: Vec<_> = state.started.iter().map(|(_, id)| id.clone()).collect();
    ids.sort_by_key(ToString::to_string);
    ids.dedup();
    assert_eq!(ids.len(), subscriptions, "a new subscription each time");
    assert!(
        state.seen.iter().all(|seen| !matches!(
            &seen.body,
            workbench_protocol::envelope::RequestBody::Control(
                workbench_protocol::envelope::Control::Subscribe(subscribe)
            ) if subscribe.after.is_some()
        )),
        "every read starts from a snapshot"
    );
    drop(state);
    assert_eq!(starts(world), 0, "nothing was started");
    let config = core_instance::ConfigIdentity::new(world.config.path()).unwrap();
    assert_eq!(
        core_launcher::CrashBudget::recent_crashes(config.config_dir()).unwrap(),
        0,
        "a resync is not a crash"
    );
}

fn page_limits(state: &fake_core::State) -> Vec<u32> {
    state
        .seen
        .iter()
        .filter_map(|seen| match &seen.body {
            workbench_protocol::envelope::RequestBody::Query(
                workbench_protocol::queries::Query::Projection(
                    workbench_protocol::namespaces::projection::ProjectionQuery::ReadSnapshot(read),
                ),
            ) => Some(read.page.limit),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ended_subscription_read_while_the_snapshot_is_paged_is_read_again_on_the_same_connection()
 {
    // No `orderly`, no closed connection: the core only ended the subscription while the
    // snapshot was being read, twice in a row. The connection is the same throughout, and
    // the session that is shown at last is the cut of the last subscription alone.
    let world = world();
    let core = world.core(7);
    {
        let mut state = core.state();
        state.items_per_page = 2;
        state.snapshot_continuations = 2;
        state.park_snapshot_pages = true;
    }
    let (gui, log) = Gui::start_logged(world.launcher());
    core.wait_for(|s| s.parked_pages.len() == 1).await;
    core.push(slow_subscriber());
    core.wait_for(|s| s.parked_pages.len() == 2).await;
    core.push(slow_subscriber());
    core.wait_for(|s| s.parked_pages.len() == 3).await;
    // The first two pages are late answers of subscriptions that are over.
    core.state().park_snapshot_pages = false;
    core.release_snapshot_pages();
    gui.until(|s| s.connected && s.cache.threads.len() == 6)
        .await;
    {
        let shared = gui.shared.lock().unwrap();
        let mut threads: Vec<_> = shared.cache.threads.keys().cloned().collect();
        threads.sort();
        assert_eq!(
            threads,
            [
                "snap-3-p0-i0",
                "snap-3-p0-i1",
                "snap-3-p1-i0",
                "snap-3-p1-i1",
                "snap-3-p2-i0",
                "snap-3-p2-i1"
            ],
            "the cut of the last subscription, whole, and nothing of the others"
        );
        assert_eq!(shared.status, "Connected");
    }
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    assert_one_connection(&core, &world, 3);
    assert_eq!(
        page_limits(&core.state()),
        [200, 200, 200, 200],
        "the pages after the first ask for the most the protocol allows"
    );
    // Three subscriptions: the first read is not a re-read, the two after it are, and each
    // is one line.
    assert_eq!(log.resync_lines().len(), 2, "{:#?}", log.resync_lines());
    let retries = log.retries();
    assert_eq!(retries.len(), 1, "{retries:#?}");
    assert_eq!(field(&retries[0], "reason"), "core_slow_subscriber");
    assert_eq!(field(&retries[0], "ended_by"), "core_slow_subscriber");
    assert_eq!(field(&retries[0], "ended_during"), "snapshot");
    assert_eq!(field(&retries[0], "attempt"), "1");
    assert_eq!(field(&retries[0], "pages"), "1");
    assert_eq!(field(&retries[0], "buffer_events"), "0");
    assert_eq!(field(&retries[0], "delay_ms"), "0", "the first is at once");
    assert!(
        !retries[0].contains("episode_ms"),
        "not installed: {}",
        retries[0]
    );
    let installed = log.installed();
    assert_eq!(installed.len(), 1, "{installed:#?}");
    assert_eq!(field(&installed[0], "reason"), "core_slow_subscriber");
    assert_eq!(field(&installed[0], "attempt"), "2");
    assert_eq!(field(&installed[0], "pages"), "3");
    assert_ne!(field(&installed[0], "delay_ms"), "0", "then a pause");
    assert!(field(&installed[0], "episode_ms").parse::<u64>().is_ok());
    core.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_cause_of_a_re_read_is_one_more_subscription_on_the_same_connection_and_one_log_line()
{
    // (what makes the first read give up, the reason id it is logged under)
    for case in ["core", "events", "bytes", "refused", "session"] {
        let world = world();
        let core = world.core(7);
        {
            let mut state = core.state();
            state.items_per_page = 1;
            state.snapshot_continuations = 1;
            state.park_snapshot_pages = case != "refused" && case != "session";
            state.refuse_snapshot_pages = usize::from(case == "refused");
        }
        let (gui, log) = Gui::start_logged(world.launcher());
        let (reason, buffer_events, expected_pages) = match case {
            "core" => {
                core.wait_for(|s| s.parked_pages.len() == 1).await;
                core.push(workbench_protocol::events::UiEvent::Projection(
                    workbench_protocol::namespaces::ProjectionEvent::ResyncRequired {
                        reason: workbench_protocol::events::ResyncReason::EpochChanged,
                    },
                ));
                ("core_epoch_changed", "0".to_owned(), "1")
            }
            "events" => {
                core.wait_for(|s| s.parked_pages.len() == 1).await;
                // 256 fit, the 257th does not.
                for _ in 0..257 {
                    core.push(workbench_protocol::events::UiEvent::Lifecycle(
                        workbench_protocol::namespaces::LifecycleEvent::AdminChanged {
                            revision: workbench_protocol::wire::Revision(2),
                            restarting: false,
                        },
                    ));
                }
                ("buffer_events", "257".to_owned(), "1")
            }
            "bytes" => {
                core.wait_for(|s| s.parked_pages.len() == 1).await;
                let text = "x".repeat(16 * 1024);
                for index in 0..200 {
                    core.push(message_committed(index, &text));
                }
                ("buffer_bytes", String::new(), "1")
            }
            "refused" => ("read_snapshot", "0".to_owned(), "1"),
            _ => {
                gui.until(|s| Gui::epoch(s) == Some(7)).await;
                core.state().park_snapshot_pages = false;
                core.push(slow_subscriber());
                ("core_slow_subscriber", "0".to_owned(), "0")
            }
        };
        // The re-read subscription's page is parked too; let it through.
        core.wait_for(|s| s.subscribes.len() >= 2).await;
        core.state().park_snapshot_pages = false;
        core.release_snapshot_pages();
        let thread = if case == "session" {
            "snap-2-p0-i0"
        } else {
            "snap-2-p1-i0"
        };
        gui.until(|s| s.connected && s.cache.threads.contains_key(thread))
            .await;
        gui.actions.send(Action::Shutdown).await.unwrap();
        gui.actor.await.unwrap();
        assert_one_connection(&core, &world, 2);
        // One more subscription on the wire, one line: the re-read that installed.
        let lines = log.resync_lines();
        assert_eq!(lines.len(), 1, "{case}: {lines:#?}");
        let installed = log.installed();
        assert_eq!(installed.len(), 1, "{case}: {installed:#?}");
        assert_eq!(field(&installed[0], "reason"), reason, "{case}");
        assert_eq!(field(&installed[0], "attempt"), "1");
        assert!(field(&installed[0], "episode_ms").parse::<u64>().is_ok());
        // What the read that ended had taken is on the same line.
        assert_eq!(field(&installed[0], "from_pages"), expected_pages, "{case}");
        if case == "bytes" {
            let bytes: usize = field(&installed[0], "from_buffer_bytes").parse().unwrap();
            let events: usize = field(&installed[0], "from_buffer_events").parse().unwrap();
            assert!(
                bytes > 2 * 1024 * 1024 && events < 256,
                "{case}: {events} {bytes}"
            );
        } else if case == "events" {
            assert_eq!(field(&installed[0], "from_buffer_events"), buffer_events);
        }
        for line in log.resync_lines() {
            assert!(
                !line.contains("snap-") && !line.contains("xxxx"),
                "ids and numbers only: {line}"
            );
        }
        core.stop();
    }
}

fn message_committed(index: u64, text: &str) -> workbench_protocol::events::UiEvent {
    workbench_protocol::events::UiEvent::Conversation(
        workbench_protocol::namespaces::ConversationEvent::MessageCommitted {
            message: serde_json::from_value(serde_json::json!({
                "thread": "t",
                "run": "r",
                "index": index.to_string(),
                "role": "assistant",
                "content": {"type": "inline", "payload": {"text": text}},
            }))
            .unwrap(),
        },
    )
}

/// The core announces a restart and the window has read it, as it does in a session.
async fn announce_restart(gui: &Gui, predecessor: &FakeCore) {
    predecessor.state().restart_id = Some(RestartId::new("restart-1").unwrap());
    predecessor.set_phase(RestartPhase::Capturing);
    // The status the core serves is what makes it evidence; read it as the window does.
    let changed = gui.shared.lock().unwrap().changed.clone();
    loop {
        let notified = changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        gui.pass().await;
        let seen = gui
            .shared
            .lock()
            .unwrap()
            .features
            .planned_restart(InstanceEpoch(7), std::time::Instant::now())
            .is_some();
        if seen {
            break;
        }
        notified.await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resync_notice_read_while_a_restart_is_planned_is_left_to_the_restart_wait() {
    // With the restart announced, the notice is not another read on a connection the core
    // is leaving: that is the restart wait's, which is connect-only.
    let world = world();
    let predecessor = world.core(7);
    let gui = Gui::start(world.launcher());
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    gui.pass().await;
    announce_restart(&gui, &predecessor).await;
    predecessor.push(slow_subscriber());
    predecessor.wait_for(|s| s.handshakes >= 2).await;
    {
        let state = predecessor.state();
        assert_eq!(
            state
                .subscribes
                .iter()
                .filter(|(conn, ..)| *conn == 1)
                .count(),
            1,
            "no further read on the first connection: {:?}",
            state.subscribes
        );
    }
    assert_eq!(starts(&world), 0, "the restart wait is connect-only");
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    predecessor.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_on_screen_stays_as_it_was_until_the_new_cut_is_complete() {
    let world = world();
    let core = world.core(7);
    {
        let mut state = core.state();
        state.items_per_page = 1;
        state.snapshot_continuations = 1;
    }
    let gui = Gui::start(world.launcher());
    gui.until(|s| s.connected && s.cache.threads.contains_key("snap-1-p1-i0"))
        .await;
    let preview = || workbench_protocol::namespaces::conversation::ComposingPreview {
        text: Some("half a sentence".into()),
        reasoning: Some(
            workbench_protocol::namespaces::conversation::ReasoningPreview {
                text: "weighing it".into(),
                truncated: false,
            },
        ),
        tools: vec![
            workbench_protocol::namespaces::conversation::PreparingTool {
                index: 0,
                call_id: Some("call".into()),
                name: "shell".into(),
                received_bytes: workbench_protocol::wire::ReceivedBytes(3),
                arguments_tail: "{\"c".into(),
            },
        ],
    };
    let thread = workbench_protocol::ids::ThreadId::new("t").unwrap();
    let run = workbench_protocol::ids::RunId::new("r").unwrap();
    core.push(workbench_protocol::events::UiEvent::Conversation(
        workbench_protocol::namespaces::ConversationEvent::ComposingChanged {
            thread: thread.clone(),
            run: run.clone(),
            preview: Some(preview()),
        },
    ));
    gui.until(|s| s.cache.composing_preview(&thread, &run).is_some())
        .await;
    let projection = gui.shared.lock().unwrap().projection;
    // The next cut is not complete (its second page is held) when the core ends the stream.
    core.state().park_snapshot_pages = true;
    core.push(slow_subscriber());
    core.wait_for(|s| s.parked_pages.len() == 1).await;
    gui.until(|s| s.syncing()).await;
    {
        let shared = gui.shared.lock().unwrap();
        assert!(shared.connected, "the window does not report a lost core");
        assert_eq!(shared.projection, projection, "nothing replaced the cut");
        assert_eq!(
            shared.cache.composing_preview(&thread, &run),
            Some(&preview()),
            "what the model was writing is still shown"
        );
        assert!(shared.cache.threads.contains_key("snap-1-p1-i0"));
        assert!(!shared.cache.threads.contains_key("snap-2-p0-i0"));
    }
    core.state().park_snapshot_pages = false;
    core.release_snapshot_pages();
    gui.until(|s| s.cache.threads.contains_key("snap-2-p1-i0"))
        .await;
    {
        let shared = gui.shared.lock().unwrap();
        assert_eq!(shared.projection, projection + 1, "one replacement");
        assert_eq!(shared.status, "Connected");
        assert!(
            shared.cache.composing_preview(&thread, &run).is_none(),
            "a preview of the old cut is not carried into the new one: no text, reasoning or call"
        );
    }
    assert_one_connection(&core, &world, 2);
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    core.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ended_subscription_read_during_the_session_is_read_again() {
    let world = world();
    let core = world.core(7);
    let gui = Gui::start(world.launcher());
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    core.push(slow_subscriber());
    // A resync on this connection or a reconnect both subscribe again.
    core.wait_for(|s| s.subscribes.len() >= 2).await;
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    assert_eq!(starts(&world), 0, "the core never went away");
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    core.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_goodbye_read_while_paging_reconnects_without_starting_a_core() {
    let world = world();
    let core = world.core(7);
    core.state().hold_snapshot_page = true;
    let gui = Gui::start(world.launcher());
    core.wait_for(read_a_snapshot_page).await;
    core.push(workbench_protocol::events::UiEvent::Projection(
        workbench_protocol::namespaces::ProjectionEvent::SubscriptionClosed {
            reason: workbench_protocol::events::CloseReason::CoreShuttingDown,
        },
    ));
    core.state().hold_snapshot_page = false;
    core.wait_for(|s| s.subscribes.iter().any(|(conn, ..)| *conn >= 2))
        .await;
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    assert_eq!(
        starts(&world),
        0,
        "goodbye permits connect-only, not a start"
    );
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    core.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_initial_start_failure_recovers_when_an_external_core_appears() {
    let world = world();
    let gui = Gui::start(world.launcher());
    gui.until(|s| s.status_detail.is_some()).await;
    assert_eq!(starts(&world), 1);
    let core = world.core(7);
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    assert_eq!(starts(&world), 1);
    assert!(core.commands().is_empty());
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    core.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_socket_loss_recovers_automatically_without_starting_or_replaying() {
    let world = world();
    let core = world.core(7);
    let gui = Gui::start(world.launcher());
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    let projection = gui.shared.lock().unwrap().projection;
    core.disconnect_clients();
    gui.until(|s| s.connected && s.projection > projection)
        .await;
    assert_eq!(starts(&world), 0);
    assert!(core.commands().is_empty());
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    core.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compatibility_failure_keeps_connecting_until_a_matching_core_appears() {
    let world = world();
    let incompatible = world.core(6);
    incompatible.state().reject_handshake = true;
    let gui = Gui::start(world.launcher());
    gui.until(|s| s.status.contains("compatibility mismatch"))
        .await;
    assert_eq!(starts(&world), 0, "an incompatible core is never replaced");
    incompatible.stop();
    let core = world.core(7);
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    assert_eq!(starts(&world), 0);
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    core.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subscribe_failure_is_retried_without_manual_reconnect() {
    let world = world();
    let core = world.core(7);
    core.state().fail_subscribes = 1;
    let gui = Gui::start(world.launcher());
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    {
        let state = core.state();
        assert_eq!(state.fail_subscribes, 0);
        assert_eq!(
            state
                .seen
                .iter()
                .filter(|s| matches!(
                    s.body,
                    workbench_protocol::envelope::RequestBody::Control(
                        workbench_protocol::envelope::Control::Subscribe(_)
                    )
                ))
                .count(),
            2
        );
    }
    assert!(gui.shared.lock().unwrap().status_detail.is_none());
    assert_eq!(starts(&world), 0);
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    core.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_failure_is_retried_without_manual_reconnect() {
    let world = world();
    let core = world.core(7);
    core.state().subscribe_mode = SubscribeMode::AlwaysReplay;
    let gui = Gui::start(world.launcher());
    core.wait_for(|s| s.subscribes.len() >= 2).await;
    core.state().subscribe_mode = SubscribeMode::Honest;
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    assert!(gui.shared.lock().unwrap().status_detail.is_none());
    assert_eq!(starts(&world), 0);
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    core.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_first_history_page_is_recorded_and_forgotten_on_reconnect() {
    let world = world();
    let core = world.core(7);
    let gui = Gui::start(world.launcher());
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    let projection = gui.shared.lock().unwrap().projection;
    // The restart fake rejects conversation reads. The real actor must record
    // that failure, rather than leaving only a transient status message.
    gui.actions
        .send(Action::History(
            workbench_protocol::ids::ThreadId::new("selected-thread").unwrap(),
            None,
            false,
        ))
        .await
        .unwrap();
    gui.until(|s| s.cache.history_read_failed("selected-thread"))
        .await;
    core.disconnect_clients();
    gui.until(|s| s.connected && s.projection > projection)
        .await;
    assert!(
        !gui.shared
            .lock()
            .unwrap()
            .cache
            .history_read_failed("selected-thread")
    );
    assert_eq!(starts(&world), 0);
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    core.stop();
}

/// Whether the core was asked anything that names `needle` (a thread id the test chose).
fn asked_about(state: &fake_core::State, needle: &str) -> bool {
    state
        .seen
        .iter()
        .any(|seen| format!("{:?}", seen.body).contains(needle))
}

/// Everything the window sent has left its channel and been looked at by the actor.
async fn actions_taken(gui: &Gui) {
    while gui.actions.capacity() < gui.actions.max_capacity() {
        tokio::task::yield_now().await;
    }
    gui.pass().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_done_on_the_replaced_cut_while_its_pages_are_read_is_refused_not_sent_later() {
    let world = world();
    let core = world.core(7);
    {
        let mut state = core.state();
        state.items_per_page = 1;
        state.snapshot_continuations = 1;
    }
    let gui = Gui::start(world.launcher());
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    core.state().park_snapshot_pages = true;
    core.push(slow_subscriber());
    core.wait_for(|s| s.parked_pages.len() == 1).await;
    // The old cut is still on screen while the new one's page is on its way.
    let thread = |name: &str| workbench_protocol::ids::ThreadId::new(name).unwrap();
    gui.actions
        .send(Action::History(thread("stale-thread"), None, false))
        .await
        .unwrap();
    actions_taken(&gui).await;
    core.state().park_snapshot_pages = false;
    core.release_snapshot_pages();
    gui.until(|s| s.connected && s.cache.threads.contains_key("snap-2-p1-i0"))
        .await;
    gui.pass().await;
    assert!(
        !asked_about(&core.state(), "stale-thread"),
        "nothing is sent on the authority of the cut that was replaced"
    );
    // The new cut takes actions again.
    gui.actions
        .send(Action::History(thread("fresh-thread"), None, false))
        .await
        .unwrap();
    core.wait_for(|s| asked_about(s, "fresh-thread")).await;
    assert_eq!(starts(&world), 0);
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    core.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_and_shutdown_are_heard_while_the_pages_of_a_new_cut_are_read() {
    for shutdown in [false, true] {
        let world = world();
        let core = world.core(7);
        {
            let mut state = core.state();
            state.items_per_page = 1;
            state.snapshot_continuations = 1;
        }
        let gui = Gui::start(world.launcher());
        gui.until(|s| Gui::epoch(s) == Some(7)).await;
        core.state().park_snapshot_pages = true;
        core.push(slow_subscriber());
        core.wait_for(|s| s.parked_pages.len() == 1).await;
        if shutdown {
            gui.actions.send(Action::Shutdown).await.unwrap();
            gui.actor.await.unwrap();
        } else {
            core.state().park_snapshot_pages = false;
            gui.actions.send(Action::Reconnect).await.unwrap();
            core.wait_for(|s| s.handshakes >= 2).await;
            gui.until(|s| s.connected && s.cache.threads.contains_key("snap-3-p1-i0"))
                .await;
            gui.actions.send(Action::Shutdown).await.unwrap();
            gui.actor.await.unwrap();
        }
        core.state().park_snapshot_pages = false;
        core.release_snapshot_pages();
        core.stop();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_cut_short_by_a_stop_leaves_one_log_line_for_each_subscription_sent() {
    let world = world();
    let core = world.core(7);
    {
        let mut state = core.state();
        state.items_per_page = 1;
        state.snapshot_continuations = 1;
    }
    let (gui, log) = Gui::start_logged(world.launcher());
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    core.state().park_snapshot_pages = true;
    core.push(slow_subscriber());
    core.wait_for(|s| s.parked_pages.len() == 1).await;
    // The read that was started ends too, and the one after it waits before it is sent.
    core.push(slow_subscriber());
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    let lines = log.resync_lines();
    let sent = core.state().subscribes.len() - 1;
    assert_eq!(
        lines.len(),
        sent,
        "a re-read is a subscription that was sent; a pause that was cut short is not: {lines:#?}"
    );
    assert!(lines.iter().all(|line| !line.contains("episode_ms")));
    assert_eq!(starts(&world), 0);
    core.state().park_snapshot_pages = false;
    core.release_snapshot_pages();
    core.stop();
}

/// The re-subscribes the core received on the first connection: every `Subscribe` it saw
/// there but the first. A reference for the log, which counts what the client's send queue
/// accepted, not what the core received.
fn received_resubscribes(state: &fake_core::State) -> usize {
    state
        .seen
        .iter()
        .filter(|seen| {
            seen.conn == 1
                && matches!(
                    &seen.body,
                    workbench_protocol::envelope::RequestBody::Control(
                        workbench_protocol::envelope::Control::Subscribe(_)
                    )
                )
        })
        .count()
        .saturating_sub(1)
}

/// Spin, yielding, until the actor has logged what the test is waiting for. The log is the
/// actor's own report of reaching the point; nothing here waits for a time to pass.
async fn until_logged(log: &Log, ready: impl Fn(&Log) -> bool) {
    while !ready(log) {
        tokio::task::yield_now().await;
    }
}

fn admin_event() -> workbench_protocol::events::UiEvent {
    workbench_protocol::events::UiEvent::Lifecycle(
        workbench_protocol::namespaces::LifecycleEvent::AdminChanged {
            revision: workbench_protocol::wire::Revision(2),
            restarting: false,
        },
    )
}

/// Three reads of the session, each ended by the core while its first page is held, and a
/// fourth that is waiting out its pause (800 ms) when this returns.
async fn into_the_pause_before_the_fourth_read(core: &FakeCore, gui: &Gui, log: &Log) {
    {
        let mut state = core.state();
        state.items_per_page = 1;
        state.snapshot_continuations = 1;
    }
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    core.state().park_snapshot_pages = true;
    for held in 1..=3 {
        core.push(slow_subscriber());
        core.wait_for(|s| s.parked_pages.len() == held).await;
    }
    core.push(slow_subscriber());
    until_logged(log, |log| log.pauses() == 3).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_that_ends_in_a_stop_a_reconnect_or_a_closed_connection_sends_nothing_and_logs_nothing()
 {
    for how in ["shutdown", "reconnect", "eof"] {
        let world = world();
        let core = world.core(7);
        let (gui, log) = Gui::start_logged(world.launcher());
        into_the_pause_before_the_fourth_read(&core, &gui, &log).await;
        assert_eq!(log.resync_lines().len(), 3, "{how}: three reads were ended");
        match how {
            "shutdown" => {
                gui.actions.send(Action::Shutdown).await.unwrap();
                gui.actor.await.unwrap();
            }
            "reconnect" => {
                core.state().park_snapshot_pages = false;
                gui.actions.send(Action::Reconnect).await.unwrap();
                core.wait_for(|s| s.handshakes >= 2).await;
                gui.until(|s| s.connected && s.cache.threads.contains_key("snap-5-p1-i0"))
                    .await;
                gui.actions.send(Action::Shutdown).await.unwrap();
                gui.actor.await.unwrap();
            }
            _ => {
                core.state().park_snapshot_pages = false;
                core.disconnect_clients();
                // The reader task sees the end of the stream at once, long before the
                // 800 ms pause is over (it is the product's own pause, not one of the
                // test's); the read that follows it is then refused before it is queued.
                until_logged(&log, Log::rebuild_failed).await;
                gui.actions.send(Action::Shutdown).await.unwrap();
                gui.actor.await.unwrap();
            }
        }
        let lines = log.resync_lines();
        assert_eq!(lines.len(), 3, "{how}: {lines:#?}");
        assert_eq!(
            received_resubscribes(&core.state()),
            3,
            "{how}: the fourth read was never sent"
        );
        assert!(
            lines.iter().all(|line| line.contains("outcome=\"ended\"")),
            "{how}: {lines:#?}"
        );
        assert_eq!(starts(&world), 0, "{how}");
        core.state().park_snapshot_pages = false;
        core.release_snapshot_pages();
        core.stop();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_accepted_resubscribe_is_one_line_when_refused_or_left_unanswered() {
    for outcomes in [&["failed", "left"][..], &["left"][..]] {
        let world = world();
        let core = world.core(7);
        let (gui, log) = Gui::start_logged(world.launcher());
        gui.until(|s| Gui::epoch(s) == Some(7)).await;
        {
            let mut state = core.state();
            // Refuse the scripted attempts first, then hold the next without answering.
            // Waiting for that held subscribe makes Shutdown independent of retry pacing:
            // it cannot cut off a refusal or race with a successful retry.
            state.fail_subscribes = outcomes.len() - 1;
            state.hold_subscribe = true;
        }
        core.push(slow_subscriber());
        core.wait_for(|s| received_resubscribes(s) == outcomes.len())
            .await;
        gui.actions.send(Action::Shutdown).await.unwrap();
        gui.actor.await.unwrap();
        let lines = log.resync_lines();
        assert_eq!(lines.len(), outcomes.len(), "{outcomes:?}: {lines:#?}");
        assert_eq!(received_resubscribes(&core.state()), outcomes.len());
        for (index, (line, outcome)) in lines.iter().zip(outcomes).enumerate() {
            assert!(line.contains(&format!("outcome=\"{outcome}\"")), "{line}");
            assert_eq!(field(line, "attempt"), (index + 1).to_string());
            assert_eq!(field(line, "reason"), "core_slow_subscriber");
            // Nothing of the cut arrived before it ended.
            assert_eq!(field(line, "pages"), "0", "{line}");
            assert_eq!(field(line, "buffer_events"), "0", "{line}");
            assert_eq!(field(line, "buffer_bytes"), "0", "{line}");
        }
        assert_eq!(starts(&world), 0, "{outcomes:?}");
        core.stop();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_line_carries_what_its_own_read_had_taken_and_the_one_before_it_apart() {
    let world = world();
    let core = world.core(7);
    {
        let mut state = core.state();
        state.items_per_page = 1;
        state.snapshot_continuations = 3;
    }
    let (gui, log) = Gui::start_logged(world.launcher());
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    core.state().park_snapshot_pages = true;

    // Read 1: the first page and two events, then the core ends it.
    core.push(slow_subscriber());
    core.wait_for(|s| s.parked_pages.len() == 1).await;
    core.push(admin_event());
    core.push(admin_event());
    core.push(slow_subscriber());
    until_logged(&log, |log| log.pauses() == 1).await;

    // Read 2 (after its pause): the first page, one more page that the core answers, three
    // events, then the core ends it.
    core.wait_for(|s| s.parked_pages.len() == 2).await;
    core.push(admin_event());
    core.push(admin_event());
    core.push(admin_event());
    core.release_snapshot_pages();
    core.wait_for(|s| s.parked_pages.len() == 1).await;
    core.push(slow_subscriber());
    until_logged(&log, |log| log.pauses() == 2).await;

    // Read 3: only its first page, then the window is closed.
    core.wait_for(|s| s.parked_pages.len() == 2).await;
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();

    let lines = log.resync_lines();
    assert_eq!(lines.len(), 3, "{lines:#?}");
    assert_eq!(received_resubscribes(&core.state()), 3);
    let numbers = |line: &str, prefix: &str| {
        [
            field(line, &format!("{prefix}pages")),
            field(line, &format!("{prefix}buffer_events")),
        ]
    };
    for (index, line) in lines.iter().enumerate() {
        assert_eq!(field(line, "attempt"), (index + 1).to_string());
    }
    assert!(lines[0].contains("outcome=\"ended\""));
    assert_eq!(numbers(&lines[0], ""), ["1", "2"]);
    assert_eq!(
        numbers(&lines[0], "from_"),
        ["0", "0"],
        "the session it replaced"
    );
    assert!(lines[1].contains("outcome=\"ended\""));
    assert_eq!(numbers(&lines[1], ""), ["2", "3"]);
    assert_eq!(
        numbers(&lines[1], "from_"),
        ["1", "2"],
        "the read before it, not its own"
    );
    assert!(lines[2].contains("outcome=\"left\""));
    assert_eq!(numbers(&lines[2], ""), ["1", "0"]);
    assert_eq!(numbers(&lines[2], "from_"), ["2", "3"]);
    let bytes = |line: &str, name: &str| field(line, name).parse::<usize>().unwrap();
    assert!(bytes(&lines[0], "buffer_bytes") > 0);
    assert!(bytes(&lines[1], "buffer_bytes") > bytes(&lines[0], "buffer_bytes"));
    assert_eq!(bytes(&lines[2], "buffer_bytes"), 0);
    assert_eq!(
        bytes(&lines[2], "from_buffer_bytes"),
        bytes(&lines[1], "buffer_bytes")
    );
    assert!(lines.iter().all(|line| !line.contains("episode_ms")));
    // Every end the core made, in a running session or while a snapshot was read, leaves the
    // epoch it ended by, though none of them is a lost connection.
    assert_eq!(log.ended_epochs(), ["7", "7", "7"]);
    core.state().park_snapshot_pages = false;
    core.release_snapshot_pages();
    core.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_page_is_read_again_in_place_unless_a_restart_is_announced_and_then_it_is_left_to_the_restart_wait()
 {
    for announced in [false, true] {
        let world = world();
        let core = world.core(7);
        {
            let mut state = core.state();
            state.items_per_page = 1;
            state.snapshot_continuations = 1;
        }
        let gui = Gui::start(world.launcher());
        gui.until(|s| Gui::epoch(s) == Some(7)).await;
        gui.pass().await;
        if announced {
            announce_restart(&gui, &core).await;
        }
        // The next connection's first page query is refused as stale.
        core.state().refuse_snapshot_pages = 1;
        gui.actions.send(Action::Reconnect).await.unwrap();
        if announced {
            // A third connection: the restart wait, which is connect-only.
            core.wait_for(|s| s.handshakes >= 3).await;
        } else {
            gui.until(|s| s.connected && s.cache.threads.contains_key("snap-3-p1-i0"))
                .await;
        }
        let on_second_connection = core
            .state()
            .seen
            .iter()
            .filter(|seen| {
                seen.conn == 2
                    && matches!(
                        &seen.body,
                        workbench_protocol::envelope::RequestBody::Control(
                            workbench_protocol::envelope::Control::Subscribe(_)
                        )
                    )
            })
            .count();
        assert_eq!(
            on_second_connection,
            if announced { 1 } else { 2 },
            "announced: {announced}"
        );
        assert_eq!(starts(&world), 0, "announced: {announced}");
        gui.actions.send(Action::Shutdown).await.unwrap();
        gui.actor.await.unwrap();
        core.stop();
    }
}

/// A core of epoch 7 whose connection is then lost while it is already at epoch 8, with
/// its endpoint record still at 7: what a client sees in the moment between a projection
/// invalidating and the core rewriting its record. The owner of the config directory
/// is the test's, so it alone decides when the record catches up.
async fn connected_then_lost_while_the_record_lags(
    world: &World,
    owner: &core_instance::Instance,
) -> (Gui, Log, FakeCore) {
    let first = world.core(7);
    owner.publish(7).unwrap();
    let (gui, log) = Gui::start_logged(world.launcher());
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    let second = world.core(8);
    first.disconnect_clients();
    until_logged(&log, |log| {
        log.count("endpoint record has not caught up") > 0
    })
    .await;
    (gui, log, second)
}

fn crashes(world: &World) -> u32 {
    let config = core_instance::ConfigIdentity::new(world.config.path()).unwrap();
    core_launcher::CrashBudget::recent_crashes(config.config_dir()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_core_whose_record_lags_is_asked_again_connect_only_and_joined_once_it_agrees() {
    let (world, owner) = owned_world();
    let (gui, log, core) = connected_then_lost_while_the_record_lags(&world, &owner).await;
    // The core answered, so it is alive: not a crash to start over, and no automatic
    // attempt of the allowance is spent on it.
    assert_eq!(log.count("no running core answered"), 0);
    assert_eq!(log.count("automatic reconnect attempt"), 0);
    assert_eq!(starts(&world), 0);
    assert_eq!(crashes(&world), 0);
    assert!(!gui.shared.lock().unwrap().connected);
    // The record catches up, with the same core at the same epoch.
    owner.publish(8).unwrap();
    gui.until(|s| Gui::epoch(s) == Some(8)).await;
    assert_eq!(log.count("automatic reconnect attempt"), 0);
    assert_eq!(starts(&world), 0);
    assert_eq!(crashes(&world), 0);
    assert!(core.commands().is_empty());
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    core.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_record_that_never_catches_up_attaches_nothing_and_a_reconnect_or_a_stop_is_heard() {
    let (world, owner) = owned_world();
    let (gui, log, core) = connected_then_lost_while_the_record_lags(&world, &owner).await;
    {
        let shared = gui.shared.lock().unwrap();
        assert!(!shared.connected, "a mismatched hint is never attached to");
        assert!(shared.status.contains("not ready to be joined"));
    }
    assert_eq!(log.count("automatic reconnect attempt"), 0);
    // A person's reconnect is taken at once, and joins the core when its record agrees.
    gui.actions.send(Action::Reconnect).await.unwrap();
    owner.publish(8).unwrap();
    gui.until(|s| Gui::epoch(s) == Some(8)).await;
    assert_eq!(log.count("automatic reconnect attempt"), 0);
    assert_eq!(starts(&world), 0);
    assert_eq!(crashes(&world), 0);
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    core.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_is_heard_while_a_lagging_record_is_waited_for() {
    let (world, owner) = owned_world();
    let (gui, _log, core) = connected_then_lost_while_the_record_lags(&world, &owner).await;
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    assert_eq!(starts(&world), 0);
    assert_eq!(crashes(&world), 0);
    core.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_core_that_goes_away_while_its_record_lags_is_decided_as_before() {
    let (world, owner) = owned_world();
    let (gui, log, core) = connected_then_lost_while_the_record_lags(&world, &owner).await;
    core.stop_by_ref();
    // Nothing answers any more: the existing decision for a possibly dead core is made,
    // which takes one automatic attempt of the allowance.
    until_logged(&log, |log| log.count("automatic reconnect attempt") == 1).await;
    assert_eq!(log.count("no running core answered"), 1);
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
}

// A long run of events is applied on the connection that stands, however many are queued at
// once: the size of a run never ends a subscription or reads the session again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_run_of_events_is_applied_without_subscribing_again() {
    let world = world();
    let core = world.core(7);
    let gui = Gui::start(world.launcher());
    gui.until(|s| Gui::epoch(s) == Some(7)).await;
    gui.pass().await;
    let start = gui
        .shared
        .lock()
        .unwrap()
        .cache
        .cursor()
        .map_or(0, |cursor| cursor.sequence.0);
    let projection = gui.shared.lock().unwrap().projection;
    for index in 1..=900 {
        core.push(message_committed(index, "bulk"));
    }
    gui.until(|s| {
        s.cache
            .cursor()
            .is_some_and(|cursor| cursor.sequence.0 >= start + 900)
    })
    .await;
    {
        let shared = gui.shared.lock().unwrap();
        assert_eq!(shared.projection, projection, "no new cut was read");
        assert!(!shared.syncing());
    }
    assert_eq!(core.state().subscribes.len(), 1, "no further subscription");
    assert_eq!(starts(&world), 0);
    gui.actions.send(Action::Shutdown).await.unwrap();
    gui.actor.await.unwrap();
    core.stop();
}
