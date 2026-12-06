use super::connection::Action;
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};
use workbench_client::{ClientError, StopUpdate, WorkbenchClient, restart::session::RestartAdmin};
use workbench_protocol::namespaces::lifecycle::{
    AdminId,
    restart::{RequestCleanStop, StopFact, StopObservation, StopTerminal},
};
use workbench_protocol::wire::InstanceEpoch;

#[derive(Default)]
pub(super) struct Panel {
    open: bool,
    phase: Phase,
    confirm_cut: bool,
    followup_error: Option<String>,
    /// The cut on screen is being replaced (set as the modal is drawn): a confirmation is
    /// refused, not sent.
    syncing: bool,
}

#[derive(Default)]
enum Phase {
    #[default]
    Ready,
    Queued,
    Waiting,
    Stopping(Option<StopObservation>),
    Cutting,
    Finished(StopTerminal),
    Unknown,
    Refused(String),
}

impl Panel {
    pub fn open(&mut self) {
        self.open = true;
    }

    pub fn reset(&mut self) {
        // A new connection replaces the Stop state, not the lifecycle modal.
        *self = Self {
            open: self.open,
            ..Self::default()
        };
    }

    pub fn waiting(&mut self) {
        if matches!(self.phase, Phase::Queued) {
            self.phase = Phase::Waiting;
        }
    }

    pub fn observe(&mut self, update: StopUpdate, followup: bool) {
        if let Some(terminal) = update.terminal {
            self.phase = Phase::Finished(terminal);
            return;
        }
        match update.decision {
            Some(
                StopFact::OwnerAccepted { observation } | StopFact::AlreadyStopping { observation },
            ) => {
                if !matches!(self.phase, Phase::Finished(_) | Phase::Unknown)
                    && (followup || !matches!(self.phase, Phase::Cutting))
                {
                    self.phase = Phase::Stopping(observation);
                }
            }
            Some(StopFact::OwnerRejected { reason }) => {
                self.refuse(format!("{reason:?}"), followup)
            }
            _ => {}
        }
    }

    pub fn refuse(&mut self, reason: String, followup: bool) {
        if matches!(self.phase, Phase::Finished(_)) {
            return;
        }
        if followup {
            self.followup_error = Some(format!("Ending natural wait was refused: {reason}"));
            if matches!(self.phase, Phase::Cutting) {
                self.phase = Phase::Stopping(None);
            }
        } else {
            self.phase = Phase::Refused(reason);
        }
    }

    pub fn suppress_relaunch(&mut self) -> bool {
        match self.phase {
            Phase::Waiting | Phase::Stopping(_) | Phase::Cutting => {
                self.phase = Phase::Unknown;
                self.open = true;
                true
            }
            Phase::Finished(_) | Phase::Unknown => true,
            Phase::Queued => {
                self.refuse(
                    "The confirmation belongs to a closed connection.".into(),
                    false,
                );
                false
            }
            Phase::Ready | Phase::Refused(_) => false,
        }
    }

    pub fn show_modal(
        &mut self,
        ctx: &egui::Context,
        (connected, syncing): (bool, bool),
        available: bool,
        projection: u64,
        tx: &tokio::sync::mpsc::Sender<Action>,
        render_restart: impl FnOnce(&mut egui::Ui, f32) -> bool,
    ) {
        if !self.open {
            return;
        }
        self.syncing = syncing;
        use crate::theme::{text::h3, tokens::palette, widgets::surface_frame};

        let viewport = ctx.content_rect();
        let modal = egui::Modal::new(egui::Id::new("core-lifecycle"))
            .backdrop_color(palette().OVERLAY)
            .frame(surface_frame(palette().SURFACE_RAISED))
            .show(ctx, |ui| {
                ui.set_width((viewport.width() - 48.0).clamp(0.0, 560.0));
                ui.heading("Restart / Stop core");
                ui.separator();
                ui.label(h3("Restart"));
                if !render_restart(ui, (viewport.height() * 0.48).min(320.0)) {
                    ui.label(if connected {
                        "The connected core does not offer safe restart or clean stop."
                    } else {
                        "Connect to the core to use Restart or Stop."
                    });
                }
                ui.separator();
                ui.label(h3("Stop"));
                self.show(ui, available, projection, tx);
                ui.separator();
                ui.button("Close").clicked()
            });
        if modal.inner || modal.should_close() {
            self.open = false;
        }
    }

