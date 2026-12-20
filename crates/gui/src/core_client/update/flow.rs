//! One update, from the reserved launch guard to its end.
//!
//! The task owns what the update holds (the guard through the shared slot, the core it
//! started, the new window it started) and is the only one that decides what happens next. It
//! never lets go of the guard between the stop and the start: it is released only when the
//! update succeeds (the process ends), when the stop did not happen, when the person ends the
//! update, or when the time the failure holds it runs out. Every failure that keeps the guard
//! says what is held and offers what can be done; nothing is started without a choice.
use super::{
    Button, Choice, FlowView, Line, Prepared, StepState, Tone, View,
    handoff::{self, Report},
    hold::{GuiChild, Slot, SpawnError},
    record,
    stop::{Stop, Verdict},
};
use crate::core_client::{Shared, connection};
use core_instance::LaunchGuard;
use core_launcher::{
    CoreBinary, LaunchError, Launcher,
    successor::{EnvPolicy, Readiness, Reaped, Successor},
    update_paths,
};
use std::{
    future::Future,
    path::PathBuf,
    pin::Pin,
    process::ExitStatus,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::mpsc::UnboundedReceiver,
    time::{interval, sleep, sleep_until},
};
use workbench_client::WorkbenchClient;
use workbench_protocol::namespaces::lifecycle::AdminId;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The waits of an update. A test shortens them.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub await_exit: Duration,
    pub ready: Duration,
    pub report: Duration,
    pub term_grace: Duration,
    pub kill_wait: Duration,
    pub tick: Duration,
    pub gui_grace: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            await_exit: Duration::from_secs(90),
            ready: Duration::from_secs(120),
            report: handoff::REPORT_WITHIN,
            term_grace: Duration::from_secs(10),
            kill_wait: Duration::from_secs(10),
            tick: Duration::from_secs(1),
            gui_grace: Duration::from_secs(2),
        }
    }
}

/// What the flow asks of the launcher, so that a test can stand in for the parts that need a
/// real core to answer.
pub trait Ops: Send + Sync + 'static {
    fn lifetime_free<'a>(
        &'a self,
        guard: &'a LaunchGuard,
        within: Duration,
    ) -> BoxFuture<'a, Result<bool, LaunchError>>;
    fn spawn_core(
        &self,
        guard: &LaunchGuard,
        binary: &CoreBinary,
        env: &EnvPolicy,
        after_clean_stop: bool,
    ) -> Result<Successor, LaunchError>;
    fn wait_ready<'a>(
        &'a self,
        successor: &'a mut Successor,
        guard: &'a LaunchGuard,
        within: Duration,
    ) -> BoxFuture<'a, Result<Readiness, LaunchError>>;
    fn current_binary(&self) -> CoreBinary;
}

pub struct Real(pub Arc<Launcher>);

impl Ops for Real {
    fn lifetime_free<'a>(
        &'a self,
        guard: &'a LaunchGuard,
        within: Duration,
    ) -> BoxFuture<'a, Result<bool, LaunchError>> {
        Box::pin(core_launcher::successor::wait_lifetime_free(guard, within))
    }

    fn spawn_core(
        &self,
        guard: &LaunchGuard,
        binary: &CoreBinary,
        env: &EnvPolicy,
        after_clean_stop: bool,
    ) -> Result<Successor, LaunchError> {
        if after_clean_stop {
            self.0.spawn_after_clean_stop(guard, binary, env)
        } else {
            self.0.spawn_under(guard, binary, env)
        }
    }

    fn wait_ready<'a>(
        &'a self,
        successor: &'a mut Successor,
        guard: &'a LaunchGuard,
        within: Duration,
    ) -> BoxFuture<'a, Result<Readiness, LaunchError>> {
        Box::pin(successor.wait_ready(&self.0, guard, within))
    }

    fn current_binary(&self) -> CoreBinary {
        self.0.binary().clone()
    }
}

