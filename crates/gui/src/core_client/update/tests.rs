//! The fixtures the update tests share: a fake core to stop, a launcher that starts scripted
//! cores and windows, and a way to build the output an update would start.
//!
//! The tests never wait for time: they wait for what the fake core saw, for what the shared
//! state shows, or for a task to end.
use super::{
    ChildLog, Choice, FlowView, Prepared, View,
    flow::{End, Flow, Ops, Timing},
};
use crate::core_client::{
    Shared,
    clean_stop::actor_core::{self, FakeCore},
};
use core_instance::{ConfigIdentity, LaunchGuard};
use core_launcher::{
    CoreBinary, LaunchError, Launcher,
    successor::{EnvPolicy, Readiness, Successor},
    update_paths,
};
use std::{
    collections::VecDeque,
    future::Future,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::Path,
    pin::Pin,
    process::ExitStatus,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::mpsc::UnboundedSender, task::JoinHandle};
use workbench_client::{ClientConfig, UnixTransport, WorkbenchClient};
use workbench_protocol::{
    commands::Command,
    envelope::RequestBody,
    handshake::{BuildInfo, Capability, LocalSurface},
    ids::ClientId,
    namespaces::lifecycle::{
        LifecycleCommand,
        restart::{
            RequestCleanStop, RestartCommand, RestartRequest, StopFact, StopNotice, StopTerminal,
        },
    },
    wire::{InstanceEpoch, Revision},
};

pub(super) fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// What a scripted [`Ops::wait_ready`] answers.
#[derive(Clone, Copy, Debug)]
pub(super) enum Answer {
    Ready,
    Exit(i32),
    NotAnswering,
    OtherCore,
    /// Never answers: the update waits for the core until something else ends it.
    Pending,
}

/// The launcher side of an update, with the answers a test scripts. Starting a core is real
/// (a script is started under the guard); only "did it answer the hello" is scripted.
pub(super) struct TestOps {
    pub launcher: Arc<Launcher>,
    pub ready: Mutex<VecDeque<Answer>>,
    pub free: Mutex<VecDeque<bool>>,
    /// Each core started: its pid, and whether it is the current build.
    pub spawned: Mutex<Vec<(u32, bool)>>,
    /// For each start, whether it was asked to treat the sockets left behind as a clean stop.
    pub after_clean_stop: Mutex<Vec<bool>>,
    /// Notified each time a core is waited for.
    pub entered: tokio::sync::Notify,
}

impl TestOps {
    pub fn pid(&self, index: usize) -> u32 {
        self.spawned.lock().unwrap()[index].0
    }

    pub fn new_cores(&self) -> usize {
        self.spawned
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, current)| !current)
            .count()
    }

    pub fn current_cores(&self) -> usize {
        self.spawned
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, current)| *current)
            .count()
    }

    pub fn new(launcher: &Arc<Launcher>, ready: &[Answer], free: &[bool]) -> Arc<Self> {
        Arc::new(Self {
            launcher: launcher.clone(),
            ready: Mutex::new(ready.iter().copied().collect()),
            free: Mutex::new(free.iter().copied().collect()),
            spawned: Mutex::new(Vec::new()),
            after_clean_stop: Mutex::new(Vec::new()),
            entered: tokio::sync::Notify::new(),
        })
    }
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

impl Ops for TestOps {
    fn lifetime_free<'a>(
        &'a self,
        _guard: &'a LaunchGuard,
        _within: Duration,
    ) -> BoxFuture<'a, Result<bool, LaunchError>> {
        let free = self.free.lock().unwrap().pop_front().unwrap_or(true);
        Box::pin(async move { Ok(free) })
    }

    fn spawn_core(
        &self,
        guard: &LaunchGuard,
        binary: &CoreBinary,
        env: &EnvPolicy,
        after_clean_stop: bool,
    ) -> Result<Successor, LaunchError> {
        self.after_clean_stop.lock().unwrap().push(after_clean_stop);
        let successor = if after_clean_stop {
            self.launcher.spawn_after_clean_stop(guard, binary, env)?
        } else {
            self.launcher.spawn_under(guard, binary, env)?
        };
        let current = format!("{binary:?}") == format!("{:?}", self.launcher.binary());
        self.spawned
            .lock()
            .unwrap()
            .push((successor.pid(), current));
        Ok(successor)
    }

    fn wait_ready<'a>(
        &'a self,
        successor: &'a mut Successor,
        _guard: &'a LaunchGuard,
        _within: Duration,
    ) -> BoxFuture<'a, Result<Readiness, LaunchError>> {
        let step = self
            .ready
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Answer::Ready);
        self.entered.notify_one();
        Box::pin(async move {
            Ok(match step {
                Answer::Pending => std::future::pending().await,
                Answer::Ready => Readiness::Ready,
                Answer::NotAnswering => Readiness::NotAnswering,
                Answer::OtherCore => Readiness::OtherCore,
                Answer::Exit(code) => {
                    let handle = successor.handle();
                    handle.kill_now();
                    while !handle.has_exited() {
                        tokio::task::yield_now().await;
                    }
                    Readiness::Exited(ExitStatus::from_raw(code << 8))
                }
            })
        })
    }

    fn current_binary(&self) -> CoreBinary {
        self.launcher.binary().clone()
    }
}

pub(super) struct Rig {
    pub dir: test_socket_dir::SplitDir,
    pub core: FakeCore,
    pub launcher: Arc<Launcher>,
    pub client: WorkbenchClient,
    pub shared: Arc<Mutex<Shared>>,
    /// Every core and window the slots of this test started; ended when the test ends.
    pub children: ChildLog,
}