    fn show(
        &mut self,
        ui: &mut egui::Ui,
        available: bool,
        projection: u64,
        tx: &tokio::sync::mpsc::Sender<Action>,
    ) {
        match &self.phase {
            Phase::Ready | Phase::Refused(_) => {
                if let Phase::Refused(reason) = &self.phase {
                    ui.label(format!("Clean stop refused: {reason}"));
                }
                ui.label("Request a clean stop of the core, not a Stop of an individual run.");
                if ui
                    .add_enabled(available, egui::Button::new("Confirm core stop"))
                    .clicked()
                {
                    self.submit(tx, projection, None);
                }
            }
            Phase::Queued | Phase::Waiting => {
                ui.label("Waiting for the core's stop owner to decide…");
            }
            Phase::Stopping(observed) => {
                if let Some(observation) = observed.clone() {
                    ui.label("Core is stopping. Natural wait may still be in progress.");
                    if self.confirm_cut {
                        ui.label("End natural wait without waiting for more safe points?");
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(
                                    available,
                                    egui::Button::new("Confirm end natural wait"),
                                )
                                .clicked()
                            {
                                self.submit(tx, projection, Some(observation));
                            }
                            if ui.button("Back").clicked() {
                                self.confirm_cut = false;
                            }
                        });
                    } else if ui
                        .add_enabled(
                            available && self.followup_error.is_none(),
                            egui::Button::new("End natural wait…"),
                        )
                        .clicked()
                    {
                        self.confirm_cut = true;
                    }
                } else {
                    ui.label("Core is stopping; waiting for the final seal status.");
                }
            }
            Phase::Cutting => {
                ui.label("Waiting for the result of ending natural wait…");
            }
            Phase::Finished(StopTerminal::Sealed { .. }) => {
                ui.label("Seal confirmed. The core may still be exiting. Check excluded graphs on the next start.");
            }
            Phase::Finished(StopTerminal::Unsealed { reason }) => {
                ui.label(format!(
                    "Clean stop was not sealed ({reason:?}). Check recovery on the next start."
                ));
            }
            Phase::Finished(StopTerminal::Unconfirmed { .. }) | Phase::Unknown => {
                ui.label(
                    "Clean-stop result unconfirmed. No request was resent and no core was started.",
                );
            }
        }
        if let Some(error) = &self.followup_error {
            ui.label(error);
        }
    }

    fn submit(
        &mut self,
        tx: &tokio::sync::mpsc::Sender<Action>,
        projection: u64,
        observation: Option<StopObservation>,
    ) {
        let followup = observation.is_some();
        self.confirm_cut = false;
        if self.syncing {
            // Not sent from a cut that is being replaced; asked again on the new one.
            self.refuse(super::NOT_SENT_SYNCING.into(), followup);
            return;
        }
        if tx
            .try_send(Action::CleanStop {
                projection,
                observation,
            })
            .is_ok()
        {
            self.phase = if followup {
                Phase::Cutting
            } else {
                Phase::Queued
            };
        } else {
            self.refuse("The connection queue is full or closed.".into(), followup);
        }
    }
}

type StopWatch = tokio::sync::watch::Receiver<StopUpdate>;
type Reply = Pin<Box<dyn Future<Output = Result<(), ClientError>> + Send>>;

#[derive(Default)]
pub(super) struct Requests {
    primary: Option<StopWatch>,
    followup: Option<StopWatch>,
    epoch: Option<InstanceEpoch>,
    first_reply: Option<Reply>,
    second_reply: Option<Reply>,
}