/// How the update ended, for the connection actor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// Nothing was stopped and nothing replaced: go on as if no update had been asked.
    Resume,
    /// The guard is released and nothing is connected: wait for a Reconnect.
    Paused,
    /// The current build was started: connect to it.
    Connect,
    /// The new window took over: this window is closing.
    Done,
    /// The window is closing.
    Closed,
}

enum Failure {
    /// The core exited but its Seal is not confirmed.
    SealMissing,
    /// The core has not exited.
    NotExited,
    /// The new (or the current) core did not come up.
    CoreFailed { lines: Vec<Line> },
    /// The core is alive and does not answer.
    NotAnswering { current: bool },
    /// The new window did not report; the new core is running.
    WindowFailed(String),
}

enum Stage {
    AwaitExit,
    StartCore { current: bool },
    WaitCore { current: bool },
    StartGui,
    Held(Failure),
}

enum Next {
    Stage(Stage),
    End(End),
}

pub struct Flow {
    pub ops: Arc<dyn Ops>,
    pub shared: Arc<Mutex<Shared>>,
    pub ctx: egui::Context,
    pub client: WorkbenchClient,
    pub prepared: Prepared,
    pub config_dir: PathBuf,
    pub slot: Arc<Slot>,
    pub guard: Arc<LaunchGuard>,
    pub choices: UnboundedReceiver<Choice>,
    pub timing: Timing,
    pub env: EnvPolicy,
    pub old_exe: PathBuf,
    view: FlowView,
    successor: Option<Successor>,
    core_ready: bool,
    gui: Option<GuiChild>,
    sealed: bool,
    /// A core was started under this update. What the stopped core left behind is no crash only for
    /// that first start; whatever a core started later leaves is counted as usual.
    clean_stop_spent: bool,
    new_core_failure: Option<Line>,
}

#[allow(clippy::too_many_arguments)]
impl Flow {
    pub fn new(
        ops: Arc<dyn Ops>,
        shared: Arc<Mutex<Shared>>,
        ctx: egui::Context,
        client: WorkbenchClient,
        prepared: Prepared,
        config_dir: PathBuf,
        slot: Arc<Slot>,
        guard: Arc<LaunchGuard>,
        choices: UnboundedReceiver<Choice>,
        timing: Timing,
    ) -> Self {
        Self {
            ops,
            shared,
            ctx,
            client,
            prepared,
            config_dir,
            slot,
            guard,
            choices,
            timing,
            env: EnvPolicy::current(),
            old_exe: super::install::own_exe().unwrap_or_default(),
            view: FlowView::new(),
            successor: None,
            core_ready: false,
            gui: None,
            sealed: false,
            clean_stop_spent: false,
            new_core_failure: None,
        }
    }

    fn publish(&self) {
        let view = self.view.clone();
        connection::update(&self.shared, &self.ctx, |s| {
            s.update.view = View::Flow(Box::new(view));
        });
    }

    fn set(&mut self, steps: [StepState; 3]) {
        self.view = FlowView {
            steps,
            ..FlowView::new()
        };
        self.view.stopping = false;
    }

    /// The run, ended by one of the [`End`]s. The choices channel is dropped from the shared
    /// state at the end, so that nothing offers a choice to a finished update.
    pub async fn run(mut self) -> End {
        let end = self.drive().await;
        let shared = self.shared.clone();
        connection::update(&shared, &self.ctx, |s| s.update.choices = None);
        self.slot.clear_task();
        end
    }

