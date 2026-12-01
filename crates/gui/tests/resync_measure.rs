//! Measurements for the same-connection resync (`#[ignore]`d: they print numbers and
//! assert nothing about time). Run on a base and on a change with the same file:
//!
//! `cargo nextest run -p gui --test resync_measure --run-ignored only --no-capture`
//!
//! A fake core on a real Unix socket serves a snapshot of the sizes asked for; the wire
//! (connections, handshakes, `ReadSnapshot` queries) is counted on the core's side.
#![cfg(target_os = "linux")]

#[path = "../../evorch/tests/restart_admin/fake_core.rs"]
mod fake_core;

use core_launcher::{CoreBinary, Launcher};
use fake_core::*;
use gui::core_client::{
    Shared,
    connection::{Action, serve},
};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use workbench_client::ClientConfig;
use workbench_protocol::{
    handshake::{BuildInfo, Capability, LocalSurface},
    ids::ClientId,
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
    let config = tempfile::tempdir().unwrap();
    let sockets = tempfile::Builder::new()
        .prefix("gm")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(
        sockets.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let dir = std::fs::canonicalize(sockets.path()).unwrap();
    let marker = dir.join("core-was-started");
    let binary = dir.join("core");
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
    World {
        config,
        socket: dir.join("s"),
        _sockets: sockets,
        marker,
        binary,
        identity,
    }
}

impl World {
    fn core(&self) -> FakeCore {
        let mut capabilities = Capability::IMPLEMENTED.to_vec();
        if !capabilities.contains(&Capability::SafeRestart) {
            capabilities.push(Capability::SafeRestart);
        }
        FakeCore::start_as(&self.socket, 7, capabilities, &self.identity)
    }

    fn launcher(&self) -> Launcher {
        let mut client = ClientConfig::new(
            ClientId::new("gui-measure").unwrap(),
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

    fn starts(&self) -> usize {
        std::fs::read_to_string(&self.marker).map_or(0, |text| text.lines().count())
    }
}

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
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .filter(|line| line.contains(needle))
            .count()
    }
}

struct Gui {
    shared: Arc<Mutex<Shared>>,
    actions: mpsc::Sender<Action>,
    actor: tokio::task::JoinHandle<()>,
    log: Log,
}

impl Gui {
    fn start(launcher: Launcher) -> Self {
        use tracing::instrument::WithSubscriber;
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (actions, rx) = mpsc::channel(32);
        let actor = tokio::spawn(
            serve(launcher, rx, shared.clone(), egui::Context::default())
                .with_subscriber(subscriber),
        );
        Self {
            shared,
            actions,
            actor,
            log,
        }
    }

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

    async fn stop(self) {
        self.actions.send(Action::Shutdown).await.unwrap();
        self.actor.await.unwrap();
    }
}

fn terminal(
    reason: workbench_protocol::events::ResyncReason,
) -> workbench_protocol::events::UiEvent {
    workbench_protocol::events::UiEvent::Projection(
        workbench_protocol::namespaces::ProjectionEvent::ResyncRequired { reason },
    )
}

fn read_snapshot_queries(state: &fake_core::State) -> usize {
    state
        .seen
        .iter()
        .filter(|seen| {
            matches!(
                &seen.body,
                workbench_protocol::envelope::RequestBody::Query(
                    workbench_protocol::queries::Query::Projection(
                        workbench_protocol::namespaces::projection::ProjectionQuery::ReadSnapshot(
                            _
                        )
                    )
                )
            )
        })
        .count()
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    let rank = ((sorted.len() as f64) * q).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

fn report(name: &str, mut samples: Vec<f64>) {
    samples.sort_by(f64::total_cmp);
    println!(
        "MEASURE {name}: n={} median={:.1}ms p95={:.1}ms min={:.1}ms max={:.1}ms",
        samples.len(),
        percentile(&samples, 0.5),
        percentile(&samples, 0.95),
        samples[0],
        samples[samples.len() - 1],
    );
}

/// The size of a sized snapshot as the wire carries it: its items, and what they weigh.
fn describe(threads: usize, runs: usize) -> (usize, usize) {
    let bytes = (0..threads + runs)
        .map(|index| {
            serde_json::to_vec(&sized_item("snap-1", index, threads))
                .unwrap()
                .len()
        })
        .sum();
    (threads + runs, bytes)
}

/// Round trips of one snapshot read of 15,050 small items (50 in the first page).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "measurement"]
async fn round_trips_of_a_large_snapshot() {
    let world = world();
    let core = world.core();
    {
        let mut state = core.state();
        state.sized_snapshot = Some((328, 14_722));
    }
    let gui = Gui::start(world.launcher());
    gui.until(|s| s.connected && s.cache.threads.len() == 328 && s.cache.runs.len() == 14_722)
        .await;
    let (items, bytes) = describe(328, 14_722);
    let (queries, subscribes) = {
        let state = core.state();
        (read_snapshot_queries(&state), state.subscribes.len())
    };
    println!(
        "MEASURE round_trips: items={items} bytes={bytes} read_snapshot_queries={queries} subscribes={subscribes}"
    );
    gui.stop().await;
    core.stop();
}

/// 20 episodes of the core ending the subscription while the snapshot is paged (twice in a
/// row: the second ending comes on the next page), then a cut that completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "measurement"]
async fn false_disconnects_while_the_snapshot_is_paged() {
    const EPISODES: usize = 20;
    let (mut extra_connections, mut loss_episodes, mut starts, mut incomplete) = (0, 0, 0, 0);
    let mut to_install = Vec::new();
    for _ in 0..EPISODES {
        let world = world();
        let core = world.core();
        {
            let mut state = core.state();
            state.sized_snapshot = Some((328, 1_000));
            state.park_snapshot_pages = true;
        }
        let gui = Gui::start(world.launcher());
        core.wait_for(|s| !s.parked_pages.is_empty()).await;
        let first = Instant::now();
        core.push(terminal(
            workbench_protocol::events::ResyncReason::EpochChanged,
        ));
        core.wait_for(|s| s.parked_pages.len() == 2).await;
        core.push(terminal(
            workbench_protocol::events::ResyncReason::SlowSubscriber,
        ));
        core.wait_for(|s| s.parked_pages.len() == 3).await;
        core.state().park_snapshot_pages = false;
        core.release_snapshot_pages();
        gui.until(|s| s.connected && s.cache.threads.len() == 328 && s.cache.runs.len() == 1_000)
            .await;
        to_install.push(ms(first.elapsed()));
        {
            let shared = gui.shared.lock().unwrap();
            // The final state is one cut: every item of the newest snapshot.
            let newest = core.state().subscribes.len();
            let name = format!("snap-{newest}-");
            incomplete += usize::from(
                !shared.cache.threads.keys().all(|id| id.starts_with(&name))
                    || !shared.cache.runs.keys().all(|id| id.starts_with(&name)),
            );
        }
        extra_connections += core.state().handshakes.saturating_sub(1);
        starts += world.starts();
        loss_episodes += gui.log.count("lost the connection to the core");
        gui.stop().await;
        core.stop();
    }
    println!(
        "MEASURE false_disconnect: episodes={EPISODES} extra_connections={extra_connections} gui_loss_episodes={loss_episodes} core_starts={starts} mixed_cut_episodes={incomplete}"
    );
    report("first_terminal_to_install(2 terminals)", to_install);
}

/// 20 episodes of a terminal in a running session of the size the incident had (328 threads,
/// 7,500 runs): terminal pushed, new session installed, the selected thread's first
/// history page in the new cut.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "measurement"]
async fn terminal_to_install_and_history() {
    const EPISODES: usize = 20;
    let world = world();
    let core = world.core();
    {
        let mut state = core.state();
        state.sized_snapshot = Some((328, 7_500));
        state.answer_history = true;
    }
    let gui = Gui::start(world.launcher());
    gui.until(|s| s.connected && s.cache.runs.len() == 7_500)
        .await;
    let thread = workbench_protocol::ids::ThreadId::new("selected").unwrap();
    let (mut install, mut history) = (Vec::new(), Vec::new());
    for _ in 0..EPISODES {
        let before = gui.shared.lock().unwrap().projection;
        let queries_before = read_snapshot_queries(&core.state());
        let subscribes_before = core.state().subscribes.len();
        let started = Instant::now();
        core.push(terminal(
            workbench_protocol::events::ResyncReason::EpochChanged,
        ));
        gui.until(|s| s.projection > before).await;
        let installed = started.elapsed();
        gui.actions
            .send(Action::History(thread.clone(), None, false))
            .await
            .unwrap();
        gui.until(|s| s.cache.history.contains_key("selected"))
            .await;
        let shown = started.elapsed();
        install.push(ms(installed));
        history.push(ms(shown));
        assert_eq!(core.state().subscribes.len(), subscribes_before + 1);
        let _ = queries_before;
    }
    let (items, bytes) = describe(328, 7_500);
    let pages = read_snapshot_queries(&core.state());
    println!(
        "MEASURE snapshot: items={items} bytes={bytes} read_snapshot_queries_total={pages} episodes={} (per snapshot: {} pages incl. the subscribe's)",
        EPISODES + 1,
        pages / (EPISODES + 1) + 1
    );
    let handshakes = core.state().handshakes;
    println!(
        "MEASURE connections: handshakes={handshakes} starts={} loss_lines={}",
        world.starts(),
        gui.log.count("lost the connection to the core")
    );
    report("terminal_to_install", install);
    report("terminal_to_history_in_new_cut", history);
    gui.stop().await;
    core.stop();
}
