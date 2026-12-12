//! Router construction, the listener and the start/stop API.

mod idle;

use crate::api;
use crate::assets::{StaticAsset, UI_ASSETS};
use crate::backend::WorkbenchBackend;
use crate::config::{ConfigError, WebServerConfig};
use crate::dist::DistFile;
use crate::restart::Guarded;
use crate::security::{Shared, guard};
use crate::shutdown::ShutdownSignal;
use crate::sse;
use crate::state::AppState;
use axum::Router;
use axum::middleware::from_fn_with_state;
use axum::routing::{get, post};
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

/// Why the server could not start or stopped abnormally.
#[derive(Debug, thiserror::Error)]
pub enum WebServerError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("cannot bind the web listener: {0}")]
    Bind(#[source] io::Error),
    #[error("the web listener bound to a non-loopback address {0}")]
    NotLoopback(SocketAddr),
    #[error("the web server failed: {0}")]
    Serve(#[source] io::Error),
    #[error("the web server task panicked")]
    Panicked,
    #[error("restart web drain failed: {0}")]
    RestartDrain(String),
}

/// The HTTP application without a socket, for embedding and tests.
pub struct WebApp {
    router: Router,
    shutdown: ShutdownSignal,
    tasks: crate::RestartTasks,
    observer: crate::restart_observer::Observer,
}

impl WebApp {
    /// Build the application with the web workbench ([`UI_ASSETS`]).
    pub fn new<B: WorkbenchBackend>(
        config: &WebServerConfig,
        backend: Arc<B>,
    ) -> Result<Self, ConfigError> {
        Self::with_assets(config, backend, UI_ASSETS)
    }

    pub fn with_assets<B: WorkbenchBackend>(
        config: &WebServerConfig,
        backend: Arc<B>,
        assets: &'static [StaticAsset],
    ) -> Result<Self, ConfigError> {
        Self::with_assets_and_tasks(config, backend, assets, crate::RestartTasks::default())
    }

    /// As [`Self::with_assets`], also serving the wasm UI `dist` under `/next/`. The production
    /// constructors serve the embedded dist when [`crate::WEB_UI_ROUTE`] is on; this one is for
    /// tests that bring their own files.
    pub fn with_assets_and_dist<B: WorkbenchBackend>(
        config: &WebServerConfig,
        backend: Arc<B>,
        assets: &'static [StaticAsset],
        dist: &'static [DistFile],
    ) -> Result<Self, ConfigError> {
        Self::build(
            config,
            backend,
            assets,
            Some(dist),
            crate::RestartTasks::default(),
        )
    }

    /// As [`Self::with_assets`], tracking accepted work in `tasks` that the caller owns, so the
    /// work of an application that is replaced is still tracked after it.
    pub fn with_assets_and_tasks<B: WorkbenchBackend>(
        config: &WebServerConfig,
        backend: Arc<B>,
        assets: &'static [StaticAsset],
        tasks: crate::RestartTasks,
    ) -> Result<Self, ConfigError> {
        Self::build(config, backend, assets, crate::dist::production(), tasks)
    }

    fn build<B: WorkbenchBackend>(
        config: &WebServerConfig,
        backend: Arc<B>,
        assets: &'static [StaticAsset],
        dist: Option<&'static [DistFile]>,
        tasks: crate::RestartTasks,
    ) -> Result<Self, ConfigError> {
        let policy = config.policy()?;
        let backend = Arc::new(Guarded::new(backend));
        let shutdown = ShutdownSignal::new();
        let observer = crate::restart_observer::Observer::default();
        let shared = Arc::new(Shared {
            policy,
            in_flight: Arc::new(Semaphore::new(config.max_in_flight_requests)),
            backend_slots: Arc::new(Semaphore::new(config.max_in_flight_requests)),
            sse_slots: Arc::new(Semaphore::new(config.max_sse_streams)),
            shutdown: shutdown.clone(),
            tasks: tasks.clone(),
            observer: observer.clone(),
            wasm_ui: dist.is_some(),
        });
        let output_backend = Arc::clone(&backend);
        let state = Arc::new(AppState::new(
            backend,
            Arc::clone(&shared),
            config,
            assets,
            dist,
        ));
        let router = Router::new()
            .route(
                "/api/v1/request",
                post(api::request::<Guarded<B>>).fallback(api::method_not_allowed("POST")),
            )
            .route(
                "/api/v1/events",
                get(sse::events::<Guarded<B>>).fallback(api::method_not_allowed("GET")),
            )
            .route(
                "/api/v1/health",
                get(api::health::<Guarded<B>>).fallback(api::method_not_allowed("GET")),
            )
            .fallback(api::fallback::<Guarded<B>>)
            .with_state(state)
            .layer(from_fn_with_state(shared, guard))
            .layer(from_fn_with_state(
                output_backend,
                crate::output::protect_response::<Guarded<B>>,
            ));
        Ok(Self {
            router,
            shutdown,
            tasks,
            observer,
        })
    }

    /// The router, ready to be served or driven with `tower::ServiceExt`.
    pub fn router(&self) -> Router {
        self.router.clone()
    }

    pub fn shutdown_signal(&self) -> ShutdownSignal {
        self.shutdown.clone()
    }
}

/// A running web server.
///
/// Dropping the handle starts the same graceful shutdown as
/// [`WebServer::shutdown`] but does not wait for it.
pub struct WebServer {
    local_addr: SocketAddr,
    clients: idle::Clients,
    shutdown: ShutdownSignal,
    /// Closed once `serve` has let go of the listening socket.
    released: tokio::sync::watch::Receiver<()>,
    task: Option<JoinHandle<io::Result<()>>>,
    tasks: crate::RestartTasks,
    observer: crate::restart_observer::Observer,
    backend_drain: Pin<
        Box<dyn Future<Output = Result<(), workbench_protocol::errors::WorkbenchError>> + Send>,
    >,
}

impl WebServer {
    /// Start serving the web workbench ([`UI_ASSETS`]).
    ///
    /// Returns `Ok(None)` without binding anything when `config.enabled` is
    /// false. An enabled configuration is validated first; a bind address that
    /// is not loopback is an error, never replaced by another address.
    pub async fn start<B: WorkbenchBackend>(
        config: WebServerConfig,
        backend: Arc<B>,
    ) -> Result<Option<Self>, WebServerError> {
        Self::start_with_assets(config, backend, UI_ASSETS).await
    }

    pub async fn start_with_assets<B: WorkbenchBackend>(
        config: WebServerConfig,
        backend: Arc<B>,
        assets: &'static [StaticAsset],
    ) -> Result<Option<Self>, WebServerError> {
        Self::start_with_assets_and_tasks(
            config,
            backend,
            assets,
            crate::dist::production(),
            crate::RestartTasks::default(),
        )
        .await
    }

    /// As [`Self::start_with_assets`], also serving the wasm UI `dist` under `/next/` (see
    /// [`WebApp::with_assets_and_dist`]).
    pub async fn start_with_assets_and_dist<B: WorkbenchBackend>(
        config: WebServerConfig,
        backend: Arc<B>,
        assets: &'static [StaticAsset],
        dist: &'static [DistFile],
    ) -> Result<Option<Self>, WebServerError> {
        Self::start_with_assets_and_tasks(
            config,
            backend,
            assets,
            Some(dist),
            crate::RestartTasks::default(),
        )
        .await
    }

    /// As [`Self::start`], tracking accepted work in `tasks` that the caller owns: a server that
    /// replaces another one in the same core shares them, so the replaced server's accepted work
    /// is still proven complete by one drain of `tasks`.
    pub async fn start_with_tasks<B: WorkbenchBackend>(
        config: WebServerConfig,
        backend: Arc<B>,
        tasks: crate::RestartTasks,
    ) -> Result<Option<Self>, WebServerError> {
        Self::start_with_assets_and_tasks(
            config,
            backend,
            UI_ASSETS,
            crate::dist::production(),
            tasks,
        )
        .await
    }

    async fn start_with_assets_and_tasks<B: WorkbenchBackend>(
        config: WebServerConfig,
        backend: Arc<B>,
        assets: &'static [StaticAsset],
        dist: Option<&'static [DistFile]>,
        tasks: crate::RestartTasks,
    ) -> Result<Option<Self>, WebServerError> {
        if !config.enabled {
            return Ok(None);
        }
        let app = WebApp::build(&config, backend.clone(), assets, dist, tasks)?;
        let backend_drain = Box::pin(async move { backend.drain_for_restart().await });
        let listener = TcpListener::bind(config.bind)
            .await
            .map_err(WebServerError::Bind)?;
        let local_addr = listener.local_addr().map_err(WebServerError::Bind)?;
        if !local_addr.ip().is_loopback() {
            return Err(WebServerError::NotLoopback(local_addr));
        }
        let listener = LimitedListener {
            inner: listener,
            slots: Arc::new(Semaphore::new(config.max_connections)),
        };
        let shutdown = app.shutdown_signal();
        let clients = idle::Clients::default();
        let (released_by, released) = tokio::sync::watch::channel(());
        let task = tokio::spawn(serve(
            listener,
            app.router(),
            ServeSettings {
                header_read_timeout: config.header_read_timeout,
                shutdown_grace: config.shutdown_grace,
            },
            shutdown.clone(),
            clients.clone(),
            released_by,
        ));
        Ok(Some(Self {
            local_addr,
            clients,
            shutdown,
            task: Some(task),
            released,
            tasks: app.tasks.clone(),
            observer: app.observer.clone(),
            backend_drain,
        }))
    }

    /// Observe drain milestones in composition tests; absent in production.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_restart_observer(&self, callback: Arc<dyn Fn(&'static str) + Send + Sync>) {
        self.observer.set(callback);
    }

    /// The address actually bound (useful with port 0).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Observe admitted connection lifetimes, not whether the listener is enabled.
    /// A change must reset idle grace even if the latest count is already zero.
    pub fn connected_clients(&self) -> crate::ActivityObserver {
        self.clients.subscribe()
    }

    /// Stop listening and end SSE streams, and return once the listening socket is released, so
    /// the port can be bound again. Connections still draining (within the grace) are not
    /// waited for; [`Self::shutdown`] joins them. A task that ended abnormally has released it too.
    pub async fn stop_listening(&mut self) {
        self.shutdown.trigger();
        // The sender is dropped, never sent on, once `serve` has dropped the listener.
        let _ = self.released.changed().await;
    }

    /// Stop accepting connections, end SSE streams and join connections within
    /// the configured grace. Accepted backend commands are NOT interrupted or
    /// joined; only restart uses the stronger detached-work completion proof.
    pub async fn shutdown(mut self) -> Result<(), WebServerError> {
        self.stop_connections().await
    }

    /// Join connections, accepted backend requests, adapter SSE pumps and
    /// backend-owned delivery work. The caller must enforce its fixed restart
    /// deadline; cancellation never aborts an already accepted backend command.
    pub async fn shutdown_for_restart(mut self) -> Result<(), WebServerError> {
        self.observer.record("web_connections_begin");
        self.stop_connections().await?;
        self.observer.record("web_connections_end");
        self.observer.record("web_api_sse_begin");
        self.tasks
            .drain()
            .await
            .map_err(|e| WebServerError::RestartDrain(e.to_string()))?;
        self.observer.record("web_api_sse_end");
        self.observer.record("web_backend_begin");
        let result = self
            .backend_drain
            .as_mut()
            .await
            .map_err(|e| WebServerError::RestartDrain(format!("{e:?}")));
        self.observer.record("web_backend_end");
        result
    }

    async fn stop_connections(&mut self) -> Result<(), WebServerError> {
        self.shutdown.trigger();
        match self.task.take() {
            Some(task) => match task.await {
                Ok(result) => result.map_err(WebServerError::Serve),
                Err(_) => Err(WebServerError::Panicked),
            },
            None => Ok(()),
        }
    }
}