impl Rig {
    pub async fn new() -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let identity = ConfigIdentity::new(dir.path()).unwrap();
        let socket = dir.sockets().join("core");
        let binary = dir.path().join("current-core");
        script(&binary, "exec sleep 3600\n");
        let mut capabilities = Capability::IMPLEMENTED.to_vec();
        if !capabilities.contains(&Capability::SafeRestart) {
            capabilities.push(Capability::SafeRestart);
        }
        let core = FakeCore::start_as(&socket, 7, capabilities, identity.identity());
        let mut config = ClientConfig::new(
            ClientId::new("update-test-gui").unwrap(),
            BuildInfo {
                name: "update-test".into(),
                version: "0".into(),
                revision: None,
            },
        );
        config.local_surface = Some(LocalSurface::Desktop);
        let launcher = Arc::new(
            Launcher::with_socket(
                identity,
                CoreBinary::explicit(&binary).unwrap(),
                config,
                socket.clone(),
            )
            .unwrap(),
        );
        let transport = UnixTransport::connect(&socket).await.unwrap();
        let client = WorkbenchClient::connect(transport, launcher.client_config().clone())
            .await
            .unwrap();
        let children = ChildLog::default();
        let shared = Arc::new(Mutex::new(Shared::default()));
        shared.lock().unwrap().update.slot.observe(children.clone());
        Self {
            dir,
            core,
            launcher,
            client,
            shared,
            children,
        }
    }

    /// A launcher of the same configuration and socket, for an actor that owns its own.
    pub fn another_launcher(&self) -> Launcher {
        Launcher::with_socket(
            ConfigIdentity::new(self.path()).unwrap(),
            self.launcher.binary().clone(),
            self.launcher.client_config().clone(),
            self.dir.sockets().join("core"),
        )
        .unwrap()
    }

    pub fn slot(&self) -> Arc<super::hold::Slot> {
        self.shared.lock().unwrap().update.slot.clone()
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// An output as Prepare would have inspected it, whose core appends to `core-started` and
    /// whose window is `gui_body` (see the `gui_*` scripts).
    pub fn output(&self, name: &str, gui_body: &str) -> Prepared {
        let root = self.path().join(name);
        std::fs::create_dir_all(root.join("bin")).unwrap();
        script(
            &root.join("bin/core"),
            &format!(
                "printf x >> '{0}/{name}-core-started'\nexec sleep 3600\n",
                self.path().display()
            ),
        );
        script(&root.join("bin/gui"), gui_body);
        let root = std::fs::canonicalize(root).unwrap();
        Prepared {
            target: "t".into(),
            epoch: InstanceEpoch(self.core.epoch),
            gui: update_paths::inspect(&root, Path::new("bin/gui")).unwrap(),
            core: update_paths::inspect(&root, Path::new("bin/core")).unwrap(),
            root,
            link: None,
            schema_upgrade: None,
            hold: Duration::from_secs(3600),
            current: "current".into(),
            new_name: "new".into(),
        }
    }

    pub fn flow(
        &self,
        prepared: Prepared,
        ops: Arc<TestOps>,
        timing: Timing,
    ) -> (Flow, UnboundedSender<Choice>) {
        let guard = Arc::new(LaunchGuard::acquire(self.launcher.config()).unwrap());
        let slot = self.shared.lock().unwrap().update.slot.clone();
        assert!(slot.hold_guard(guard.clone()).is_ok());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.shared.lock().unwrap().update.choices = Some(tx.clone());
        let flow = Flow::new(
            ops,
            self.shared.clone(),
            egui::Context::default(),
            self.client.clone(),
            prepared,
            self.path().to_path_buf(),
            slot,
            guard,
            rx,
            timing,
        );
        (flow, tx)
    }

    pub fn run(
        &self,
        prepared: Prepared,
        ops: Arc<TestOps>,
        timing: Timing,
    ) -> (JoinHandle<End>, UnboundedSender<Choice>) {
        let (flow, tx) = self.flow(prepared, ops, timing);
        let slot = self.shared.lock().unwrap().update.slot.clone();
        let task = tokio::spawn(flow.run());
        slot.set_task(task.abort_handle());
        (task, tx)
    }

    /// Wait until the shared state satisfies `ready`.
    pub async fn until(&self, ready: impl Fn(&Shared) -> bool) {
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

    pub async fn flow_view(&self, ready: impl Fn(&FlowView) -> bool) -> FlowView {
        self.until(|s| matches!(&s.update.view, View::Flow(f) if ready(f)))
            .await;
        self.view()
    }

    pub fn view(&self) -> FlowView {
        match &self.shared.lock().unwrap().update.view {
            View::Flow(flow) => (**flow).clone(),
            other => panic!("not a flow view: {other:?}"),
        }
    }

    /// The clean stop the update sent, once the core has read it.
    pub async fn stop_request(&self) -> (usize, RequestCleanStop) {
        let find = |s: &actor_core::State| {
            s.seen.iter().find_map(|seen| match &seen.body {
                RequestBody::Command(Command::Lifecycle(LifecycleCommand::Restart(
                    RestartCommand::Request(RestartRequest::CleanStop(request)),
                ))) => Some((seen.conn, request.clone())),
                _ => None,
            })
        };
        self.core.wait_for(|s| find(s).is_some()).await;
        find(&self.core.state()).unwrap()
    }

    pub fn notice(&self, conn: usize, request: &RequestCleanStop, fact: StopFact) {
        self.core.push_stop(
            conn,
            StopNotice {
                core_epoch: request.expected_core_epoch,
                operation_id: request.operation_id.clone(),
                fact,
            },
        );
    }

    pub fn accept(&self, conn: usize, request: &RequestCleanStop) {
        self.notice(conn, request, StopFact::OwnerAccepted { observation: None });
    }

    pub fn seal(&self, conn: usize, request: &RequestCleanStop) {
        self.notice(
            conn,
            request,
            StopFact::Terminal {
                outcome: StopTerminal::Sealed {
                    seal_id: actor_core::id("seal-1"),
                    seal_revision: Revision(1),
                },
            },
        );
    }

    /// The guard can be taken: nothing holds it any more.
    pub fn guard_is_free(&self) -> bool {
        LaunchGuard::acquire(self.launcher.config()).is_ok()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        // Exactly the cores and windows the slots registered, by the descriptors opened when they
        // were: a number read back from a file could by now be another child of this process.
        self.children.end(rustix::process::Signal::KILL);
    }
}

/// A window that reports the core it was told to expect. It writes through /dev/fd: a
/// redirection to a descriptor number of ten or more is not portable across `sh`, and a test
/// process under load has such numbers. The window stays until it is ended.
pub(super) fn gui_reports(dir: &Path) -> String {
    format!(
        "echo \"$*\" >> '{0}/gui-args'\nFD=; PID=\nwhile [ $# -gt 0 ]; do case \"$1\" in --update-handoff-fd) FD=\"$2\"; shift;; --expect-core-pid) PID=\"$2\"; shift;; esac; shift; done\necho $PID > /dev/fd/$FD\nexec sleep 3600\n",
        dir.display()
    )
}

/// A window that reports another pid.
pub(super) fn gui_reports_other(dir: &Path) -> String {
    format!(
        "echo x >> '{0}/gui-args'\nFD=\nwhile [ $# -gt 0 ]; do case \"$1\" in --update-handoff-fd) FD=\"$2\"; shift;; esac; shift; done\necho 1 > /dev/fd/$FD\nexec sleep 3600\n",
        dir.display()
    )
}

/// A window that says nothing and stays.
pub(super) fn gui_silent(dir: &Path) -> String {
    format!("echo x >> '{0}/gui-args'\nexec sleep 3600\n", dir.display())
}

/// A window that ends at once without a report.
pub(super) fn gui_exits(dir: &Path, code: i32) -> String {
    format!("echo x >> '{0}/gui-args'\nexit {code}\n", dir.display())
}

/// Timings short enough for a test that has to reach a deadline.
pub(super) fn quick() -> Timing {
    Timing {
        await_exit: Duration::from_millis(50),
        ready: Duration::from_millis(50),
        report: Duration::from_secs(120),
        term_grace: Duration::from_millis(500),
        kill_wait: Duration::from_millis(500),
        tick: Duration::from_millis(20),
        gui_grace: Duration::from_millis(500),
    }
}

mod hold_tests {
    use super::*;
    use crate::core_client::update::hold::{GuiChild, Slot, SpawnError};

    fn start(rig: &Rig, guard: &LaunchGuard) -> Result<Successor, LaunchError> {
        rig.launcher
            .spawn_under(guard, rig.launcher.binary(), &EnvPolicy::current())
    }

    fn held(rig: &Rig) -> Slot {
        let slot = Slot::default();
        slot.observe(rig.children.clone());
        let guard = Arc::new(LaunchGuard::acquire(rig.launcher.config()).unwrap());
        assert!(slot.hold_guard(guard).is_ok());
        slot
    }

    // Given: a window that is closing
    // When: a core or a window is started afterwards
    // Then: nothing is started, and the guard is not taken again
    #[tokio::test]
    async fn nothing_is_started_once_the_window_closed() {
        let rig = Rig::new().await;
        let slot = held(&rig);
        slot.close_within(Duration::ZERO);
        let core = slot.spawn_core(|_| panic!("a core was started after the close"));
        assert!(matches!(core, Err(SpawnError::Closed)));
        let gui = slot.spawn_gui(|| panic!("a window was started after the close"));
        assert!(matches!(gui, Err(SpawnError::Closed)));
        assert!(
            slot.hold_guard(Arc::new(
                LaunchGuard::acquire(rig.launcher.config()).unwrap()
            ))
            .is_err()
        );
        assert_eq!(slot.spawns(), (0, 0));
    }

    // Given: a core that was started and has not answered
    // When: the window closes
    // Then: the core is ended and the guard is let go
    #[tokio::test]
    async fn closing_ends_a_core_that_has_not_answered_and_lets_go_of_the_guard() {
        let rig = Rig::new().await;
        let slot = held(&rig);
        let successor = slot.spawn_core(|guard| start(&rig, guard)).unwrap();
        let handle = successor.handle();
        assert!(!handle.has_exited());
        slot.close();
        assert!(handle.has_exited());
        assert!(!slot.holds_guard());
        assert!(rig.guard_is_free(), "the core is gone and so is the guard");
    }

    // Given: the window closing while a core is being started
    // When: the start has begun before the close
    // Then: the core is registered before the close can look, so the close ends it
    #[tokio::test]
    async fn a_core_started_while_the_window_closes_is_ended_by_the_close() {
        let rig = Rig::new().await;
        let slot = Arc::new(held(&rig));
        let (inside_tx, inside_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        let starter = {
            let (slot, launcher) = (slot.clone(), rig.launcher.clone());
            std::thread::spawn(move || {
                slot.spawn_core(|guard| {
                    inside_tx.send(()).unwrap();
                    go_rx.recv().unwrap();
                    launcher.spawn_under(guard, launcher.binary(), &EnvPolicy::current())
                })
                .map(|successor| successor.handle())
            })
        };
        inside_rx.recv().unwrap();
        let closer = {
            let slot = slot.clone();
            std::thread::spawn(move || slot.close())
        };
        go_tx.send(()).unwrap();
        let handle = starter
            .join()
            .unwrap()
            .expect("the start began before the close");
        closer.join().unwrap();
        assert!(handle.has_exited(), "no core is left behind by the close");
        assert!(!slot.holds_guard());
    }

    // Given: a close that cannot confirm the core is gone
    // When: the wait is not allowed to last
    // Then: the close still returns and the guard is let go
    #[tokio::test]
    async fn a_close_does_not_wait_for_a_core_that_will_not_go() {
        let rig = Rig::new().await;
        let slot = held(&rig);
        let successor = slot.spawn_core(|guard| start(&rig, guard)).unwrap();
        slot.close_within(Duration::ZERO);
        assert!(!slot.holds_guard());
        drop(successor);
    }

    // Given: a core and a window a slot started, another child of the same process, and a PID file
    //       that names that other child
    // When: the registered children are ended, twice
    // Then: the registered ones are gone, the other child is alive, and the second end does nothing
    #[tokio::test]
    async fn ending_the_registered_children_touches_no_other_child_of_the_process() {
        let rig = Rig::new().await;
        let slot = held(&rig);
        let successor = slot.spawn_core(|guard| start(&rig, guard)).unwrap();
        let window = std::process::Command::new("sleep")
            .arg("3600")
            .spawn()
            .unwrap();
        let gui = slot.spawn_gui(|| Ok(GuiChild::new(window))).unwrap();
        let mut other = std::process::Command::new("sleep")
            .arg("3600")
            .spawn()
            .unwrap();
        // What a PID file would say: the number of a child that is not the update's.
        std::fs::write(rig.path().join("pids"), format!("{}\n", other.id())).unwrap();
        assert_eq!(rig.children.cores(), 1);

        rig.children.end(rustix::process::Signal::KILL);
        assert!(successor.handle().has_exited());
        assert!(!gui.alive());
        assert!(
            other.try_wait().unwrap().is_none(),
            "another child is left alone"
        );

        // Everything is collected now; a second end has nothing to name, and so touches nothing.
        rig.children.end(rustix::process::Signal::KILL);
        assert!(other.try_wait().unwrap().is_none());
        other.kill().unwrap();
        other.wait().unwrap();
    }

    // Given: a new window that was started
    // When: the window closes
    // Then: the new window is left alone: it is the result of the update
    #[tokio::test]
    async fn closing_leaves_the_new_window_alone() {
        let rig = Rig::new().await;
        let slot = held(&rig);
        let child = std::process::Command::new("sleep")
            .arg("3600")
            .spawn()
            .unwrap();
        let gui = slot.spawn_gui(|| Ok(GuiChild::new(child))).unwrap();
        slot.close();
        assert!(gui.alive());
        // The test ends it with the rest of what the slot registered, when the rig goes.
    }
}

mod close_tests {
    use super::*;

    // Given: an update waiting for a core it started, and the window closing
    // When: the close overlaps the end of the task that runs the update
    // Then: the core is ended, the task is gone, and the guard is let go
    #[tokio::test]
    async fn closing_the_window_ends_the_update_and_the_core_it_is_waiting_for() {
        let rig = Rig::new().await;
        let prepared = rig.output("new", &gui_silent(rig.path()));
        let ops = TestOps::new(&rig.launcher, &[Answer::Pending], &[true]);
        let (task, _choices) = rig.run(prepared, ops.clone(), quick());
        let (conn, request) = rig.stop_request().await;
        rig.accept(conn, &request);
        rig.seal(conn, &request);
        ops.entered.notified().await;
        let slot = rig.slot();
        let closer = std::thread::spawn(move || slot.close());
        closer.join().unwrap();
        assert!(task.await.unwrap_err().is_cancelled());
        let pid = ops.pid(0);
        let alive = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap())
            .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok());
        assert!(!alive, "the core that had not answered is gone");
        assert!(rig.guard_is_free());
        assert_eq!(rig.slot().spawns(), (1, 0));
    }
}

