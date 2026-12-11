//! Measurements of how long it takes, from the core ending a subscription, until the person
//! sees the new cut's history of the selected thread (`#[ignore]`d: they print numbers
//! and assert nothing about time).
//!
//! The real connection actor runs against a fake core on a real Unix socket, and the real
//! window is drawn frame by frame (headless) on the same shared state. The same file is
//! run on a base and on a change:
//!
//! `cargo nextest run -p gui resync_visible --run-ignored only --no-capture`
//!
//! The fixture is the size the incident had: `All` scope, 328 threads, 7,500 runs. The
//! selected thread is one of its threads, the same one in every cut; the core answers its
//! history with a reply that names the cut it was asked in, so that the frame that shows
//! the new cut's history is told from the one that shows the previous cut's.
use super::*;
use core_launcher::{CoreBinary, Launcher};
use std::time::Duration;
use tracing::instrument::WithSubscriber;
use web_time::Instant;
use workbench_client::ClientConfig;
use workbench_protocol::handshake::{BuildInfo, Capability, LocalSurface};

use super::super::clean_stop::actor_core as fake_core;
use fake_core::FakeCore;

const THREADS: usize = 328;
const RUNS: usize = 7_500;
const EPISODES: usize = 20;
const SELECTED: &str = "snap-p0-i0";

struct World {
    config: tempfile::TempDir,
    _sockets: tempfile::TempDir,
    socket: std::path::PathBuf,
    binary: std::path::PathBuf,
    identity: String,
}