    async fn drive(&mut self) -> End {
        self.set([StepState::Running, StepState::Pending, StepState::Pending]);
        self.view.stopping = true;
        self.publish();
        connection::update(&self.shared, &self.ctx, |s| s.clean_stop.adopt_update());
        let operation = AdminId::new(format!("gui-update-stop-{}", uuid::Uuid::new_v4()))
            .expect("a uuid is an admin id");
        let sent = operation.as_str().to_owned();
        connection::update(&self.shared, &self.ctx, |s| {
            s.update.stop_operation = Some(sent)
        });
        let mut stop = match Stop::send(&self.client, self.prepared.epoch, operation) {
            Ok(stop) => stop,
            Err(error) => {
                return self
                    .not_stopped(format!("Stop was not sent: {error}."))
                    .await;
            }
        };
        let (primary, epoch) = (stop.watch(), self.prepared.epoch);
        connection::update(&self.shared, &self.ctx, |s| {
            s.update.primary = Some((primary, epoch))
        });
        let (shared, ctx) = (self.shared.clone(), self.ctx.clone());
        let verdict = stop
            .decided(|update| {
                connection::update(&shared, &ctx, |s| {
                    s.clean_stop.observe(update.clone(), false);
                });
            })
            .await;
        match verdict {
            Verdict::Unsent(reason) => {
                return self
                    .not_stopped(format!("Stop was not sent: {reason}."))
                    .await;
            }
            Verdict::Rejected(reason) => {
                return self
                    .not_stopped(format!("Stop was refused: {reason}."))
                    .await;
            }
            Verdict::Sealed => self.sealed = true,
            Verdict::Unresolved(_) | Verdict::Pending => self.sealed = false,
        }
        let mut stage = Stage::AwaitExit;
        loop {
            let next = match stage {
                Stage::AwaitExit => self.await_exit().await,
                Stage::StartCore { current } => self.start_core(current).await,
                Stage::WaitCore { current } => self.wait_core(current).await,
                Stage::StartGui => self.start_gui().await,
                Stage::Held(failure) => self.held(failure).await,
            };
            stage = match next {
                Next::Stage(stage) => stage,
                Next::End(end) => return end,
            };
        }
    }

    /// The stop did not happen: nothing is held, the core keeps running.
    async fn not_stopped(&mut self, reason: String) -> End {
        self.release_guard();
        self.remove_link();
        connection::update(&self.shared, &self.ctx, |s| {
            s.clean_stop.update_not_stopped()
        });
        self.set([StepState::Warn, StepState::Pending, StepState::Pending]);
        self.view.lines = vec![
            Line::new(Tone::Warn, reason),
            Line::new(Tone::Ok, "The core keeps running. Nothing was replaced."),
        ];
        self.view.busy = false;
        self.view.rebuild = true;
        self.publish();
        End::Resume
    }

    fn release_guard(&mut self) {
        self.slot.release_guard();
    }

    fn remove_link(&self) {
        if let Some(link) = &self.prepared.link
            && let Err(error) = record::remove_link(&self.config_dir, link)
        {
            tracing::warn!(%error, "the update's out-link could not be removed");
        }
    }

    async fn await_exit(&mut self) -> Next {
        self.set([StepState::Running, StepState::Pending, StepState::Pending]);
        self.view.subs[0] = Some("Waiting for the core to exit…".into());
        self.publish();
        let guard = self.guard.clone();
        match self.ops.lifetime_free(&guard, self.timing.await_exit).await {
            Ok(true) if self.sealed => Next::Stage(Stage::StartCore { current: false }),
            Ok(true) => Next::Stage(Stage::Held(Failure::SealMissing)),
            Ok(false) => Next::Stage(Stage::Held(Failure::NotExited)),
            Err(error) => {
                tracing::warn!(%error, "the lifetime lock could not be checked");
                Next::Stage(Stage::Held(Failure::NotExited))
            }
        }
    }