mod panel_tests {
    use super::*;
    use crate::core_client::{
        connection::Action,
        update::{
            Button, Counts, Line, StepState, Tone, UpdateAction, UpdateState,
            install::Installation,
            panel::{Env, show_with_installation},
        },
    };
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };
    use workbench_protocol::handshake::ActivityCounts;
    use workbench_protocol::namespaces::lifecycle::update::SchemaUpgrade;

    struct State {
        update: UpdateState,
        tx: tokio::sync::mpsc::Sender<Action>,
        env: Env,
        installation: Installation,
    }

    fn harness(
        update: UpdateState,
        env: Env,
    ) -> (Harness<'static, State>, tokio::sync::mpsc::Receiver<Action>) {
        harness_with_installation(update, env, super::super::install::current())
    }

    fn harness_with_installation(
        update: UpdateState,
        env: Env,
        installation: Installation,
    ) -> (Harness<'static, State>, tokio::sync::mpsc::Receiver<Action>) {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let mut window = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(560.0, 700.0))
            .build_ui_state(
                |ui, state: &mut State| {
                    let env = state.env;
                    show_with_installation(
                        ui,
                        &mut state.update,
                        env,
                        &state.tx,
                        state.installation,
                        |ui| {
                            ui.label("stop tab content");
                        },
                    );
                },
                State {
                    update,
                    tx,
                    env,
                    installation,
                },
            );
        crate::theme::style::install_preset(
            &window.ctx,
            crate::theme::style::ThemePreset::Graphite,
        );
        window.run_steps(2);
        (window, rx)
    }

    /// Everything queued is the read of the update targets: no stop and no build.
    fn only_reads(rx: &mut tokio::sync::mpsc::Receiver<Action>) -> bool {
        std::iter::from_fn(|| rx.try_recv().ok())
            .all(|action| matches!(action, Action::Update(UpdateAction::Targets)))
    }

    fn env() -> Env {
        Env {
            connected: true,
            syncing: false,
            stop_started: false,
            available: true,
            projection: 3,
        }
    }

    fn prepared(upgrade: bool) -> Box<Prepared> {
        Box::new(Prepared {
            target: "t".into(),
            epoch: InstanceEpoch(7),
            root: "/out".into(),
            gui: update_paths::Entry {
                path: "/out/g".into(),
                identity: identity(),
            },
            core: update_paths::Entry {
                path: "/out/c".into(),
                identity: identity(),
            },
            link: None,
            schema_upgrade: upgrade.then_some(SchemaUpgrade { from: 1, to: 2 }),
            hold: Duration::from_secs(300),
            current: "evorch-gui-0.1".into(),
            new_name: "evorch-gui-0.2".into(),
        })
    }

    fn identity() -> workbench_protocol::namespaces::lifecycle::update::FileIdentity {
        workbench_protocol::namespaces::lifecycle::update::FileIdentity {
            dev: 1,
            ino: 1,
            size: 1,
            ctime_sec: 1,
            ctime_nsec: 0,
        }
    }

    fn confirming(counts: Option<Counts>, upgrade: bool) -> UpdateState {
        UpdateState {
            view: View::Confirming {
                prepared: prepared(upgrade),
                counts,
            },
            ..UpdateState::default()
        }
    }

    // Given: the confirmation of an update
    // When: work is running, and the database would be upgraded
    // Then: the counts and both warnings are shown, and nothing stops until "Update now"
    #[test]
    fn the_confirmation_shows_what_is_running_and_stops_only_when_accepted() {
        let counts = Counts {
            working: 3,
            shell_jobs: 0,
            waiting: 1,
            others: 2,
        };
        let (mut window, mut rx) = harness(confirming(Some(counts), true), env());
        window.get_by_label_contains("3 runs working · 1 waiting for you");
        window.get_by_label_contains("2 other clients connected");
        window.get_by_label("Some work may not resume and may need your review.");
        window.get_by_label_contains("The database will be upgraded (v1 → v2).");
        window
            .get_by_label("If the new build then fails to start, this build may not start either.");
        assert!(
            only_reads(&mut rx),
            "nothing but the read of the targets is sent before the person accepts"
        );
        window.get_by_label("Update now").click();
        window.run();
        match rx.try_recv() {
            Ok(Action::Update(UpdateAction::Start {
                projection: 3,
                counts: sent,
                ..
            })) => assert_eq!(sent, counts),
            _ => panic!("Update now sends the start with the confirmed counts"),
        }
    }

    // Given: what the core reports while one run is working and has a shell job running
    // When: it becomes the confirmation's counts and is shown
    // Then: it is one run working with one shell job beside it (not two runs), and a shell job
    //       alone is still work; with no shell job nothing is said of one
    #[test]
    fn a_shell_job_is_told_beside_the_runs_and_not_as_one_of_them() {
        use super::super::actor::counts_of;
        let running = |turns, shell_jobs| ActivityCounts {
            turns,
            shell_jobs,
            tool_calls: 0,
            waiting_lanes: 0,
            clients: 2,
        };
        let counts = counts_of(&running(1, 1));
        assert_eq!(
            (counts.working, counts.shell_jobs, counts.others),
            (1, 1, 1)
        );
        let (window, _rx) = harness(confirming(Some(counts), false), env());
        window.get_by_label_contains("1 run working · 1 shell job · 0 waiting for you");
        assert!(window.query_by_label_contains("No running work").is_none());

        let counts = counts_of(&running(0, 2));
        let (window, _rx) = harness(confirming(Some(counts), false), env());
        window.get_by_label_contains("0 runs working · 2 shell jobs · 0 waiting for you");
        assert!(window.query_by_label_contains("No running work").is_none());

        // The re-reading before the stop compares the counts as a whole: a job that appeared after
        // the person confirmed is a change of what was confirmed.
        assert_ne!(counts_of(&running(1, 0)), counts_of(&running(1, 1)));

        let counts = counts_of(&running(1, 0));
        let (window, _rx) = harness(confirming(Some(counts), false), env());
        window.get_by_label_contains("1 run working · 0 waiting for you");
        assert!(window.query_by_label_contains("shell job").is_none());
    }

    // Given: a confirmation with no running work, or one still being read
    // When: it is shown
    // Then: no work still asks for the confirmation; a count that is not read cannot be accepted
    #[test]
    fn a_confirmation_with_no_work_is_still_asked_and_an_unread_one_cannot_be_accepted() {
        let (window, _rx) = harness(
            confirming(
                Some(Counts {
                    working: 0,
                    shell_jobs: 0,
                    waiting: 0,
                    others: 0,
                }),
                false,
            ),
            env(),
        );
        window.get_by_label_contains("No running work.");
        assert!(window.query_by_label_contains("other clients").is_none());
        assert!(
            window
                .query_by_label_contains("database will be upgraded")
                .is_none()
        );
        assert!(
            !window
                .get_by_label("Update now")
                .accesskit_node()
                .is_disabled()
        );

        let (mut window, mut rx) = harness(confirming(None, false), env());
        assert!(
            window
                .get_by_label("Update now")
                .accesskit_node()
                .is_disabled()
        );
        window.get_by_label("Update now").click();
        window.run();
        assert!(only_reads(&mut rx), "an unread count is never accepted");
    }

    // Given: a confirmation
    // When: it is cancelled
    // Then: the prepared build is shown again, still to be accepted
    #[test]
    fn cancelling_the_confirmation_returns_to_the_prepared_build() {
        let (mut window, _rx) = harness(
            confirming(
                Some(Counts {
                    working: 1,
                    shell_jobs: 0,
                    waiting: 0,
                    others: 0,
                }),
                false,
            ),
            env(),
        );
        window.get_by_label("Cancel").click();
        window.run();
        assert!(matches!(window.state().update.view, View::Prepared(_)));
        window.get_by_label("Update & restart…");
        window.get_by_label("Discard");
    }

    // Given: two update targets
    // When: the second is chosen in the Update tab and Build is pressed
    // Then: that target is built, which the restart that follows goes into (the Restart tab
    //       has no target choice of its own)
    #[test]
    fn the_target_of_an_update_is_chosen_in_the_update_tab() {
        let state = UpdateState {
            targets: Some(super::super::Targets {
                epoch: InstanceEpoch(7),
                ids: vec!["nix-flake".into(), "other".into()],
            }),
            selected: Some("nix-flake".into()),
            serial: 4,
            targets_asked: Some(4),
            ..UpdateState::default()
        };
        let (mut window, mut rx) = harness(state, env());
        let combo = window.get_by_role(egui::accesskit::Role::ComboBox);
        assert_eq!(combo.accesskit_node().value().as_deref(), Some("nix-flake"));
        combo.click();
        window.run_steps(3);
        window
            .get_by_role_and_label(egui::accesskit::Role::Button, "other")
            .click();
        window.run_steps(3);
        window.get_by_label("Build").click();
        window.run_steps(3);

        let asked: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let [Action::Update(UpdateAction::Build { target, serial: 4 })] = asked.as_slice() else {
            panic!(
                "expected one Build of the chosen target, got {} actions",
                asked.len()
            );
        };
        assert_eq!(target, "other");
    }

    // Given: the tab with a failed build, a missing facade, and a Stop already sent
    // When: it is shown
    // Then: Build is unavailable with the reason, and a failure says the core was not stopped
    #[test]
    fn the_tab_says_why_it_cannot_build_and_that_a_failed_build_stopped_nothing() {
        let state = UpdateState {
            targets: Some(super::super::Targets {
                epoch: InstanceEpoch(7),
                ids: vec!["nix".into()],
            }),
            selected: Some("nix".into()),
            error: Some("Build failed: nix exited with 1.".into()),
            ..UpdateState::default()
        };
        let (window, _rx) = harness(state, env());
        window.get_by_label_contains("Build failed: nix exited with 1.");
        window.get_by_label_contains("The core was not stopped.");
        assert!(!window.get_by_label("Build").accesskit_node().is_disabled());

        for (change, reason) in [
            (
                Env {
                    connected: false,
                    ..env()
                },
                "Connect to the core to use Update.",
            ),
            (
                Env {
                    syncing: true,
                    ..env()
                },
                "Syncing… Try again when it finishes.",
            ),
            (
                Env {
                    stop_started: true,
                    ..env()
                },
                "A stop was already sent on this connection.",
            ),
            (
                Env {
                    available: false,
                    ..env()
                },
                "This core does not offer Update.",
            ),
        ] {
            let (window, _rx) = harness(UpdateState::default(), change);
            window.get_by_label(reason);
            assert!(
                window.get_by_label("Build").accesskit_node().is_disabled(),
                "{reason}"
            );
        }
    }

    // Given: a failure that holds the guard
    // When: it is shown and a choice is clicked
    // Then: the choices of that row are offered, the primary one first, and the click is the choice
    #[test]
    fn a_failure_offers_its_choices_and_a_click_is_the_choice() {
        let (tx, mut choices) = tokio::sync::mpsc::unbounded_channel();
        let flow = FlowView {
            steps: [StepState::Done, StepState::Failed, StepState::Pending],
            lines: vec![Line::new(
                Tone::Error,
                "New core failed to start (exit 101).",
            )],
            hold_until: Some(std::time::Instant::now() + Duration::from_secs(272)),
            choices: vec![
                Button {
                    choice: Choice::StartCurrent,
                    label: "Start current build".into(),
                    tip: None,
                },
                Button {
                    choice: Choice::Retry,
                    label: "Retry".into(),
                    tip: None,
                },
                Button {
                    choice: Choice::EndUpdate,
                    label: "End update".into(),
                    tip: None,
                },
            ],
            primary: true,
            busy: false,
            ..FlowView::new()
        };
        let state = UpdateState {
            view: View::Flow(Box::new(flow)),
            choices: Some(tx),
            ..UpdateState::default()
        };
        let (mut window, _rx) = harness(state, env());
        window.get_by_label("Stop core");
        window.get_by_label("New core failed to start (exit 101).");
        window.get_by_label_contains("Auto-start by other clients paused");
        window.get_by_label("Retry").click();
        window.run();
        assert_eq!(choices.try_recv().unwrap(), Choice::Retry);
        window.get_by_label("Start current build").click();
        window.run();
        assert_eq!(choices.try_recv().unwrap(), Choice::StartCurrent);
    }

    // Given: the core is stopping for an update
    // When: the tab is shown
    // Then: it carries the Stop tab's text for the stop
    #[test]
    fn while_the_core_stops_the_tab_shows_what_the_stop_tab_shows() {
        let flow = FlowView {
            stopping: true,
            ..FlowView::new()
        };
        let state = UpdateState {
            view: View::Flow(Box::new(flow)),
            ..UpdateState::default()
        };
        let (window, _rx) = harness(state, env());
        window.get_by_label("stop tab content");
        window.get_by_label("Reconnect is paused until the update ends.");
    }

    // Given: an update that ended and left this window without a core
    // When: it is shown
    // Then: the state is told once (the note) and Reconnect is offered
    #[test]
    fn an_ended_update_tells_that_the_window_is_not_connected_once() {
        let flow = FlowView {
            note: Some("This window is not connected."),
            reconnect: true,
            ..FlowView::new()
        };
        let state = UpdateState {
            view: View::Flow(Box::new(flow)),
            ..UpdateState::default()
        };
        let (mut window, mut actions) = harness(state, env());
        // `get_by_label` fails when the label is on screen more than once.
        window.get_by_label("This window is not connected.");
        window.get_by_label("Reconnect").click();
        window.run_steps(3);
        let sent: Vec<_> = std::iter::from_fn(|| actions.try_recv().ok()).collect();
        assert!(
            sent.iter()
                .any(|action| matches!(action, Action::Reconnect))
        );
    }
    // Given: a core that lists no update target, and a build that is not in the Nix store
    // When: the tab is drawn
    // Then: it says what Update needs and offers neither Build nor a form
    #[test]
    fn without_a_target_a_build_that_is_not_nix_is_told_what_update_needs() {
        let state = UpdateState {
            targets: Some(super::super::Targets {
                epoch: InstanceEpoch(7),
                ids: vec![],
            }),
            ..UpdateState::default()
        };
        let (window, mut rx) = harness(state, env());
        use crate::core_client::update::preset_form::{CONFIGURE_TARGET, PRESET_OFFERED};
        if PRESET_OFFERED
            && crate::core_client::update::install::current()
                == crate::core_client::update::install::Installation::Nix
        {
            return;
        }
        window.get_by_label("No update target");
        window.get_by_label(if PRESET_OFFERED {
            "Update needs Nix."
        } else {
            CONFIGURE_TARGET
        });
        assert!(window.query_by_label("Build").is_none());
        assert!(window.query_by_label("Add Nix flake target…").is_none());
        assert!(only_reads(&mut rx));
    }

    // Given: the form that adds the first target, open on a connected tab
    // When: it is added as it stands
    // Then: the preset's own flake is asked for on this connection, once, and the form cannot
    // ask again while the save is under way
    #[test]
    fn the_form_asks_for_the_preset_as_it_stands_and_only_once() {
        let mut state = UpdateState {
            targets: Some(super::super::Targets {
                epoch: InstanceEpoch(7),
                ids: vec![],
            }),
            serial: 4,
            targets_asked: Some(4),
            ..UpdateState::default()
        };
        state.add_form = Some(super::super::preset_form::PresetForm::new(vec![
            "/usr/bin/nix".into(),
        ]));
        let (mut window, mut rx) = harness(state, env());
        window.get_by_label("Add Nix flake target");
        window.get_by_label("Add target").click();
        window.run_steps(3);
        assert!(window.state().update.add_saving);
        let asked: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let [Action::Update(UpdateAction::AddTarget { serial, input })] = asked.as_slice() else {
            panic!("expected one AddTarget, got {} actions", asked.len());
        };
        assert_eq!(*serial, 4);
        assert_eq!(input.flake, "github:turtton/evorch");
        assert_eq!(input.nix, "/usr/bin/nix");
        window.get_by_label("Add target").click();
        window.run_steps(3);
        assert!(rx.try_recv().is_err(), "a save is already under way");
    }
}

