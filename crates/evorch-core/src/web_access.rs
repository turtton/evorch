//! The core's Web access as it can change while the core runs.
//!
//! The settings area asks (through [`WebAccessRuntime`]); the lifecycle loop, which owns the
//! [`WebServer`], answers (see `lifecycle/web_switch.rs`). [`WebAccess`] is the state they
//! share: what the core serves, the one failure it last had, and the restart-task group that
//! accepted work of every server of this core is tracked in.
use crate::backend::HostBackend;
use config::types::WebConfig;
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
};
use tokio::sync::{mpsc, oneshot};
use workbench_host::areas::settings::web_access::{WebAccessRuntime, WebApplyError, WebRunning};
use workbench_web::{RestartTasks, WebServer, WebServerConfig, WebServerError};

pub(crate) struct Request {
    pub(crate) target: WebConfig,
    pub(crate) reply: oneshot::Sender<Result<(), WebApplyError>>,
}

/// The requests the lifecycle loop answers.
pub struct WebInbox(mpsc::UnboundedReceiver<Request>);

impl WebInbox {
    pub(crate) async fn recv(&mut self) -> Option<Request> {
        self.0.recv().await
    }

    /// Refuse every request, queued or later: the core is draining or stopping.
    pub(crate) fn close(&mut self) {
        self.0.close();
        while let Ok(request) = self.0.try_recv() {
            let _ = request.reply.send(Err(stopping(None)));
        }
    }
}

fn stopping(listening_port: Option<u16>) -> WebApplyError {
    WebApplyError {
        reason: "the core is stopping".into(),
        listening_port,
    }
}

pub struct WebAccess {
    state: Mutex<WebRunning>,
    forced: bool,
    tasks: RestartTasks,
    requests: mpsc::UnboundedSender<Request>,
}

/// `--web` wins over `[web].enabled`: the `[web]` the core follows for `web`.
pub fn effective(web: &WebConfig, forced: bool) -> WebConfig {
    WebConfig {
        enabled: web.enabled || forced,
        ..web.clone()
    }
}

/// The server configuration of a `[web]` (bound to loopback only).
pub fn server_config(web: &WebConfig, forced: bool) -> WebServerConfig {
    WebServerConfig {
        enabled: web.enabled || forced,
        bind: ([127, 0, 0, 1], web.port).into(),
        allowed_hosts: web.allowed_hosts.clone(),
        allowed_origins: web.allowed_origins.clone(),
        ..Default::default()
    }
}

/// A sentence for the card: what stopped the listener from starting.
pub(crate) fn reason(error: &WebServerError, port: u16) -> String {
    use workbench_web::ConfigError;
    match error {
        WebServerError::Bind(io) if io.kind() == std::io::ErrorKind::AddrInUse => {
            format!("port {port} is already in use")
        }
        WebServerError::Bind(io) => format!("cannot listen on port {port}: {io}"),
        WebServerError::Config(ConfigError::InvalidHost(host)) => {
            format!("allowed host `{host}` is not a host name")
        }
        other => other.to_string(),
    }
}

impl WebAccess {
    pub fn new(forced: bool) -> (Arc<Self>, WebInbox) {
        let (requests, inbox) = mpsc::unbounded_channel();
        let access = Arc::new(Self {
            state: Mutex::new(WebRunning {
                applied: WebConfig::default(),
                listening_port: None,
                failure: None,
                forced,
            }),
            forced,
            tasks: RestartTasks::default(),
            requests,
        });
        (access, WebInbox(inbox))
    }

    pub fn forced(&self) -> bool {
        self.forced
    }

    /// The group every server of this core tracks its accepted work in.
    pub fn tasks(&self) -> &RestartTasks {
        &self.tasks
    }

    pub(crate) fn state(&self) -> std::sync::MutexGuard<'_, WebRunning> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts the server at boot for the `[web]` the core started with.
    ///
    /// A server that cannot start stops a core started with `--web`. A core that only has
    /// `[web].enabled` runs without it and says why on the card (with a Retry).
    ///
    /// # Errors
    /// `--web` was given and the server could not start.
    pub async fn start_at_boot(
        &self,
        web: &WebConfig,
        backend: &Arc<HostBackend>,
    ) -> Result<Option<WebServer>, WebServerError> {
        let target = effective(web, self.forced);
        let started = if target.enabled {
            WebServer::start_with_tasks(
                server_config(&target, self.forced),
                backend.clone(),
                self.tasks.clone(),
            )
            .await
        } else {
            Ok(None)
        };
        let mut state = self.state();
        match started {
            Ok(server) => {
                state.listening_port = server.as_ref().map(|s| s.local_addr().port());
                state.applied = target;
                state.failure = None;
                backend.set_web_enabled(server.is_some());
                Ok(server)
            }
            Err(error) if self.forced => Err(error),
            Err(error) => {
                state.failure = Some((target.clone(), reason(&error, target.port)));
                state.applied = WebConfig {
                    enabled: false,
                    ..target
                };
                state.listening_port = None;
                tracing::warn!(%error, "the web listener could not start; the core runs without it");
                backend.set_web_enabled(false);
                Ok(None)
            }
        }
    }
}

impl WebAccessRuntime for WebAccess {
    fn running(&self) -> WebRunning {
        self.state().clone()
    }

    fn check_hosts(&self, hosts: &[String]) -> Result<(), String> {
        use workbench_web::ConfigError;
        let config = WebServerConfig {
            allowed_hosts: hosts.to_vec(),
            ..Default::default()
        };
        match config.validate() {
            Ok(()) => Ok(()),
            Err(ConfigError::InvalidHost(host)) => Err(host),
            Err(other) => Err(other.to_string()),
        }
    }

    fn apply(
        &self,
        target: WebConfig,
    ) -> Pin<Box<dyn Future<Output = Result<(), WebApplyError>> + Send>> {
        let (reply, answer) = oneshot::channel();
        let port = self.state().listening_port;
        if self.requests.send(Request { target, reply }).is_err() {
            return Box::pin(std::future::ready(Err(stopping(port))));
        }
        Box::pin(async move { answer.await.unwrap_or_else(|_| Err(stopping(port))) })
    }
}