    async fn start_core(&mut self, current: bool) -> Next {
        // The new build is only ever started once the core's own Seal was confirmed; a failed start of
        // the current build is no evidence of one.
        if !current && !self.sealed {
            return Next::Stage(Stage::Held(Failure::SealMissing));
        }
        self.set([StepState::Done, StepState::Running, StepState::Pending]);
        self.publish();
        // Only the first start following a confirmed Seal gets the clean-stop
        // exemption. Keep the path check, budget I/O and spawn off the actor.
        let (ops, env, slot) = (self.ops.clone(), self.env.clone(), self.slot.clone());
        let (root, entry) = (self.prepared.root.clone(), self.prepared.core.clone());
        let spent = self.clean_stop_spent;
        let spawned = tokio::task::spawn_blocking(move || {
            let binary = if current {
                ops.current_binary()
            } else {
                update_paths::recheck(&root, &entry).map_err(SpawnError::Io)?;
                CoreBinary::explicit(&entry.path)
                    .map_err(|error| SpawnError::Io(std::io::Error::other(error)))?
            };
            slot.spawn_core(|guard| ops.spawn_core(guard, &binary, &env, !current && !spent))
        })
        .await
        .unwrap_or_else(|error| Err(SpawnError::Io(std::io::Error::other(error))));
        match spawned {
            Ok(successor) => {
                self.successor = Some(successor);
                self.core_ready = false;
                self.clean_stop_spent = true;
                Next::Stage(Stage::WaitCore { current })
            }
            Err(SpawnError::Closed) => Next::End(End::Closed),
            Err(SpawnError::NoGuard) => Next::End(End::Paused),
            Err(SpawnError::Launch(error)) => {
                let text = if error.is_budget_blocked() {
                    "Too many failed starts in the last 5 minutes.".to_owned()
                } else {
                    format!("The core could not be started: {error}.")
                };
                Next::Stage(Stage::Held(
                    self.core_failed(current, Line::new(Tone::Error, text)),
                ))
            }
            Err(SpawnError::Io(error)) => Next::Stage(Stage::Held(self.core_failed(
                current,
                Line::new(
                    Tone::Error,
                    format!("The new core cannot be started: {error}."),
                ),
            ))),
        }
    }

    /// The lines of a core that did not come up. When the current build fails after the new
    /// one did, both are shown, with the note about the database when the new build may have
    /// migrated it.
    fn core_failed(&mut self, current: bool, line: Line) -> Failure {
        if current {
            let mut line = line;
            if self.prepared.schema_upgrade.is_some() {
                line = line.detail("The new build may have upgraded the database.");
            }
            let mut lines: Vec<Line> = self.new_core_failure.iter().cloned().collect();
            lines.push(line);
            Failure::CoreFailed { lines }
        } else {
            self.new_core_failure = Some(line.clone());
            Failure::CoreFailed { lines: vec![line] }
        }
    }

    async fn wait_core(&mut self, current: bool) -> Next {
        let Some(mut successor) = self.successor.take() else {
            return Next::Stage(Stage::StartCore { current });
        };
        let ops = self.ops.clone();
        let guard = self.guard.clone();
        let readiness = ops
            .wait_ready(&mut successor, &guard, self.timing.ready)
            .await;
        let pid = successor.pid();
        let which = if current { "Current build" } else { "New core" };
        match readiness {
            Ok(Readiness::Ready) => {
                self.slot.core_settled();
                self.core_ready = true;
                self.successor = Some(successor);
                if current {
                    self.release_guard();
                    self.remove_link();
                    self.set([StepState::Pending; 3]);
                    connection::update(&self.shared, &self.ctx, |s| {
                        s.update.view = View::Idle;
                    });
                    return Next::End(End::Connect);
                }
                Next::Stage(Stage::StartGui)
            }
            Ok(Readiness::Exited(status)) => {
                self.slot.core_settled();
                let line = Line::new(
                    Tone::Error,
                    format!("{which} failed to start ({}).", exit_text(Some(status))),
                );
                Next::Stage(Stage::Held(self.core_failed(current, line)))
            }
            Ok(Readiness::NotAnswering) => {
                self.successor = Some(successor);
                self.view.subs[1] = Some(format!("PID {pid} · not answering"));
                Next::Stage(Stage::Held(Failure::NotAnswering { current }))
            }
            Ok(Readiness::OtherCore) => {
                self.successor = Some(successor);
                let reaped = self.reap_unready().await;
                if !reaped {
                    return Next::End(End::Closed);
                }
                let line = Line::new(Tone::Error, "Another core answered instead of the new one.");
                Next::Stage(Stage::Held(self.core_failed(current, line)))
            }
            Err(error) => {
                self.successor = Some(successor);
                if !self.reap_unready().await {
                    return Next::End(End::Closed);
                }
                let line = Line::new(
                    Tone::Error,
                    format!("{which} could not be checked: {error}."),
                );
                Next::Stage(Stage::Held(self.core_failed(current, line)))
            }
        }
    }