mod actor_tests {
    use super::*;
    use crate::core_client::{
        connection::{Action, serve},
        update::{UpdateAction, handoff::Expect},
    };
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use workbench_protocol::{
        envelope::RequestBody,
        namespaces::lifecycle::{
            LifecycleQuery,
            update::{PreparedPath, UpdatePrepared, UpdateQuery},
        },
        queries::Query,
    };

    fn prepared_reply(rig: &Rig) -> UpdatePrepared {
        let output = rig.output("built", &gui_silent(rig.path()));
        let path = |entry: &update_paths::Entry| PreparedPath {
            path: entry.path.display().to_string(),
            identity: entry.identity,
        };
        UpdatePrepared {
            target_id: actor_core::id("nix"),
            core_epoch: InstanceEpoch(rig.core.epoch),
            root: output.root.display().to_string(),
            gui: path(&output.gui),
            core: path(&output.core),
            link: None,
            schema_upgrade: None,
            hold_secs: 300,
        }
    }

    fn targets_asked(state: &actor_core::State) -> usize {
        state
            .seen
            .iter()
            .filter(|seen| {
                matches!(
                    &seen.body,
                    RequestBody::Query(Query::Lifecycle(LifecycleQuery::Update(
                        UpdateQuery::Targets
                    )))
                )
            })
            .count()
    }