impl Drop for WebServer {
    fn drop(&mut self) {
        self.shutdown.trigger();
    }
}

struct ServeSettings {
    header_read_timeout: Duration,
    shutdown_grace: Duration,
}

/// Accept connections until shutdown, then drain them.
///
/// Draining waits `shutdown_grace` for open connections to finish, then drops
/// the rest. Dropping a connection cancels its HTTP handler only: a command the
/// backend has accepted runs in its own task and is not interrupted.
async fn serve(
    mut listener: LimitedListener,
    router: Router,
    settings: ServeSettings,
    shutdown: ShutdownSignal,
    clients: idle::Clients,
    released: tokio::sync::watch::Sender<()>,
) -> io::Result<()> {
    let service = TowerToHyperService::new(router);
    let mut connections: JoinSet<()> = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = shutdown.triggered() => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            (stream, _peer) = listener.accept() => {
                let Some(connected) = clients.connect(&shutdown) else {
                    continue;
                };
                let connection = serve_connection(
                    stream, service.clone(), settings.header_read_timeout, shutdown.clone(),
                );
                connections.spawn(async move {
                    let _connected = connected;
                    connection.await;
                });
            }
        }
    }
    // Stop accepting before draining so no new connection can slip in.
    drop(listener);
    drop(released);
    let drained = tokio::time::timeout(settings.shutdown_grace, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    }
    Ok(())
}