impl Requests {
    pub async fn submit(
        &mut self,
        client: &WorkbenchClient,
        observation: Option<StopObservation>,
    ) -> Result<(), String> {
        let followup = observation.is_some();
        if followup {
            if self.followup.is_some() || !self.primary.as_ref().is_some_and(|watch| {
                matches!(&watch.borrow().decision, Some(
                    StopFact::OwnerAccepted { observation: bound } | StopFact::AlreadyStopping { observation: bound }
                ) if *bound == observation)
            }) {
                return Err("The natural wait observation changed.".into());
            }
        } else if self.primary.is_some() {
            return Err("A stop was already confirmed on this connection.".into());
        }
        let epoch = if let Some(epoch) = self.epoch {
            epoch
        } else {
            let admin = RestartAdmin::new(client);
            if !admin.offers_restart() {
                return Err("This core does not expose clean-stop management.".into());
            }
            admin
                .status()
                .await
                .map_err(|error| error.to_string())?
                .core_epoch
        };
        self.epoch = Some(epoch);
        let request = RequestCleanStop {
            expected_core_epoch: epoch,
            operation_id: AdminId::new(format!("gui-stop-{}", uuid::Uuid::new_v4()))
                .expect("UUID fits"),
            confirmed: true,
            observation,
        };
        let watch = client
            .observe_clean_stop(&request)
            .map_err(|error| error.to_string())?;
        let client = client.clone();
        let reply: Reply =
            Box::pin(async move { client.request_clean_stop(request).await.map(|_| ()) });
        if followup {
            self.followup = Some(watch);
            self.second_reply = Some(reply);
        } else {
            self.primary = Some(watch);
            self.first_reply = Some(reply);
        }
        Ok(())
    }

    pub async fn changed(&mut self) -> Change {
        async fn changed(watch: &mut Option<StopWatch>) -> StopUpdate {
            if let Some(watch) = watch
                && watch.changed().await.is_ok()
            {
                return watch.borrow_and_update().clone();
            }
            std::future::pending().await
        }
        async fn reply(slot: &mut Option<Reply>) -> Result<(), ClientError> {
            match slot {
                Some(reply) => reply.await,
                None => std::future::pending().await,
            }
        }
        tokio::select! {
            data = changed(&mut self.primary) => {
                if matches!(data.decision, Some(StopFact::OwnerRejected { .. })) {
                    self.primary = None;
                    self.first_reply = None;
                }
                Change::Fact(false, data)
            }
            data = changed(&mut self.followup) => Change::Fact(true, data),
            result = reply(&mut self.first_reply) => {
                self.first_reply = None;
                if let Some(reason) = refusal(&self.primary, result) {
                    self.primary = None;
                    Change::Refused(false, reason)
                } else { Change::None }
            }
            result = reply(&mut self.second_reply) => {
                self.second_reply = None;
                refusal(&self.followup, result).map_or(Change::None, |reason| Change::Refused(true, reason))
            }
        }
    }

    pub fn drain_facts(&mut self, panel: &mut Panel, closed: bool) {
        for (followup, watch) in [(false, &mut self.primary), (true, &mut self.followup)] {
            if let Some(watch) = watch
                && matches!(watch.has_changed(), Ok(true))
            {
                panel.observe(watch.borrow_and_update().clone(), followup);
            }
        }
        // Poll without waiting: a complete reply may already have arrived
        // immediately before EOF. Do not depend on a separate task being run
        // before applying the reconnect policy.
        for (followup, watch, reply) in [
            (false, &self.primary, self.first_reply.take()),
            (true, &self.followup, self.second_reply.take()),
        ] {
            if closed
                && let Some(mut reply) = reply
                && let Poll::Ready(result) =
                    reply.as_mut().poll(&mut Context::from_waker(Waker::noop()))
                && let Some(reason) = refusal(watch, result)
            {
                panel.refuse(reason, followup);
            }
        }
    }
}

fn refusal(watch: &Option<StopWatch>, result: Result<(), ClientError>) -> Option<String> {
    match result {
        Err(ClientError::Server(error))
            if watch
                .as_ref()
                .is_some_and(|watch| watch.borrow().decision.is_none()) =>
        {
            Some(error.to_string())
        }
        _ => None,
    }
}