    // Given: a build that is under way on the core
    // When: another action is sent to the connection
    // Then: it is served meanwhile, and the actor ends with the window while the build runs
    #[tokio::test]
    async fn a_build_in_flight_does_not_hold_up_the_connection() {
        let rig = Rig::new().await;
        rig.core.state().update_targets = Some(vec!["nix".into()]);
        rig.core.state().prepare = actor_core::PrepareMode::Silent;
        let shared = rig.shared.clone();
        let (actions, rx) = tokio::sync::mpsc::channel(16);
        let actor = tokio::spawn(serve(
            rig.another_launcher(),
            rx,
            shared.clone(),
            egui::Context::default(),
        ));
        rig.until(|s| s.connected).await;
        actions
            .send(Action::Update(UpdateAction::Targets))
            .await
            .unwrap();
        rig.until(|s| s.update.targets.is_some()).await;
        let serial = shared.lock().unwrap().update.serial;
        actions
            .send(Action::Update(UpdateAction::Build {
                target: "nix".into(),
                serial,
            }))
            .await
            .unwrap();
        rig.until(|s| matches!(s.update.view, View::Building { .. }))
            .await;
        actions
            .send(Action::Update(UpdateAction::Targets))
            .await
            .unwrap();
        rig.core.wait_for(|state| targets_asked(state) == 2).await;
        assert!(matches!(
            shared.lock().unwrap().update.view,
            View::Building { .. }
        ));
        actions.send(Action::Shutdown).await.unwrap();
        actor.await.unwrap();
    }

