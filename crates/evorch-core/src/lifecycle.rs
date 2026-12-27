//! Idle grace applies only with no admitted clients and no retained work.
use std::time::Duration;
use tokio::time::Instant;
#[path = "lifecycle/idle/activity.rs"]
mod idle_activity;
#[path = "lifecycle/idle/clock.rs"]
mod idle_clock;
#[path = "lifecycle/idle/renderer.rs"]
mod idle_renderer;

/// Whether a reconnection grace read from the browser leaf is still running.
pub(crate) fn renderer_grace_running(
    grace: workbench_host::areas::browser::RendererReconnectGrace,
) -> bool {
    idle_renderer::deadline(grace, Instant::now()).is_some()
}

pub struct IdleGrace {
    grace: Duration,
    since: Option<Instant>,
}
impl IdleGrace {
    pub fn new(grace: Duration) -> Self {
        Self { grace, since: None }
    }
    pub fn update(&mut self, web_enabled: bool, clients: usize, busy: bool) -> Option<Instant> {
        self.update_at(Instant::now(), web_enabled, clients, busy)
    }
    /// The caller supplies time so policy tests need no wall clock or timer.
    pub fn update_at(
        &mut self,
        now: Instant,
        untracked_web: bool,
        clients: usize,
        busy: bool,
    ) -> Option<Instant> {
        if untracked_web || clients != 0 || busy {
            self.reset();
            return None;
        }
        self.since.get_or_insert(now).checked_add(self.grace)
    }
    fn reset(&mut self) {
        self.since = None;
    }
}

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub mod shutdown_watchdog;
#[cfg(target_os = "linux")]
#[path = "lifecycle/signals/linux.rs"]
pub mod signals;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "lifecycle/signals/darwin.rs"]
pub mod signals;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub use signals::OperatorSignals;
/// Signal handles are installed before publishing readiness, in both production and workers.
#[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
pub struct OperatorSignals {
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
}
#[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
impl OperatorSignals {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            terminate: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?,
            interrupt: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?,
        })
    }
    async fn received(&mut self) {
        tokio::select! { _ = self.terminate.recv() => (), _ = self.interrupt.recv() => () }
    }
}
/// Shared signal/idle/restart arbitration. Client loss never cancels a restart attempt.
pub mod control;
#[cfg(target_os = "linux")]
pub mod finalization;
pub(crate) mod loop_host;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub mod product_exit;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub mod stop;
mod web_switch;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use crate::restart::clean_stop::{CleanStop, CleanStopOrigin, CleanStopProgress};
use loop_host::LoopHost;
pub struct LifecycleDriver {
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    watchdog: Option<shutdown_watchdog::Observer>,
    control: control::ControlDrainHandle,
    control_requests: tokio::sync::mpsc::UnboundedReceiver<control::Request>,
    pub restart: crate::restart::RestartCoordinator,
    #[cfg(target_os = "linux")]
    finalization: finalization::FinalizationHandle,
    #[cfg(target_os = "linux")]
    finalization_inbox: Option<finalization::FinalizationInbox>,
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    stop: stop::StopHandle,
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    stop_requests: tokio::sync::mpsc::UnboundedReceiver<stop::Request>,
    /// Where the settings area asks for another `[web]`, and the state it shares with the core.
    web_control: Option<(
        crate::web_access::WebInbox,
        std::sync::Arc<crate::web_access::WebAccess>,
    )>,
    idle: IdleGrace,
    /// Connections accepted while the core started; the loop takes them.
    adopted: Option<crate::startup_gate::AdoptedConnections>,
    #[cfg(test)]
    drain_barrier: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
}
impl LifecycleDriver {
    pub fn new(host: &workbench_host::bootstrap::BootstrappedHost) -> Self {
        let (send, control_requests) = tokio::sync::mpsc::unbounded_channel();
        let restart = crate::restart::RestartCoordinator::new(host);
        #[cfg(target_os = "linux")]
        let (finalization, inbox) = finalization::channel(restart.clone());
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        let (stop, stop_requests) = tokio::sync::mpsc::unbounded_channel();
        Self {
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            watchdog: None,
            control: control::ControlDrainHandle(send),
            control_requests,
            restart: restart.clone(),
            #[cfg(target_os = "linux")]
            finalization,
            #[cfg(target_os = "linux")]
            finalization_inbox: Some(inbox),
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            stop: stop::StopHandle(stop, restart),
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            stop_requests,
            #[cfg(test)]
            drain_barrier: None,
            web_control: None,
            adopted: None,
            idle: IdleGrace::new(Duration::from_secs(host.config.core.idle_grace_secs)),
        }
    }
    /// Optional outside product entry; product wrappers require all wiring receipts.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub fn set_shutdown_watchdog(
        &mut self,
        observer: shutdown_watchdog::Observer,
    ) -> std::io::Result<()> {
        self.restart.set_shutdown_watchdog(observer.clone())?;
        observer.installed_lifecycle();
        // Idempotent: the product entries already enabled it at their own boundary.
        observer.watch_signals();
        self.watchdog = Some(observer);
        Ok(())
    }
    /// Lets the loop follow a changed `[web]` (see [`crate::web_access`]). The loop is then the
    /// only owner of the web server, and the server it is given is the one `access` started.
    pub fn attach_web(
        &mut self,
        inbox: crate::web_access::WebInbox,
        access: std::sync::Arc<crate::web_access::WebAccess>,
    ) {
        self.web_control = Some((inbox, access));
    }
    /// Hands the loop the connections of the startup, with their shutdown.
    pub fn adopt_connections(&mut self, connections: crate::startup_gate::AdoptedConnections) {
        self.adopted = Some(connections);
    }
    /// Ends adopted connections that no loop took, like a normal stop does: a
    /// job they are running completes first. A no-op once a loop has run.
    pub async fn reap_unstarted(&mut self, backend: &crate::backend::HostBackend) {
        if let Some(mut connections) = self.adopted.take() {
            backend.close();
            let _ = connections.shutdown.send(true);
            while connections.clients.join_next().await.is_some() {}
        }
    }
    pub fn control_drain(&self) -> control::ControlDrainHandle {
        self.control.clone()
    }
    #[cfg(target_os = "linux")]
    pub fn finalization(&self) -> finalization::FinalizationHandle {
        self.finalization.clone()
    }
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub fn stop_handle(&self) -> stop::StopHandle {
        self.stop.clone()
    }

    #[cfg(all(
        test,
        any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
    ))]
    pub(crate) async fn decide_next_public_stop_for_test(
        &mut self,
        start: impl FnOnce() -> Result<CleanStop, String>,
    ) -> Option<CleanStop> {
        let Some(stop::Request::Public(request)) = self.stop_requests.recv().await else {
            panic!("expected a queued public clean stop");
        };
        let (request, operation) = request.begin(start)?;
        request.accept(&operation, true);
        Some(operation)
    }

    /// Product entry exclusively borrows the stack-owned host. Only this loop
    /// can dispatch prepared commands; no storage/probe work is awaited here.
    pub async fn run_owned_with_web(
        &mut self,
        host: &mut workbench_host::bootstrap::BootstrappedHost,
        backend: std::sync::Arc<crate::backend::HostBackend>,
        listener: tokio::net::UnixListener,
        web: Option<workbench_web::WebServer>,
        signals: OperatorSignals,
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))] context: &product_exit::ProductExitContext,
    ) -> std::io::Result<()> {
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        let host =
            LoopHost::Owned {
                host,
                context,
                #[cfg(target_os = "linux")]
                inbox: Some(self.finalization_inbox.take().ok_or_else(|| {
                    std::io::Error::other("finalization receiver already consumed")
                })?),
            };
        #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
        let host = LoopHost::Shared(host);
        // The inbox guard already lives in this scope if validation fails.
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        self.validate_signals(&signals)?;
        self.run_loop(
            host,
            backend,
            listener,
            web.is_some(),
            web,
            signals,
            &idle_clock::TokioClock,
        )
        .await
    }
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    fn validate_signals(&self, signals: &OperatorSignals) -> std::io::Result<()> {
        if let Some(observer) = &self.watchdog {
            signals.set_shutdown_watchdog(observer.clone())?;
            observer.validate_wiring()?;
        }
        Ok(())
    }
    pub async fn run(
        &mut self,
        host: &workbench_host::bootstrap::BootstrappedHost,
        backend: std::sync::Arc<crate::backend::HostBackend>,
        listener: tokio::net::UnixListener,
        web_enabled: bool,
        signals: OperatorSignals,
    ) -> std::io::Result<()> {
        self.run_inner(host, backend, listener, web_enabled, None, signals)
            .await
    }
    /// Production transfers the actual web stop/join owner, not only an enabled flag.
    pub async fn run_with_web(
        &mut self,
        host: &workbench_host::bootstrap::BootstrappedHost,
        backend: std::sync::Arc<crate::backend::HostBackend>,
        listener: tokio::net::UnixListener,
        web: Option<workbench_web::WebServer>,
        signals: OperatorSignals,
    ) -> std::io::Result<()> {
        self.run_inner(host, backend, listener, web.is_some(), web, signals)
            .await
    }
    async fn run_inner(
        &mut self,
        host: &workbench_host::bootstrap::BootstrappedHost,
        backend: std::sync::Arc<crate::backend::HostBackend>,
        listener: tokio::net::UnixListener,
        web_enabled: bool,
        web: Option<workbench_web::WebServer>,
        signals: OperatorSignals,
    ) -> std::io::Result<()> {
        // Shared callers cannot retain a live but unserviced receiver.
        #[cfg(target_os = "linux")]
        drop(self.finalization_inbox.take());
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        self.validate_signals(&signals)?;
        self.run_with_clock(
            host,
            backend,
            listener,
            web_enabled,
            web,
            signals,
            &idle_clock::TokioClock,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    async fn run_with_clock<C: idle_clock::Clock>(
        &mut self,
        host: &workbench_host::bootstrap::BootstrappedHost,
        backend: std::sync::Arc<crate::backend::HostBackend>,
        listener: tokio::net::UnixListener,
        web_enabled: bool,
        web: Option<workbench_web::WebServer>,
        signals: OperatorSignals,
        clock: &C,
    ) -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        drop(self.finalization_inbox.take());
        self.run_loop(
            LoopHost::Shared(host),
            backend,
            listener,
            web_enabled,
            web,
            signals,
            clock,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    async fn run_loop<C: idle_clock::Clock>(
        &mut self,
        mut host: LoopHost<'_>,
        backend: std::sync::Arc<crate::backend::HostBackend>,
        listener: impl loop_host::Listener,
        web_enabled: bool,
        mut web: Option<workbench_web::WebServer>,
        mut signals: OperatorSignals,
        clock: &C,
    ) -> std::io::Result<()> {
        let (shutdown, mut clients, mut client_failure) = match self.adopted.take() {
            Some(adopted) => (adopted.shutdown, adopted.clients, adopted.failure),
            None => (
                tokio::sync::watch::channel(false).0,
                tokio::task::JoinSet::new(),
                None,
            ),
        };
        // Decided once: a loop that was handed a flag but no server cannot prove an externally
        // owned listener empty, however the owned one changes later.
        let untracked_web = web_enabled && web.is_none();
        let (mut web_inbox, web_access) = match self.web_control.take() {
            Some((inbox, access)) => (Some(inbox), Some(access)),
            None => (None, None),
        };
        let shared_tasks = web_access.as_ref().map(|access| access.tasks().clone());
        let mut retiring = web_switch::Retiring::new();
        let mut web_activity =
            idle_activity::WebActivity::new(web.as_ref(), shared_tasks.as_ref(), &backend);
        let mut listener = Some(listener);
        let mut events = host.get().runtime.event_bus().subscribe();
        let background = host
            .get()
            .host
            .lock()
            .unwrap()
            .service()
            .background_work_notify();
        let area_work = host.get().area_work_notify();
        let index_work = host.get().thread_index_work_notify();
        let adoption = host.get().runtime.input_adoption_notifier();
        let mut restart = self.restart.subscribe();
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        let mut clean_stop = None;
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        let mut public_acceptance = None;
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        let mut initial_receipts = 0;
        let outcome = loop {
            host.get().host.lock().unwrap().service_mut().poll();
            let (web_count, web_busy) = web_activity.observe(&mut self.idle);
            // Retains the process until the browser leaf's deadline; it is not a
            // client and not work, so the idle grace restarts after it.
            let renderer_grace = idle_renderer::current(host.get(), clock.now());
            let deadline = self.idle.update_at(
                clock.now(),
                // The legacy entry point cannot prove an externally owned web
                // listener empty. Production always transfers the actual owner.
                untracked_web,
                clients.len() + web_count,
                host.get().busy()
                    || self.restart.busy()
                    || web_busy
                    || !retiring.is_empty()
                    || renderer_grace.is_some(),
            );
            let expired = clock.expired(deadline);
            let grace_over = clock.expired(renderer_grace);
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            let stop_request = self.stop_requests.recv();
            #[cfg(not(any(
                target_os = "linux",
                all(target_os = "macos", target_arch = "aarch64")
            )))]
            let stop_request = std::future::pending::<Option<()>>();
            tokio::select! {
                _ = signals.received() => {
                    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
                    { initial_receipts = signals.receipts(); clean_stop = start_signal_stop(&mut host, &self.restart, initial_receipts, self.watchdog.as_ref()); }
                    break Ok(());
                },
                request = stop_request => {
                    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
                    if let Some(request) = request {
                        match request {
                            stop::Request::Internal(reply) => {
                                let accepted = host.clean_stop(&self.restart, CleanStopOrigin::Internal, 0);
                                clean_stop = accepted.as_ref().ok().cloned();
                                let _ = reply.send(accepted);
                            }
                            stop::Request::Public(request) => {
                                if let Some((request, operation)) = request.begin(|| host.clean_stop(&self.restart, CleanStopOrigin::Internal, 0)) {
                                    public_acceptance = Some(request);
                                    clean_stop = Some(operation);
                                }
                            }
                        }
                        if clean_stop.is_some() { break Ok(()); }
                    }
                    #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
                    let _ = request;
                }
                command = host.recv_finalization() => {
                    #[cfg(target_os = "linux")]
                    if let Some(command) = command
                        && !host.dispatch(command, &self.finalization, &mut signals).await {
                        initial_receipts = signals.receipts();
                        clean_stop = start_signal_stop(&mut host, &self.restart, initial_receipts, self.watchdog.as_ref());
                        break Ok(());
                    }
                    #[cfg(not(target_os = "linux"))]
                    let _ = command;
                },
                Some(request) = self.control_requests.recv() => {
                    // A caller that retained web ownership cannot supply a receipt.
                    if untracked_web {
                        let _ = request.reply.send(Err(std::io::Error::other("web control drain not owned")));
                        continue;
                    }
                    // No change of the web listener starts once the drain has: the requests
                    // that wait are refused, and later ones too.
                    if let Some(inbox) = web_inbox.as_mut() { inbox.close(); }
                    web_inbox = None;
                    drop(listener.take());
                    backend.close();
                    let _ = shutdown.send(true);
                    // Use the SAME boot deadline, not a fresh grace window.
                    // A blocked backend cannot strand the signal owner forever.
                    let drain = async {
                        #[cfg(test)]
                        if let Some((entered, release)) = self.drain_barrier.take() {
                            let _ = entered.send(());
                            let _ = release.await;
                        }
                        let mut result = client_failure.take().map_or(Ok(()), |e| Err(std::io::Error::other(e)));
                        // Servers that were replaced or stopped: their connections only. The work
                        // they accepted is in the shared tasks, proven complete below.
                        while let Some(joined) = retiring.join_next().await {
                            if let Err(error) = joined.map_err(std::io::Error::other).and_then(|r| r.map_err(std::io::Error::other)) {
                                result = Err(error);
                            }
                        }
                        if let Some(web) = web.take() {
                            if let Err(error) = web.shutdown_for_restart().await {
                                result = Err(std::io::Error::other(error));
                            }
                        } else if let Some(access) = web_access.as_ref() {
                            // The listener was stopped while the core ran: what it accepted is
                            // still proven complete, and the backend's own deliveries drained.
                            if let Err(error) = access.tasks().drain().await {
                                result = Err(error);
                            }
                            if let Err(error) = workbench_web::WorkbenchBackend::drain_for_restart(&*backend).await {
                                result = Err(std::io::Error::other(format!("{error:?}")));
                            }
                        }
                        while let Some(joined) = clients.join_next().await {
                            if let Err(error) = joined { result = Err(std::io::Error::other(error)); }
                        }
                        result
                    };
                    let (result, operator_shutdown) = tokio::select! {
                        result = tokio::time::timeout_at(request.deadline, drain) => (
                            result.unwrap_or_else(|_| Err(std::io::Error::other("control drain exceeded fixed boot deadline"))),
                            false,
                        ),
                        _ = signals.received() => (
                            Err(std::io::Error::other("control drain interrupted by operator shutdown")),
                            true,
                        ),
                    };
                    let result = result
                        .and_then(|()| if Instant::now() >= request.deadline {
                            Err(std::io::Error::other("control drain completed after fixed boot deadline"))
                        } else { Ok(()) });
                    let _ = request.reply.send(result.map(|()| control::ControlDrained { backend: backend.clone() }));
                    if operator_shutdown { break Ok(()); }
                },
                _ = background.notified() => self.idle.reset(),
                _ = area_work.notified() => self.idle.reset(),
                _ = index_work.notified() => (),
                _ = adoption.notified() => self.idle.reset(),
                _ = restart.changed() => self.idle.reset(),
                _ = grace_over, if renderer_grace.is_some() => self.idle.reset(),
                _ = web_activity.changed() => self.idle.reset(),
                joined = retiring.join_next(), if !retiring.is_empty() => {
                    if let Some(Ok(Err(error))) = joined {
                        tracing::warn!(%error, "a stopped web server did not close its connections cleanly");
                    }
                    self.idle.reset();
                },
                request = async {
                    match web_inbox.as_mut() {
                        Some(inbox) => inbox.recv().await,
                        None => std::future::pending().await,
                    }
                } => match request {
                    Some(request) => {
                        let access = web_access.as_ref().expect("an inbox comes with its access");
                        let result = web_switch::reconfigure(access, &backend, &mut web, &mut retiring, request.target).await;
                        web_activity = idle_activity::WebActivity::new(web.as_ref(), shared_tasks.as_ref(), &backend);
                        self.idle.reset();
                        let _ = request.reply.send(result);
                    }
                    None => web_inbox = None,
                },
                _ = expired => {
                    if web_activity.has_changed() {
                        self.idle.reset();
                        continue;
                    }
                    if !untracked_web {
                        let idle_now = || clients.is_empty() && !host.get().busy()
                            && !self.restart.busy() && !backend.web_delivery_busy() && !web_activity.has_changed()
                            && retiring.is_empty()
                            && shared_tasks.as_ref().is_none_or(|tasks| { let (active, unconfirmed, _) = tasks.activity().snapshot(); active == 0 && !unconfirmed })
                            && idle_renderer::current(host.get(), clock.now()).is_none()
                            && self.restart.try_claim_idle_exit();
                        let stop = match web.as_ref() {
                            Some(web) => web.try_begin_idle_shutdown_if(idle_now),
                            None => idle_now(),
                        };
                        if stop { break Ok(()); }
                    }
                },
                event = events.recv() => { if let Ok(event) = event { self.idle.reset(); host.get().host.lock().unwrap().service_mut().observe_lifecycle(&event); } },
                joined = clients.join_next(), if !clients.is_empty() => {
                    if let Some(Err(error)) = joined {
                        tracing::error!(panicked = error.is_panic(), cancelled = error.is_cancelled(), "a connection handler panicked or was lost");
                        client_failure = Some(error.to_string());
                    }
                },
                accepted = async { listener.as_ref().unwrap().accept().await }, if listener.is_some() => match accepted {
                    Ok((stream, _)) => {
                        if clients.len() < 64 {
                            clients.spawn(crate::unix::connection(stream, backend.clone(), shutdown.subscribe()));
                        } else {
                            tracing::warn!(open = clients.len(), "connection limit reached; the new connection is dropped");
                        }
                    },
                    Err(error) => {
                        tracing::error!(%error, "accepting connections failed; the core stops");
                        break Err(error);
                    },
                },
            }
        };
        // Every exit from the loop (signal, accepted stop, idle, accept error)
        // is a teardown, before approvals, joins or any acknowledgement wait.
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        if let Some(observer) = &self.watchdog {
            observer.teardown_started();
        }
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        let cleaning = clean_stop.is_some();
        #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
        let cleaning = false;
        let approvals = host.get().runtime.pending_approvals().len();
        if !cleaning && approvals > 0 {
            tracing::warn!(
                approvals,
                "core is shutting down with pending approvals; they are lost and are not restored"
            );
        }
        host.close_finalization();
        // No change of the web listener follows a stop that has begun.
        if let Some(inbox) = web_inbox.as_mut() {
            inbox.close();
        }
        drop(listener);
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        if let Some(operation) = clean_stop {
            if let Some(request) = public_acceptance {
                request.accept(&operation, true);
            }
            self.finish_clean_stop(operation, &mut signals, initial_receipts, &mut clients)
                .await;
        } else {
            self.restart.transition_to_shutdown();
        }
        #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
        self.restart.transition_to_shutdown();
        backend.close();
        let _ = shutdown.send(true);
        while clients.join_next().await.is_some() {}
        #[cfg(target_os = "linux")]
        self.restart.wait_for_resolution().await;
        // Connections of the servers that were replaced or stopped; the work they accepted is
        // not waited for here (only a planned restart does).
        while let Some(joined) = retiring.join_next().await {
            if let Ok(Err(error)) = joined {
                tracing::warn!(%error, "a stopped web server did not close its connections cleanly");
            }
        }
        if let Some(web) = web {
            web.shutdown().await.map_err(std::io::Error::other)?;
        }
        outcome
    }

    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    async fn finish_clean_stop(
        &mut self,
        operation: CleanStop,
        signals: &mut OperatorSignals,
        mut receipts: u64,
        clients: &mut tokio::task::JoinSet<std::io::Result<()>>,
    ) {
        let mut readable = true;
        let outcome = loop {
            tokio::select! {
                outcome = operation.finished() => break outcome,
                incoming = signals.next_receipt(receipts), if readable => match incoming {
                    Some(count) => {
                        operation.observe_signals(count - receipts);
                        receipts = count;
                    }
                    None => readable = false,
                },
                Some(request) = self.stop_requests.recv() => {
                    match request {
                        stop::Request::Internal(reply) => { let _ = reply.send(Ok(operation.clone())); }
                        stop::Request::Public(request) => request.observe(&operation),
                    }
                }
                joined = clients.join_next(), if !clients.is_empty() => {
                    if let Some(Err(error)) = joined {
                        tracing::error!(panicked = error.is_panic(), cancelled = error.is_cancelled(), "a connection handler panicked or was lost");
                    }
                }
            }
        };
        // Admission has closed. Resolve any handoff that won the send race
        // without keeping the owner alive for new work or for client I/O.
        self.stop_requests.close();
        while let Ok(request) = self.stop_requests.try_recv() {
            match request {
                stop::Request::Internal(reply) => {
                    let _ = reply.send(Ok(operation.clone()));
                }
                stop::Request::Public(request) => request.observe(&operation),
            }
        }
        match outcome {
            CleanStopProgress::Sealed { id, revision, .. } => {
                tracing::info!(%id, revision, "clean stop sealed");
            }
            CleanStopProgress::Unsealed { id, reason }
            | CleanStopProgress::Unconfirmed { id, reason } => {
                tracing::warn!(?id, %reason, "clean stop exited without a confirmed seal");
            }
            _ => unreachable!("terminal operation receipt"),
        }
    }
}

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) fn start_signal_stop(
    host: &mut LoopHost<'_>,
    coordinator: &crate::restart::RestartCoordinator,
    count: u64,
    watchdog: Option<&shutdown_watchdog::Observer>,
) -> Option<CleanStop> {
    let origin = if count == 0 {
        // No real signal was received, so the watcher cannot start the budget.
        // The clean stop may wait for a cancellation owner before it reports a
        // teardown itself.
        if let Some(observer) = watchdog {
            observer.teardown_started();
        }
        CleanStopOrigin::SignalReaderFailed
    } else {
        CleanStopOrigin::Signal
    };
    host.clean_stop(coordinator, origin, count).ok()
}
#[cfg(test)]
mod idle;
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn retained_states_reset_idle_origin_and_only_the_full_grace_can_exit() {
        let grace = Duration::from_secs(60);
        let mut idle = IdleGrace::new(grace);
        use crate::restart::RestartPhase::*;
        for phase in [
            Requested,
            PreparingDrains,
            WaitingSafePoint,
            Sealing,
            Sealed,
            Cancelling,
            FailedClosed,
        ] {
            assert!(phase.retains_process());
            assert!(idle.update(false, 0, phase.retains_process()).is_none());
            tokio::time::advance(grace * 2).await;
            assert!(idle.update(false, 0, phase.retains_process()).is_none());
        }
        assert!(!Running.retains_process());
        let start = Instant::now();
        assert_eq!(idle.update(false, 0, false), Some(start + grace));
        tokio::time::advance(grace / 2).await;
        assert_eq!(idle.update(false, 0, false), Some(start + grace));
        assert!(idle.update(false, 0, true).is_none());
        let resumed = Instant::now();
        assert_eq!(idle.update(false, 0, false), Some(resumed + grace));
        tokio::time::advance(grace).await;
        assert_eq!(idle.update(false, 0, false), Some(Instant::now()));
    }
}