pub(super) enum Change {
    Fact(bool, StopUpdate),
    Refused(bool, String),
    None,
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../../evorch/tests/restart_admin/fake_core.rs"]
pub(super) mod actor_core;

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};
    use workbench_protocol::{namespaces::lifecycle::restart::StopRejection, wire::Revision};

    #[test]
    fn a_new_connection_clears_only_the_stop_state() {
        for open in [false, true] {
            let mut panel = Panel {
                open,
                phase: Phase::Stopping(None),
                confirm_cut: true,
                followup_error: Some("refused".into()),
                syncing: false,
            };
            panel.reset();
            assert_eq!(panel.open, open);
            assert!(matches!(panel.phase, Phase::Ready));
            assert!(!panel.confirm_cut);
            assert!(panel.followup_error.is_none());
        }
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn actor_preserves_its_seal_and_only_a_manual_reconnect_can_start() {
        use super::super::{Shared, connection::serve};
        use core_launcher::{CoreBinary, Launcher};
        use std::{
            os::unix::fs::PermissionsExt,
            sync::{Arc, Mutex},
            time::Duration,
        };
        use workbench_client::ClientConfig;
        use workbench_protocol::{
            commands::Command,
            envelope::RequestBody,
            handshake::{BuildInfo, Capability, LocalSurface},
            ids::ClientId,
            namespaces::lifecycle::{
                LifecycleCommand,
                restart::{RestartCommand, RestartRequest, StopNotice},
            },
        };
        async fn until(shared: &Arc<Mutex<Shared>>, ready: impl Fn(&Shared) -> bool) {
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
        let dir = test_socket_dir::SplitDir::new();
        let identity = core_instance::ConfigIdentity::new(dir.path()).unwrap();
        let socket = dir.sockets().join("own-stop");
        let marker = dir.path().join("started");
        let binary = dir.path().join("core");
        std::fs::write(
            &binary,
            format!("#!/bin/sh\nprintf x >> '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut capabilities = Capability::IMPLEMENTED.to_vec();
        if !capabilities.contains(&Capability::SafeRestart) {
            capabilities.push(Capability::SafeRestart);
        }
        let core = actor_core::FakeCore::start_as(&socket, 7, capabilities, identity.identity());
        let mut config = ClientConfig::new(
            ClientId::new("own-stop-gui").unwrap(),
            BuildInfo {
                name: "own-stop".into(),
                version: "0".into(),
                revision: None,
            },
        );
        config.local_surface = Some(LocalSurface::Desktop);
        let launcher = Launcher::with_socket(
            identity,
            CoreBinary::explicit(&binary).unwrap(),
            config,
            socket.clone(),
        )
        .unwrap();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (actions, rx) = tokio::sync::mpsc::channel(8);
        let actor = serve(launcher, rx, shared.clone(), egui::Context::default());
        tokio::pin!(actor);
        tokio::select! {
            () = until(&shared, |s| s.connected) => {},
            () = &mut actor => panic!("actor returned before ready"),
        }
        let projection = {
            let mut s = shared.lock().unwrap();
            s.clean_stop.open();
            s.clean_stop.phase = Phase::Queued;
            s.projection
        };
        actions
            .send(Action::CleanStop {
                projection,
                observation: None,
            })
            .await
            .unwrap();
        let request = |s: &actor_core::State| {
            s.seen.iter().find_map(|seen| match &seen.body {
                RequestBody::Command(Command::Lifecycle(LifecycleCommand::Restart(
                    RestartCommand::Request(RestartRequest::CleanStop(request)),
                ))) => Some((seen.conn, request.clone())),
                _ => None,
            })
        };
        tokio::select! {
            () = core.wait_for(|s| request(s).is_some()) => {},
            () = &mut actor => panic!("actor returned before sending stop"),
        }
        let (conn, request) = request(&core.state()).unwrap();
        let seal = StopTerminal::Sealed {
            seal_id: AdminId::new("actor-seal").unwrap(),
            seal_revision: Revision(8),
        };
        core.push_stop(
            conn,
            StopNotice {
                core_epoch: request.expected_core_epoch,
                operation_id: request.operation_id.clone(),
                fact: StopFact::OwnerAccepted { observation: None },
            },
        );
        core.push_stop(
            conn,
            StopNotice {
                core_epoch: request.expected_core_epoch,
                operation_id: request.operation_id,
                fact: StopFact::Terminal {
                    outcome: seal.clone(),
                },
            },
        );
        core.stop_after_flush();
        tokio::select! {
            () = until(&shared, |s| !s.connected && s.status.contains("connection is paused")) => {},
            () = &mut actor => panic!("actor returned after stop"),
        }
        let probe = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        probe.set_nonblocking(true).unwrap();
        tokio::time::pause();
        // Drive the actor at the old reconnect position before and after the
        // maximum backoff. A connect attempt would already be in the backlog.
        for elapsed in [Duration::ZERO, Duration::from_secs(30)] {
            tokio::time::advance(elapsed).await;
            std::future::poll_fn(|cx| {
                assert!(actor.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }
        assert!(
            matches!(probe.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
        assert!(!marker.exists());
        assert!(
            matches!(&shared.lock().unwrap().clean_stop.phase, Phase::Finished(actual) if actual == &seal)
        );
        tokio::time::resume();
        drop(probe);
        std::fs::remove_file(&socket).unwrap();
        actions.send(Action::Reconnect).await.unwrap();
        tokio::select! {
            () = until(&shared, |s| s.status_detail.as_deref().is_some_and(|e| e.contains("core exited"))) => {},
            () = &mut actor => panic!("actor returned before manual start"),
        }
        assert_eq!(std::fs::read(&marker).unwrap(), b"x");
        actions.send(Action::Shutdown).await.unwrap();
        actor.await;
    }

    #[tokio::test]
    async fn actor_honors_a_definite_refusal_even_when_the_socket_closes_immediately() {
        use workbench_protocol::{
            envelope::ReplyResult,
            errors::{ErrorCode, RetryAdvice, WorkbenchError},
        };
        let (client, mut core) = super::super::connection::tests::connect().await;
        let mut requests = Requests {
            epoch: Some(InstanceEpoch(4)),
            ..Requests::default()
        };
        requests.submit(&client, None).await.unwrap();
        let mut panel = Panel {
            phase: Phase::Waiting,
            ..Panel::default()
        };
        let command = {
            let pending = requests.changed();
            tokio::pin!(pending);
            tokio::select! {
                command = core.recv_request() => command.unwrap(),
                _ = &mut pending => panic!("cannot finish the command before the reply"),
            }
        };
        core.reply(
            &command.request_id,
            ReplyResult::Error(WorkbenchError::new(
                ErrorCode::Busy,
                "local core is capturing",
                RetryAdvice::Never,
            )),
        );
        core.close();
        client.closed().await;
        requests.drain_facts(&mut panel, true);
        assert!(!panel.suppress_relaunch());
        assert!(matches!(panel.phase, Phase::Refused(_)));
    }

    #[test]
    fn stop_panel_requires_a_distinct_confirmation_for_natural_wait_and_shows_outcomes() {
        let (tx, mut actions) = tokio::sync::mpsc::channel(8);
        let panel = Panel::default();
        let mut window = Harness::builder()
            .with_size(egui::vec2(700.0, 460.0))
            .build_ui_state(
                move |ui, panel: &mut Panel| panel.show(ui, true, 3, &tx),
                panel,
            );
        crate::theme::style::install_preset(
            &window.ctx,
            crate::theme::style::ThemePreset::Graphite,
        );
        let capture = |window: &mut Harness<'_, Panel>, stage: &str| {
            window.run();
            if let Some(dir) = std::env::var_os("EVORCH_CLEAN_STOP_CAPTURE") {
                window
                    .render()
                    .unwrap()
                    .save(std::path::PathBuf::from(dir).join(format!("{stage}.png")))
                    .unwrap();
            }
        };
        capture(&mut window, "confirm");
        window.get_by_label("Confirm core stop").click();
        capture(&mut window, "waiting-owner");
        assert!(matches!(
            actions.try_recv(),
            Ok(Action::CleanStop {
                projection: 3,
                observation: None
            })
        ));
        assert!(window.query_by_label("Confirm core stop").is_none());
        assert!(actions.try_recv().is_err());

        let observation = StopObservation {
            stop_id: AdminId::new("observed").unwrap(),
            connection_epoch: InstanceEpoch(4),
        };
        window.state_mut().observe(
            StopUpdate {
                decision: Some(StopFact::OwnerAccepted {
                    observation: Some(observation.clone()),
                }),
                terminal: None,
            },
            false,
        );
        capture(&mut window, "natural-wait");
        window.get_by_label("End natural wait…").click();
        capture(&mut window, "confirm-cut");
        assert!(
            actions.try_recv().is_err(),
            "opening the confirmation must not send"
        );
        window.get_by_label("Confirm end natural wait").click();
        window.run();
        assert!(
            matches!(actions.try_recv(), Ok(Action::CleanStop { observation: Some(bound), .. }) if bound == observation)
        );
        assert!(actions.try_recv().is_err());

        assert!(window.state_mut().suppress_relaunch());
        capture(&mut window, "unconfirmed");
        window.get_by_label(
            "Clean-stop result unconfirmed. No request was resent and no core was started.",
        );
        window.state_mut().observe(
            StopUpdate {
                decision: Some(StopFact::OwnerRejected {
                    reason: StopRejection::Busy,
                }),
                terminal: None,
            },
            false,
        );
        assert!(
            !window.state_mut().suppress_relaunch(),
            "typed refusal restores the normal policy"
        );
        capture(&mut window, "refused");
        window.state_mut().observe(
            StopUpdate {
                decision: None,
                terminal: Some(StopTerminal::Sealed {
                    seal_id: AdminId::new("seal").unwrap(),
                    seal_revision: Revision(9),
                }),
            },
            false,
        );
        assert!(window.state_mut().suppress_relaunch());
        capture(&mut window, "sealed");
        window.get_by_label("Seal confirmed. The core may still be exiting. Check excluded graphs on the next start.");
    }

    fn lifecycle_modal(size: egui::Vec2) -> Harness<'static, Panel> {
        let (tx, _actions) = tokio::sync::mpsc::channel(8);
        let mut panel = Panel::default();
        panel.open();
        let mut window = Harness::builder().with_size(size).build_ui_state(
            move |ui, panel: &mut Panel| {
                panel.show_modal(&ui.ctx().clone(), (true, false), true, 3, &tx, |ui, _| {
                    ui.label("Restart is available.");
                    true
                });
            },
            panel,
        );
        crate::theme::style::install_preset(
            &window.ctx,
            crate::theme::style::ThemePreset::Graphite,
        );
        window.run();
        window
    }

    // Given: the Restart / Stop modal in a normal and in a narrow window
    // When: it is open
    // Then: it draws the standard backdrop and frame, and Close stays inside the window
    #[test]
    fn the_lifecycle_modal_is_a_standard_modal_that_keeps_close_in_view() {
        for size in [egui::vec2(900.0, 700.0), egui::vec2(260.0, 520.0)] {
            let mut window = lifecycle_modal(size);
            if let Some(dir) = std::env::var_os("EVORCH_CLEAN_STOP_CAPTURE") {
                window
                    .render()
                    .unwrap()
                    .save(std::path::PathBuf::from(dir).join(format!("modal-{}.png", size.x)))
                    .unwrap();
            }
            crate::theme::widgets::assert_standard_modal(
                window.output(),
                egui::Rect::from_min_size(egui::Pos2::ZERO, size),
            );
            let close = window.get_by_label("Close").rect();
            assert!(
                egui::Rect::from_min_size(egui::Pos2::ZERO, size).contains_rect(close),
                "Close {close:?} is outside {size:?}"
            );
            window.get_by_label("Close").click_accesskit();
            window.run();
            assert!(!window.state().open, "Close closes the modal");
        }
    }
}