    // Given: a build the core answers
    // When: the answer arrives on the connection it was asked on
    // Then: the build is prepared; an answer for another connection would be dropped
    #[tokio::test]
    async fn an_answered_build_is_prepared_only_for_the_connection_that_asked() {
        let rig = Rig::new().await;
        rig.core.state().update_targets = Some(vec!["nix".into()]);
        rig.core.state().prepare = actor_core::PrepareMode::Reply(Box::new(prepared_reply(&rig)));
        let shared = rig.shared.clone();
        let (actions, rx) = tokio::sync::mpsc::channel(16);
        let actor = tokio::spawn(serve(
            rig.another_launcher(),
            rx,
            shared.clone(),
            egui::Context::default(),
        ));
        rig.until(|s| s.connected).await;
        actions
            .send(Action::Update(UpdateAction::Targets))
            .await
            .unwrap();
        rig.until(|s| s.update.targets.is_some()).await;
        let serial = shared.lock().unwrap().update.serial;
        // A build asked on a connection that is no longer this one is not run at all.
        actions
            .send(Action::Update(UpdateAction::Build {
                target: "nix".into(),
                serial: serial + 1,
            }))
            .await
            .unwrap();
        actions
            .send(Action::Update(UpdateAction::Build {
                target: "nix".into(),
                serial,
            }))
            .await
            .unwrap();
        rig.until(|s| matches!(s.update.view, View::Prepared(_)))
            .await;
        let prepared = match &shared.lock().unwrap().update.view {
            View::Prepared(prepared) => prepared.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(prepared.new_name, "built");
        let prepares = rig
            .core
            .commands()
            .iter()
            .filter(|c| matches!(c, Command::Lifecycle(LifecycleCommand::Update(_))))
            .count();
        assert_eq!(prepares, 1);
        actions.send(Action::Shutdown).await.unwrap();
        actor.await.unwrap();
    }

    fn cold_launcher(split: &test_socket_dir::SplitDir) -> (Launcher, PathBuf) {
        let dir = split.path();
        let identity = ConfigIdentity::new(dir).unwrap();
        let socket = split.sockets().join("none");
        let marker = dir.join("started");
        let binary = dir.join("core");
        script(&binary, &format!("printf x >> '{}'\n", marker.display()));
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = ClientConfig::new(
            ClientId::new("handoff-test").unwrap(),
            BuildInfo {
                name: "t".into(),
                version: "0".into(),
                revision: None,
            },
        );
        config.local_surface = Some(LocalSurface::Desktop);
        let launcher = Launcher::with_socket(
            identity,
            CoreBinary::explicit(&binary).unwrap(),
            config,
            socket,
        )
        .unwrap();
        (launcher, marker)
    }

    // Given: no core is running
    // When: a window an update started is told to reconnect, and an ordinary window too
    // Then: only the ordinary window starts a core
    #[tokio::test]
    async fn a_window_an_update_started_only_connects_and_never_starts_a_core() {
        for handoff in [true, false] {
            let dir = test_socket_dir::SplitDir::new();
            let (launcher, marker) = cold_launcher(&dir);
            let shared = Arc::new(Mutex::new(Shared::default()));
            if handoff {
                let (_read, write) = rustix::pipe::pipe().unwrap();
                shared.lock().unwrap().update.handoff =
                    Some(Expect::new(std::fs::File::from(write), 1));
            }
            let (actions, rx) = tokio::sync::mpsc::channel(16);
            let actor = tokio::spawn(serve(
                launcher,
                rx,
                shared.clone(),
                egui::Context::default(),
            ));
            let rig_until = |ready: Box<dyn Fn(&Shared) -> bool + Send>| {
                let shared = shared.clone();
                async move {
                    let changed = shared.lock().unwrap().changed.clone();
                    loop {
                        let notified = changed.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        if ready(&shared.lock().unwrap()) {
                            return;
                        }
                        notified.await;
                    }
                }
            };
            if handoff {
                actions.send(Action::Reconnect).await.unwrap();
                actions.send(Action::Shutdown).await.unwrap();
                actor.await.unwrap();
                assert!(
                    !marker.exists(),
                    "a window an update started started a core"
                );
            } else {
                rig_until(Box::new(|s| {
                    s.status_detail
                        .as_deref()
                        .is_some_and(|e| e.contains("core exited"))
                }))
                .await;
                actions.send(Action::Shutdown).await.unwrap();
                actor.await.unwrap();
                assert!(marker.exists(), "an ordinary window starts the core");
            }
        }
    }
    const DOCUMENT: &str = "version = 3\n[core.restart]\nupdate_hold_secs = 60\n";

    fn input() -> super::super::preset::NixFlake {
        super::super::preset::NixFlake {
            flake: "github:turtton/evorch".into(),
            nix: "/usr/bin/nix".into(),
        }
    }

    fn saves(rig: &Rig) -> Vec<workbench_protocol::namespaces::settings::SaveDocument> {
        rig.core
            .commands()
            .into_iter()
            .filter_map(|command| match command {
                Command::Settings(
                    workbench_protocol::namespaces::settings::SettingsCommand::SaveDocument(save),
                ) => Some(save),
                _ => None,
            })
            .collect()
    }

    /// An actor on `rig`'s core that has read the targets, with the form open and saving.
    async fn adding(
        rig: &Rig,
    ) -> (
        tokio::sync::mpsc::Sender<Action>,
        tokio::task::JoinHandle<()>,
        u64,
    ) {
        rig.core.state().update_targets = Some(vec![]);
        rig.core.state().settings_document = Some(DOCUMENT.to_owned());
        let (actions, rx) = tokio::sync::mpsc::channel(16);
        let actor = tokio::spawn(serve(
            rig.another_launcher(),
            rx,
            rig.shared.clone(),
            egui::Context::default(),
        ));
        rig.until(|s| s.connected).await;
        actions
            .send(Action::Update(UpdateAction::Targets))
            .await
            .unwrap();
        rig.until(|s| s.update.targets.is_some()).await;
        let serial = {
            let mut shared = rig.shared.lock().unwrap();
            shared.update.add_form = Some(super::super::preset_form::PresetForm::new(vec![]));
            shared.update.add_saving = true;
            shared.update.serial
        };
        (actions, actor, serial)
    }

    // Given: a core whose config file has no update target
    // When: the preset is added
    // Then: the file is saved whole with the table added, quoting the revision that was read;
    // the form closes and the tab lists what the core now names
    #[tokio::test]
    async fn the_preset_is_saved_with_the_revision_that_was_read_and_the_targets_read_again() {
        let rig = Rig::new().await;
        let (actions, actor, serial) = adding(&rig).await;
        rig.core.state().update_targets = Some(vec!["nix-flake".into()]);
        actions
            .send(Action::Update(UpdateAction::AddTarget {
                serial,
                input: input(),
            }))
            .await
            .unwrap();
        rig.until(|s| s.update.add_form.is_none()).await;
        {
            let shared = rig.shared.lock().unwrap();
            assert!(!shared.update.add_saving);
            assert_eq!(shared.update.targets.as_ref().unwrap().ids, ["nix-flake"]);
        }
        let saved = saves(&rig);
        assert_eq!(saved.len(), 1);
        assert!(saved[0].text.starts_with(DOCUMENT), "the file as it was");
        assert!(saved[0].text.contains("[core.restart.targets.nix-flake]"));
        assert!(
            !saved[0].text.contains("nix-core"),
            "no restart target is saved with it"
        );
        assert_eq!(
            saved[0].expected_revision,
            workbench_protocol::namespaces::settings::SettingsRevision::from_bytes(&[0; 32])
        );
        actions.send(Action::Shutdown).await.unwrap();
        actor.await.unwrap();
    }

    // Given: a core that is still applying the save when it answers
    // When: the save is asked about
    // Then: its end is read when it comes, and the form closes
    #[tokio::test]
    async fn a_save_the_core_is_still_applying_is_followed_to_its_end() {
        let rig = Rig::new().await;
        let (actions, actor, serial) = adding(&rig).await;
        rig.core.state().save = actor_core::SaveMode::Pending;
        actions
            .send(Action::Update(UpdateAction::AddTarget {
                serial,
                input: input(),
            }))
            .await
            .unwrap();
        rig.until(|s| s.update.add_form.is_none()).await;
        assert_eq!(saves(&rig).len(), 1);
        actions.send(Action::Shutdown).await.unwrap();
        actor.await.unwrap();
    }

    // Given: saves the core refuses, as changed elsewhere and as not allowed
    // When: the preset is added
    // Then: the form stays with what happened, nothing is saved and no target is shown
    #[tokio::test]
    async fn a_refused_save_stays_in_the_form_and_changes_nothing() {
        use workbench_protocol::ErrorCode;
        for (code, text) in [
            (
                ErrorCode::StaleRevision,
                "Settings changed elsewhere. Nothing was saved. Try again.",
            ),
            (
                ErrorCode::PermissionDenied,
                "The core did not allow this save. Nothing was saved.",
            ),
        ] {
            let rig = Rig::new().await;
            let (actions, actor, serial) = adding(&rig).await;
            rig.core.state().save = actor_core::SaveMode::Failed(code);
            actions
                .send(Action::Update(UpdateAction::AddTarget {
                    serial,
                    input: input(),
                }))
                .await
                .unwrap();
            rig.until(|s| !s.update.add_saving).await;
            {
                let shared = rig.shared.lock().unwrap();
                let form = shared.update.add_form.as_ref().expect("the form stays");
                assert_eq!(form.failure(), Some(text));
                assert!(shared.update.targets.as_ref().unwrap().ids.is_empty());
            }
            assert_eq!(
                rig.core.state().settings_document.as_deref(),
                Some(DOCUMENT)
            );
            actions.send(Action::Shutdown).await.unwrap();
            actor.await.unwrap();
        }
    }

    // Given: a config file the core cannot show (too large, or unreadable) and one that is
    // really empty
    // When: the preset is added
    // Then: no save is sent for the first two, which would replace the file with the table
    // alone, and the form says why; the empty file is saved as the table
    #[tokio::test]
    async fn a_file_the_core_does_not_show_is_never_replaced_but_an_empty_one_is_filled() {
        use workbench_protocol::namespaces::settings::SettingsProblem;
        for (problem, text) in [
            (
                SettingsProblem::DocumentTooLarge,
                "The config file is too large to change here. Nothing was saved. Add the target to the file by hand.",
            ),
            (
                SettingsProblem::Unreadable,
                "The config file cannot be read. Nothing was saved.",
            ),
        ] {
            let rig = Rig::new().await;
            let (actions, actor, serial) = adding(&rig).await;
            rig.core.state().settings_problem = Some(problem);
            actions
                .send(Action::Update(UpdateAction::AddTarget {
                    serial,
                    input: input(),
                }))
                .await
                .unwrap();
            rig.until(|s| !s.update.add_saving).await;
            {
                let shared = rig.shared.lock().unwrap();
                let form = shared.update.add_form.as_ref().expect("the form stays");
                assert_eq!(form.failure(), Some(text), "{problem:?}");
            }
            assert!(saves(&rig).is_empty(), "{problem:?}: nothing was sent");
            assert_eq!(
                rig.core.state().settings_document.as_deref(),
                Some(DOCUMENT)
            );
            actions.send(Action::Shutdown).await.unwrap();
            actor.await.unwrap();
        }

        let rig = Rig::new().await;
        let (actions, actor, serial) = adding(&rig).await;
        rig.core.state().settings_document = Some(String::new());
        actions
            .send(Action::Update(UpdateAction::AddTarget {
                serial,
                input: input(),
            }))
            .await
            .unwrap();
        rig.until(|s| s.update.add_form.is_none()).await;
        let saved = saves(&rig);
        assert_eq!(saved.len(), 1);
        assert!(
            saved[0]
                .text
                .starts_with("[core.restart.targets.nix-flake]")
        );
        actions.send(Action::Shutdown).await.unwrap();
        actor.await.unwrap();
    }

    // Given: a request made on a connection that is no longer this one
    // When: it reaches the actor
    // Then: nothing is read or saved
    #[tokio::test]
    async fn a_save_asked_on_another_connection_is_not_made() {
        let rig = Rig::new().await;
        let (actions, actor, serial) = adding(&rig).await;
        actions
            .send(Action::Update(UpdateAction::AddTarget {
                serial: serial + 1,
                input: input(),
            }))
            .await
            .unwrap();
        actions
            .send(Action::Update(UpdateAction::Targets))
            .await
            .unwrap();
        rig.core.wait_for(|state| targets_asked(state) == 2).await;
        assert!(saves(&rig).is_empty());
        actions.send(Action::Shutdown).await.unwrap();
        actor.await.unwrap();
    }
}

mod link_tests {
    use super::*;
    use crate::core_client::{
        connection::{Action, serve},
        update::{UpdateAction, record},
    };
    use workbench_protocol::namespaces::lifecycle::update::{PreparedPath, UpdatePrepared};