fn world() -> World {
    let config = tempfile::tempdir().unwrap();
    let sockets = tempfile::Builder::new()
        .prefix("gv")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(
        sockets.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let dir = std::fs::canonicalize(sockets.path()).unwrap();
    let binary = dir.join("core");
    std::fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&binary, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let identity = core_instance::ConfigIdentity::new(config.path())
        .unwrap()
        .identity()
        .to_owned();
    World {
        config,
        socket: dir.join("s"),
        _sockets: sockets,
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
        let core = FakeCore::start_as(&self.socket, 7, capabilities, &self.identity);
        {
            let mut state = core.state();
            state.sized_snapshot = Some((THREADS, RUNS));
            state.stable_item_ids = true;
            state.answer_history = true;
        }
        core
    }

    fn launcher(&self) -> Launcher {
        let mut client = ClientConfig::new(
            workbench_protocol::ids::ClientId::new("gui-visible").unwrap(),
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
    fn lines(&self, needle: &str) -> Vec<String> {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .filter(|line| line.contains(needle))
            .map(str::to_owned)
            .collect()
    }
}

/// The window on the actor's own shared state, and what drives it.
struct Window {
    harness: Harness<'static, CoreClientScreen>,
    shared: Arc<Mutex<Shared>>,
    actions: tokio::sync::mpsc::Sender<Action>,
    actor: tokio::task::JoinHandle<()>,
    log: Log,
}

impl Window {
    fn open(launcher: Launcher) -> Self {
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (actions, rx) = tokio::sync::mpsc::channel(256);
        let ctx = egui::Context::default();
        let actor = tokio::spawn(
            super::super::connection::serve(launcher, rx, shared.clone(), ctx)
                .with_subscriber(subscriber),
        );
        let screen = CoreClientScreen::new(
            shared.clone(),
            actions.clone(),
            Some(ProjectId::new("p").unwrap()),
            Some(ThreadId::new(SELECTED).unwrap()),
        )
        .with_local_panes(super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ));
        let harness = Harness::builder()
            // egui_dock 0.23 draws its separators as unnamed splitters.
            .with_accessibility_check(false)
            .allow_missing_glyphs()
            .with_size(egui::vec2(1440.0, 900.0))
            .build_ui_state(|ui, screen: &mut CoreClientScreen| screen.ui(ui), screen);
        crate::theme::style::install_preset(
            &harness.ctx,
            crate::theme::style::ThemePreset::Graphite,
        );
        Self {
            harness,
            shared,
            actions,
            actor,
            log,
        }
    }

    fn reply(cut: usize) -> String {
        format!("The newest reply of cut {cut}")
    }

    fn shows_cut(&self, cut: usize) -> bool {
        self.harness.query_by_label(&Self::reply(cut)).is_some()
    }

    /// Frames, one after the other, until `done`. The pause between two is the time the
    /// actor and the fake core get to run; it is the same on a base and on a change.
    async fn frames_until(&mut self, mut done: impl FnMut(&Self) -> bool) -> usize {
        let mut frames = 0;
        loop {
            self.harness.run_steps(1);
            frames += 1;
            if done(self) {
                return frames;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    async fn close(self) {
        self.actions.send(Action::Shutdown).await.unwrap();
        self.actor.await.unwrap();
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn report(name: &str, mut samples: Vec<f64>) {
    samples.sort_by(f64::total_cmp);
    let rank = |q: f64| {
        let index = ((samples.len() as f64) * q).ceil() as usize;
        samples[index.clamp(1, samples.len()) - 1]
    };
    println!(
        "MEASURE {name}: n={} median={:.1}ms p95={:.1}ms min={:.1}ms max={:.1}ms",
        samples.len(),
        rank(0.5),
        rank(0.95),
        samples[0],
        samples[samples.len() - 1],
    );
}

fn terminal() -> workbench_protocol::events::UiEvent {
    workbench_protocol::events::UiEvent::Projection(
        workbench_protocol::namespaces::ProjectionEvent::ResyncRequired {
            reason: workbench_protocol::events::ResyncReason::EpochChanged,
        },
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

/// What each of the snapshots the core served weighed, as the core observed it.
fn served(core: &FakeCore, snapshots: usize) {
    let state = core.state();
    println!(
        "MEASURE snapshot: snapshots={snapshots} items_per_snapshot={} bytes_per_snapshot={} pages_per_snapshot={} (subscribe first page included) handshakes={}",
        state.served_items / snapshots,
        state.served_bytes / snapshots,
        read_snapshot_queries(&state) / snapshots + 1,
        state.handshakes,
    );
}

/// The terminal, the new session, and the frame that shows the new cut's history of the
/// selected thread, 20 times in a row on one connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "measurement"]
async fn terminal_to_the_frame_that_shows_the_new_history() {
    let world = world();
    let core = world.core();
    let mut window = Window::open(world.launcher());
    window
        .frames_until(|w| {
            let shared = w.shared.lock().unwrap();
            shared.connected && shared.cache.runs.len() == RUNS && w.shows_cut(1)
        })
        .await;
    let (mut install, mut shown, mut blank_frames, mut cut_changes) =
        (Vec::new(), Vec::new(), 0, 0);
    for episode in 0..EPISODES {
        let cut = episode + 2;
        let projection = window.shared.lock().unwrap().projection;
        let subscribes = core.state().subscribes.len();
        let started = Instant::now();
        core.push(terminal());
        let mut installed = None;
        let mut last = Some(cut - 1);
        window
            .frames_until(|w| {
                if installed.is_none() && w.shared.lock().unwrap().projection > projection {
                    installed = Some(started.elapsed());
                }
                let now = [cut - 1, cut].into_iter().find(|n| w.shows_cut(*n));
                blank_frames += usize::from(now.is_none());
                cut_changes += usize::from(now != last && now.is_some());
                last = now.or(last);
                now == Some(cut)
            })
            .await;
        shown.push(ms(started.elapsed()));
        install.push(ms(
            installed.expect("installed before the new history is shown")
        ));
        assert_eq!(core.state().subscribes.len(), subscribes + 1);
    }
    println!(
        "MEASURE frames: episodes={EPISODES} frames_with_neither_cut_shown={blank_frames} cut_changes_seen={cut_changes}"
    );
    served(&core, EPISODES + 1);
    report("terminal_to_install", install);
    report("terminal_to_new_history_frame", shown);
    println!(
        "MEASURE resync_log_lines: {}",
        window.log.lines("stage=\"resync\"").len()
    );
    window.close().await;
    core.stop();
}

/// 20 episodes in which 50 events arrive while the new cut's first page after the first is
/// held back: what the client has to hold, and how long the cut takes to show.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "measurement"]
async fn events_held_back_while_the_new_cut_is_read() {
    const EVENTS: usize = 50;
    let world = world();
    let core = world.core();
    let mut window = Window::open(world.launcher());
    window
        .frames_until(|w| {
            let shared = w.shared.lock().unwrap();
            shared.connected && shared.cache.runs.len() == RUNS && w.shows_cut(1)
        })
        .await;
    let event = workbench_protocol::events::UiEvent::Lifecycle(
        workbench_protocol::namespaces::LifecycleEvent::AdminChanged {
            revision: workbench_protocol::wire::Revision(2),
            restarting: false,
        },
    );
    let mut shown = Vec::new();
    for episode in 0..EPISODES {
        let cut = episode + 2;
        core.state().park_snapshot_pages = true;
        let started = Instant::now();
        core.push(terminal());
        core.wait_for(|s| !s.parked_pages.is_empty()).await;
        for _ in 0..EVENTS {
            core.push(event.clone());
        }
        core.state().park_snapshot_pages = false;
        core.release_snapshot_pages();
        window.frames_until(|w| w.shows_cut(cut)).await;
        shown.push(ms(started.elapsed()));
    }
    served(&core, EPISODES + 1);
    report("terminal_to_new_history_frame(with events held)", shown);
    let installs = window.log.lines("outcome=\"installed\"");
    let numbers = |name: &str| -> Vec<usize> {
        installs
            .iter()
            .filter_map(|line| {
                let start = line.find(&format!(" {name}="))? + name.len() + 2;
                line[start..].split_whitespace().next()?.parse().ok()
            })
            .collect()
    };
    println!(
        "MEASURE buffer: events_pushed_per_episode={EVENTS} logged_installed_lines={} logged_buffer_events_max={:?} logged_buffer_bytes_max={:?}",
        installs.len(),
        numbers("buffer_events").into_iter().max(),
        numbers("buffer_bytes").into_iter().max(),
    );
    window.close().await;
    core.stop();
}