    /// End a core that has not answered: terminate, then kill, and wait for it. While it is
    /// not known to be gone the guard is kept and the person is told which process it is.
    /// `false` when the window closed meanwhile.
    async fn reap_unready(&mut self) -> bool {
        let (term, kill) = (self.timing.term_grace, self.timing.kill_wait);
        let Some(successor) = self.successor.as_mut() else {
            return true;
        };
        let pid = successor.pid();
        let handle = successor.handle();
        if self.core_ready {
            return true;
        }
        if successor.reap_within(term, kill).await == Reaped::NotReaped {
            self.view.lines = vec![Line::new(
                Tone::Spin,
                format!(
                    "New core (PID {pid}) did not stop. Automatic start stays blocked until it exits."
                ),
            )];
            self.view.choices.clear();
            self.view.hold_until = None;
            self.view.busy = true;
            self.publish();
            while !handle.has_exited() {
                if self.slot.is_closed() {
                    return false;
                }
                sleep(self.timing.tick).await;
            }
        }
        self.slot.core_settled();
        self.successor = None;
        true
    }

    /// The new core is up and its window is not yet: the successor is watched while that
    /// goes on. A successor that is gone ends the update's window step (the new window is
    /// stopped) and becomes a core failure.
    async fn successor_gone(&mut self) -> Option<Failure> {
        let successor = self.successor.as_mut()?;
        if successor.try_alive() {
            return None;
        }
        let exited = successor.handle().has_exited();
        self.end_gui().await;
        if !exited {
            // An unreadable process status permits neither an acknowledgement
            // nor replacement of a possibly live core.
            return Some(Failure::WindowFailed(
                "The new core's process status could not be checked.".into(),
            ));
        }
        self.successor = None;
        self.core_ready = false;
        let line = Line::new(Tone::Error, "New core exited before the update finished.");
        Some(self.core_failed(false, line))
    }

    async fn start_gui(&mut self) -> Next {
        self.set([StepState::Done, StepState::Done, StepState::Running]);
        self.publish();
        if let Some(failure) = self.successor_gone().await {
            return Next::Stage(Stage::Held(failure));
        }
        let Some(pid) = self.successor.as_ref().map(Successor::pid) else {
            return Next::Stage(Stage::StartCore { current: false });
        };
        let (root, gui) = (self.prepared.root.clone(), self.prepared.gui.clone());
        let (env, dir, slot) = (self.env.clone(), self.config_dir.clone(), self.slot.clone());
        let spawned = tokio::task::spawn_blocking(move || {
            update_paths::recheck(&root, &gui).map_err(SpawnError::Io)?;
            let mut report = None;
            let child = slot.spawn_gui(|| {
                let (child, rx) = handoff::spawn_gui(&gui.path, &dir, pid, &env)?;
                report = Some(rx);
                Ok(child)
            })?;
            Ok((child, report.expect("spawn registered the report receiver")))
        })
        .await
        .unwrap_or_else(|error| Err(SpawnError::Io(std::io::Error::other(error))));
        let (child, mut report) = match spawned {
            Ok(pair) => pair,
            Err(SpawnError::Closed) => return Next::End(End::Closed),
            Err(error) => {
                return Next::Stage(Stage::Held(Failure::WindowFailed(format!(
                    "The new window cannot be started: {}.",
                    spawn_text(&error)
                ))));
            }
        };
        self.gui = Some(child.clone());
        // Said again so that whoever waits for the start of the window is woken.
        self.publish();
        let deadline = sleep(self.timing.report);
        tokio::pin!(deadline);
        let mut tick = interval(self.timing.tick);
        let received: Report = loop {
            tokio::select! {
                result = &mut report => break result.unwrap_or(Report::Ended),
                _ = tick.tick() => {
                    if let Some(failure) = self.successor_gone().await {
                        return Next::Stage(Stage::Held(failure));
                    }
                }
                () = &mut deadline => {
                    self.end_gui().await;
                    return Next::Stage(Stage::Held(Failure::WindowFailed(
                        "The new window was not ready within 120 s and was closed.".into(),
                    )));
                }
            }
        };
        match received {
            Report::Pid(reported) if reported == pid => self.confirm(&child).await,
            Report::Pid(_) => {
                self.end_gui().await;
                Next::Stage(Stage::Held(Failure::WindowFailed(
                    "The new window connected to a different core.".into(),
                )))
            }
            Report::Ended => {
                let message = self.window_exit_text(&child).await;
                self.end_gui().await;
                Next::Stage(Stage::Held(Failure::WindowFailed(message)))
            }
        }
    }