    // Given: a prepared build that owns an out-link
    // When: it is discarded, the connection it was prepared on ends, or the window is closed
    // Then: the link is removed, and only that link
    #[tokio::test]
    async fn a_prepared_build_that_is_dropped_takes_its_link_with_it() {
        for mode in ["discard", "the core goes", "close"] {
            let rig = Rig::new().await;
            // The window's configuration directory is canonical; on macOS the temporary
            // directory is reached through the `/var` symlink.
            let links = record::links_dir(&std::fs::canonicalize(rig.path()).unwrap());
            std::fs::create_dir_all(&links).unwrap();
            let link = links.join("nix-1");
            let other = links.join("nix-2");
            std::os::unix::fs::symlink(rig.path(), &link).unwrap();
            std::os::unix::fs::symlink(rig.path(), &other).unwrap();
            let output = rig.output("built", &gui_silent(rig.path()));
            let path = |entry: &update_paths::Entry| PreparedPath {
                path: entry.path.display().to_string(),
                identity: entry.identity,
            };
            rig.core.state().update_targets = Some(vec!["nix".into()]);
            rig.core.state().prepare = actor_core::PrepareMode::Reply(Box::new(UpdatePrepared {
                target_id: actor_core::id("nix"),
                core_epoch: InstanceEpoch(rig.core.epoch),
                root: output.root.display().to_string(),
                gui: path(&output.gui),
                core: path(&output.core),
                link: Some(link.display().to_string()),
                schema_upgrade: None,
                hold_secs: 300,
            }));
            let shared = rig.shared.clone();
            let (actions, rx) = tokio::sync::mpsc::channel(16);
            let actor = tokio::spawn(serve(
                rig.another_launcher(),
                rx,
                shared.clone(),
                egui::Context::default(),
            ));
            rig.until(|s| s.connected).await;
            actions
                .send(Action::Update(UpdateAction::Targets))
                .await
                .unwrap();
            rig.until(|s| s.update.targets.is_some()).await;
            let serial = shared.lock().unwrap().update.serial;
            actions
                .send(Action::Update(UpdateAction::Build {
                    target: "nix".into(),
                    serial,
                }))
                .await
                .unwrap();
            rig.until(|s| matches!(s.update.view, View::Prepared(_)))
                .await;
            assert!(std::fs::symlink_metadata(&link).is_ok());
            match mode {
                "discard" => actions
                    .send(Action::Update(UpdateAction::Discard))
                    .await
                    .unwrap(),
                "the core goes" => rig.core.stop_by_ref(),
                _ => {}
            }
            if mode != "close" {
                rig.until(|s| matches!(s.update.view, View::Idle)).await;
            }
            // The removal follows the view being cleared; the next action is served after it.
            actions
                .send(Action::Update(UpdateAction::Targets))
                .await
                .unwrap();
            actions.send(Action::Shutdown).await.unwrap();
            actor.await.unwrap();
            assert!(std::fs::symlink_metadata(&link).is_err(), "{mode}");
            assert!(
                std::fs::symlink_metadata(&other).is_ok(),
                "another link is not this window's to remove"
            );
        }
    }
}

mod followup_tests {
    use super::*;
    use crate::core_client::{clean_stop::Requests, update::UpdateState};
    use workbench_client::StopUpdate;
    use workbench_protocol::namespaces::lifecycle::{
        AdminId,
        restart::{StopFact, StopObservation},
    };