async fn serve_connection(
    stream: LimitedStream,
    service: TowerToHyperService<Router>,
    header_read_timeout: Duration,
    shutdown: ShutdownSignal,
) {
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(header_read_timeout)
        .keep_alive(true)
        .serve_connection(TokioIo::new(stream), service);
    tokio::pin!(connection);
    tokio::select! {
        _ = connection.as_mut() => return,
        () = shutdown.triggered() => connection.as_mut().graceful_shutdown(),
    }
    let _ = connection.await;
}

/// A TCP listener that closes connections beyond `max_connections`.
struct LimitedListener {
    inner: TcpListener,
    slots: Arc<Semaphore>,
}

impl LimitedListener {
    async fn accept(&mut self) -> (LimitedStream, SocketAddr) {
        loop {
            let (stream, addr) = match self.inner.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    // Resource exhaustion (EMFILE) would otherwise spin.
                    if !matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset
                    ) {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    continue;
                }
            };
            match Arc::clone(&self.slots).try_acquire_owned() {
                Ok(permit) => {
                    let _ = stream.set_nodelay(true);
                    return (
                        LimitedStream {
                            stream,
                            _permit: permit,
                        },
                        addr,
                    );
                }
                Err(_) => drop(stream),
            }
        }
    }
}

/// A connection that holds its slot until it is dropped.
struct LimitedStream {
    stream: TcpStream,
    _permit: OwnedSemaphorePermit,
}

impl AsyncRead for LimitedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for LimitedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