    async fn window_exit_text(&self, child: &GuiChild) -> String {
        let mut status = None;
        for _ in 0..40 {
            if let Ok(Some(exited)) = child.try_wait() {
                status = Some(exited);
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        match status.and_then(|status| status.code()) {
            Some(handoff::EXIT_INCOMPATIBLE) => {
                "The new window could not talk to the new core.".into()
            }
            Some(handoff::EXIT_OTHER_CORE) => {
                "The new window connected to a different core.".into()
            }
            _ => "The new window exited before it was ready.".into(),
        }
    }

    /// The report is the right one; check that both new processes are still there, record the
    /// update and close this window.
    async fn confirm(&mut self, child: &GuiChild) -> Next {
        if let Some(failure) = self.successor_gone().await {
            return Next::Stage(Stage::Held(failure));
        }
        if !child.alive() {
            self.end_gui().await;
            return Next::Stage(Stage::Held(Failure::WindowFailed(
                "The new window closed before the update finished.".into(),
            )));
        }
        let (dir, old, gui, link) = (
            self.config_dir.clone(),
            self.old_exe.clone(),
            self.prepared.gui.path.clone(),
            self.prepared.link.clone(),
        );
        let Some(core) = self.successor.as_ref().map(Successor::handle) else {
            return Next::End(End::Closed);
        };
        let window = child.clone();
        let slot = self.slot.clone();
        let guard = self.guard.clone();
        let saved = tokio::task::spawn_blocking(move || {
            // A task cancelled during I/O must not publish across a later update.
            let _guard = guard;
            #[cfg(windows)]
            let new_exe = gui.clone();
            #[cfg(unix)]
            let new_exe = std::fs::canonicalize(format!("/proc/{}/exe", window.pid()))
                .unwrap_or_else(|_| gui.clone());
            let live = || !slot.is_closed() && core.alive() && window.alive();
            match record::write_success_if(&dir, &old, &new_exe, &gui, link.as_deref(), live) {
                Ok(record::Commit::Cancelled) => false,
                Ok(record::Commit::Published(previous)) => {
                    if let Some(old) = previous
                        && let Err(error) = record::remove_link(&dir, &old) {
                        tracing::warn!(%error, "the previous update's out-link could not be removed");
                    }
                    true
                }
                Err(error) => {
                    // Losing a notice does not invalidate a working takeover.
                    tracing::warn!(%error, "the update record could not be written");
                    live()
                }
            }
        }).await;
        if !matches!(saved, Ok(true)) {
            if self.slot.is_closed() {
                return Next::End(End::Closed);
            }
            if let Some(failure) = self.successor_gone().await {
                return Next::Stage(Stage::Held(failure));
            }
            self.end_gui().await;
            return Next::Stage(Stage::Held(Failure::WindowFailed(
                "The new window could not be confirmed before the update finished.".into(),
            )));
        }
        // Publication above is the success boundary. Subsequent exits belong
        // to the new build and cannot turn this into a retry of the old update.
        self.set([StepState::Done; 3]);
        self.view.lines = vec![Line::new(
            Tone::Ok,
            "The new window is ready. Closing this window.",
        )];
        self.publish();
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        if let Some(successor) = self.successor.take() {
            successor.detach();
        }
        Next::End(End::Done)
    }

    /// Do not offer another launch while the previous window might still
    /// be alive. Closing this window still cancels the update task.
    async fn end_gui(&mut self) {
        let Some(child) = self.gui.take() else {
            return;
        };
        let grace = self.timing.gui_grace;
        if child.reap_within(grace, grace).await == Reaped::NotReaped {
            self.view.lines = vec![Line::new(
                Tone::Spin,
                format!(
                    "Waiting for the previous window (PID {}) to exit.",
                    child.pid()
                ),
            )];
            self.publish();
            while !child.has_exited() && !self.slot.is_closed() {
                sleep(self.timing.tick).await;
            }
        }
        self.slot.gui_settled();
    }

    fn successor_exited(&self) -> bool {
        self.successor
            .as_ref()
            .is_none_or(|child| child.handle().has_exited())
    }

    fn show(&mut self, failure: &Failure) -> bool {
        let hold = self.prepared.hold;
        let button = |choice, label: &str, tip| Button {
            choice,
            label: label.into(),
            tip,
        };
        let (steps, lines, choices, primary, note, sub) = match failure {
            Failure::SealMissing => (
                [StepState::Warn, StepState::Pending, StepState::Pending],
                vec![
                    Line::new(
                        Tone::Error,
                        "The core stopped, but the seal was not confirmed.",
                    )
                    .detail("The new build was not started."),
                ],
                vec![
                    button(Choice::StartCurrent, "Start current build", None),
                    button(Choice::EndUpdate, "End update", END_TIP),
                ],
                true,
                None,
                None,
            ),
            Failure::NotExited => (
                [StepState::Warn, StepState::Pending, StepState::Pending],
                vec![Line::new(Tone::Warn, "The core has not exited after 90 s.")],
                vec![
                    button(Choice::WaitMore, "Wait 90 s more", None),
                    button(Choice::EndUpdate, "End update", END_TIP),
                ],
                false,
                None,
                Some("not exited"),
            ),
            Failure::CoreFailed { lines } => (
                [StepState::Done, StepState::Failed, StepState::Pending],
                lines.clone(),
                {
                    let mut choices =
                        vec![button(Choice::StartCurrent, "Start current build", None)];
                    if self.sealed {
                        choices.push(button(Choice::Retry, "Retry", None));
                    }
                    choices.push(button(Choice::EndUpdate, "End update", END_TIP));
                    choices
                },
                true,
                None,
                None,
            ),
            Failure::NotAnswering { current } => {
                let mut choices = vec![button(Choice::WaitMore, "Wait 120 s more", None)];
                if !current {
                    choices.push(button(
                        Choice::StartCurrent,
                        "Start current build",
                        Some("Stops the new core first"),
                    ));
                }
                choices.push(button(Choice::EndUpdate, "End update", END_TIP));
                (
                    [StepState::Done, StepState::Warn, StepState::Pending],
                    vec![Line::new(
                        Tone::Warn,
                        "New core is not answering after 120 s.",
                    )],
                    choices,
                    false,
                    None,
                    None,
                )
            }
            Failure::WindowFailed(message) => (
                [StepState::Done, StepState::Done, StepState::Failed],
                vec![Line::new(Tone::Error, message.clone())],
                vec![
                    button(Choice::Retry, "Retry", None),
                    button(Choice::EndUpdate, "End update", END_TIP),
                ],
                true,
                Some("This window stays open. The new core is running."),
                None,
            ),
        };
        let subs = std::mem::take(&mut self.view.subs);
        self.view = FlowView {
            steps,
            subs,
            lines,
            note,
            hold_until: Some(std::time::Instant::now() + hold),
            choices,
            primary,
            busy: false,
            ..FlowView::new()
        };
        self.view.busy = false;
        if let Some(text) = sub {
            self.view.subs[0] = Some(text.into());
        }
        self.publish();
        matches!(
            failure,
            Failure::WindowFailed(_) | Failure::NotAnswering { .. }
        )
    }

    /// A failure that keeps the guard: say so, and wait for a choice or for the hold to run out.
    async fn held(&mut self, failure: Failure) -> Next {
        let watch_core = self.show(&failure);
        let deadline = tokio::time::Instant::now() + self.prepared.hold;
        let mut tick = interval(self.timing.tick);
        loop {
            enum Event {
                Choice(Option<Choice>),
                Expired,
                Tick,
            }
            let event = tokio::select! {
                choice = self.choices.recv() => Event::Choice(choice),
                () = sleep_until(deadline) => Event::Expired,
                _ = tick.tick(), if watch_core => Event::Tick,
            };
            match event {
                Event::Expired => return Next::End(self.end_update(true, &failure).await),
                Event::Tick => {
                    if self.core_ready
                        && self.successor_exited()
                        && let Some(failure) = self.successor_gone().await
                    {
                        return Next::Stage(Stage::Held(failure));
                    }
                    if !self.core_ready && self.successor_exited() {
                        self.slot.core_settled();
                        self.successor = None;
                        let line = Line::new(Tone::Error, "New core exited before it answered.");
                        let failure = self.core_failed(false, line);
                        return Next::Stage(Stage::Held(failure));
                    }
                }
                Event::Choice(None) => std::future::pending::<()>().await,
                Event::Choice(Some(choice)) => {
                    if let Some(next) = self.choose(choice, &failure).await {
                        return next;
                    }
                }
            }
        }
    }

    async fn choose(&mut self, choice: Choice, failure: &Failure) -> Option<Next> {
        match (choice, failure) {
            (Choice::EndUpdate, _) => Some(Next::End(self.end_update(false, failure).await)),
            (Choice::StartCurrent, Failure::NotAnswering { current: false }) => {
                if !self.reap_unready().await {
                    return Some(Next::End(End::Closed));
                }
                Some(Next::Stage(Stage::StartCore { current: true }))
            }
            (Choice::StartCurrent, Failure::SealMissing | Failure::CoreFailed { .. }) => {
                if self.successor.is_some() && !self.reap_unready().await {
                    return Some(Next::End(End::Closed));
                }
                Some(Next::Stage(Stage::StartCore { current: true }))
            }
            (Choice::WaitMore, Failure::NotExited) => Some(Next::Stage(Stage::AwaitExit)),
            (Choice::WaitMore, Failure::NotAnswering { current }) => {
                Some(Next::Stage(Stage::WaitCore { current: *current }))
            }
            (Choice::Retry, Failure::CoreFailed { .. }) => {
                Some(Next::Stage(Stage::StartCore { current: false }))
            }
            // StartGui checks both process liveness and the pinned entry again.
            (Choice::Retry, Failure::WindowFailed(_)) => Some(Next::Stage(Stage::StartGui)),
            _ => None,
        }
    }

    /// The update ends with nothing more started: whatever was started and has not answered is
    /// ended and waited for, and only then is the guard let go.
    async fn end_update(&mut self, expired: bool, failure: &Failure) -> End {
        let core_running = self.core_ready;
        if !self.reap_unready().await {
            return End::Closed;
        }
        self.release_guard();
        self.remove_link();
        let mut lines = vec![Line::new(Tone::Info, "Update ended.")];
        if expired {
            lines[0] = Line::new(
                Tone::Info,
                "Update ended. Automatic start by other clients is allowed again.",
            );
        }
        let steps = self.view.steps;
        self.view = FlowView {
            steps,
            subs: std::mem::take(&mut self.view.subs),
            lines,
            note: Some(
                if core_running || matches!(failure, Failure::WindowFailed(_)) {
                    "This window stays open. The new core is running."
                } else {
                    "This window is not connected."
                },
            ),
            busy: false,
            reconnect: true,
            ..FlowView::new()
        };
        self.publish();
        End::Paused
    }
}

const END_TIP: Option<&str> = Some("Stop holding the core start. Nothing more is started.");

fn exit_text(status: Option<ExitStatus>) -> String {
    match status.and_then(|status| status.code()) {
        Some(code) => format!("exit {code}"),
        None => "ended by a signal".into(),
    }
}

fn spawn_text(error: &SpawnError) -> String {
    match error {
        SpawnError::Closed => "the window is closing".into(),
        SpawnError::NoGuard => "the launch guard is not held".into(),
        SpawnError::Launch(error) => error.to_string(),
        SpawnError::Io(error) => error.to_string(),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