    fn natural_wait() -> StopObservation {
        StopObservation {
            stop_id: AdminId::new("stop").unwrap(),
            connection_epoch: InstanceEpoch(7),
        }
    }

    // Given: an Update whose stop the core accepted into a natural wait
    // When: End natural wait is asked on the same connection
    // Then: it is sent, bound to the Update's stop, and it is not sent without that stop
    #[tokio::test]
    async fn end_natural_wait_follows_the_stop_the_update_sent() {
        let rig = Rig::new().await;
        let observation = natural_wait();
        let (_updates, watch) = tokio::sync::watch::channel(StopUpdate {
            decision: Some(StopFact::OwnerAccepted {
                observation: Some(observation.clone()),
            }),
            terminal: None,
        });
        let mut without = Requests::default();
        assert!(
            without
                .submit(&rig.client, Some(observation.clone()))
                .await
                .is_err(),
            "nothing to follow"
        );
        let mut requests = Requests::default();
        requests.adopt_primary(watch, InstanceEpoch(rig.core.epoch));
        assert_eq!(
            requests.submit(&rig.client, Some(observation)).await,
            Ok(())
        );
        // A stop of another observation is still refused.
        let other = StopObservation {
            stop_id: AdminId::new("other").unwrap(),
            connection_epoch: InstanceEpoch(7),
        };
        let mut again = Requests::default();
        let (_keep, watch) = tokio::sync::watch::channel(StopUpdate {
            decision: Some(StopFact::OwnerAccepted {
                observation: Some(natural_wait()),
            }),
            terminal: None,
        });
        again.adopt_primary(watch, InstanceEpoch(rig.core.epoch));
        assert!(again.submit(&rig.client, Some(other)).await.is_err());
    }

    // Given: an update that ended with this window kept, and one that is still running
    // When: a new connection is made
    // Then: the ended one leaves nothing on screen, the running one goes on
    #[test]
    fn an_ended_update_does_not_outlive_the_next_connection() {
        let mut state = UpdateState {
            view: View::Flow(Box::default()),
            ..UpdateState::default()
        };
        state.new_connection();
        assert!(matches!(state.view, View::Idle), "ended: back to the tab");

        let (choices, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = UpdateState {
            view: View::Flow(Box::default()),
            choices: Some(choices),
            ..UpdateState::default()
        };
        state.new_connection();
        assert!(matches!(state.view, View::Flow(_)), "running: goes on");
    }
}

mod notice_tests {
    use crate::core_client::{
        CoreClientScreen, Shared,
        update::{install, notice_view::NoticeState, record},
    };
    use egui_kittest::{Harness, kittest::Queryable};
    use std::sync::{Arc, Mutex};

    // Given: a record that says an Update replaced this build with one that is still there,
    // and a window with no core connected
    // When: the window is drawn
    // Then: the banner names the newer build, and goes when it is dismissed
    #[test]
    fn the_window_says_a_newer_build_is_there_with_no_core_and_the_banner_can_go() {
        let dir = tempfile::tempdir().unwrap();
        let own = install::own_exe().unwrap();
        let gui = dir.path().join("h-new-evorch/bin/evorch-gui-cef");
        std::fs::create_dir_all(gui.parent().unwrap()).unwrap();
        std::fs::write(&gui, "").unwrap();
        record::write_success(dir.path(), &own, &gui, &gui, None).unwrap();

        let shared = Arc::new(Mutex::new(Shared::default()));
        shared.lock().unwrap().update.notice = NoticeState::load(dir.path());
        assert!(shared.lock().unwrap().update.notice.is_some());
        let (tx, _actions) = tokio::sync::mpsc::channel(256);
        let screen = CoreClientScreen::new(shared.clone(), tx, None, None);
        let mut harness = Harness::builder()
            // egui_dock 0.23 draws its separators as unnamed splitters.
            .with_accessibility_check(false)
            .allow_missing_glyphs()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_ui_state(|ui, screen: &mut CoreClientScreen| screen.ui(ui), screen);
        crate::theme::style::install_preset(
            &harness.ctx,
            crate::theme::style::ThemePreset::Graphite,
        );
        harness.run_steps(2);
        harness.get_by_label("A newer build from Update is still here:");
        harness.get_by_label("Open new build");
        harness.get_by_label("Dismiss").click();
        harness.run_steps(3);
        assert!(
            harness
                .query_by_label("A newer build from Update is still here:")
                .is_none()
        );
    }

    // Given: a save of the first target that was under way
    // When: the connection ends before the core answered
    // Then: the form can ask again on the next connection
    #[test]
    fn a_save_that_the_connection_ended_does_not_keep_the_form_from_asking_again() {
        let mut state = crate::core_client::update::UpdateState {
            add_saving: true,
            ..Default::default()
        };
        state.connection_ended();
        assert!(!state.add_saving);
    }
}
