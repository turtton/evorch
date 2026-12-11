//! Follows a changed `[web]` while the core runs. Only the lifecycle loop calls this: it owns
//! the [`WebServer`], so a server is never started, replaced or stopped anywhere else.
//!
//! A server that is replaced or stopped is retired with the ordinary connection-only
//! `shutdown`; the work it accepted stays tracked in the core's shared [`RestartTasks`](
//! workbench_web::RestartTasks), which a planned restart drains and idle detection watches.
//! Nothing here drains the backend.
use crate::{
    backend::HostBackend,
    web_access::{WebAccess, effective, reason, server_config},
};
use config::types::WebConfig;
use std::sync::Arc;
use tokio::task::JoinSet;
use workbench_host::areas::settings::web_access::WebApplyError;
use workbench_web::{WebServer, WebServerError};

/// Servers that no longer listen and are closing their connections.
pub(super) type Retiring = JoinSet<Result<(), WebServerError>>;

async fn start(
    access: &WebAccess,
    backend: &Arc<HostBackend>,
    wanted: &WebConfig,
) -> Result<WebServer, String> {
    match WebServer::start_with_tasks(
        server_config(wanted, access.forced()),
        backend.clone(),
        access.tasks().clone(),
    )
    .await
    {
        Ok(Some(server)) => Ok(server),
        Ok(None) => Err("the web server did not start".into()),
        Err(error) => Err(reason(&error, wanted.port)),
    }
}

/// Stops `old` from listening (the port is free when this returns) and lets it close its
/// connections in the background.
async fn retire(mut old: WebServer, retiring: &mut Retiring) {
    old.stop_listening().await;
    retiring.spawn(old.shutdown());
}

/// Makes the core follow `target` (the `[web]` a save verified). `Ok` only once the new
/// listener is bound and the replaced one has let go of its port.
pub(super) async fn reconfigure(
    access: &WebAccess,
    backend: &Arc<HostBackend>,
    web: &mut Option<WebServer>,
    retiring: &mut Retiring,
    target: WebConfig,
) -> Result<(), WebApplyError> {
    use workbench_host::areas::settings::web_access::WebAccessRuntime;
    let wanted = effective(&target, access.forced());
    let running = access.running();
    if wanted == running.applied {
        access.state().failure = None;
        return Ok(());
    }
    if !wanted.enabled {
        if let Some(old) = web.take() {
            retire(old, retiring).await;
        }
        backend.set_web_enabled(false);
        let mut state = access.state();
        state.applied = wanted;
        state.listening_port = None;
        state.failure = None;
        return Ok(());
    }
    let current = web.as_ref().map(|server| server.local_addr().port());
    let fail = |reason: String, listening_port: Option<u16>| {
        access.state().failure = Some((wanted.clone(), reason.clone()));
        WebApplyError {
            reason,
            listening_port,
        }
    };
    // `0` asks for any port: it is never "the port already served".
    if let Some(port) = current.filter(|port| wanted.port != 0 && wanted.port == *port) {
        let unchanged_but_port = WebConfig {
            port,
            ..running.applied.clone()
        };
        if unchanged_but_port == wanted {
            // Port 0 at start and the port it got now saved: the same listener stays.
            access.state().applied = wanted;
            access.state().failure = None;
            return Ok(());
        }
        // Another key differs and the port is the one served: it is let go before it is bound
        // again.
        if let Some(old) = web.take() {
            retire(old, retiring).await;
        }
    }
    let started = start(access, backend, &wanted).await;
    match (started, current.is_some() && web.is_some()) {
        (Ok(new), true) => {
            // A different port: the old listener is released only after the new one is bound.
            if let Some(old) = web.replace(new) {
                retire(old, retiring).await;
            }
        }
        (Ok(new), false) => *web = Some(new),
        (Err(reason), still_serving) => {
            if !still_serving {
                backend.set_web_enabled(false);
                let mut state = access.state();
                state.applied = WebConfig {
                    enabled: false,
                    ..running.applied
                };
                state.listening_port = None;
            }
            let port = still_serving.then_some(current).flatten();
            return Err(fail(reason, port));
        }
    }
    backend.set_web_enabled(true);
    let mut state = access.state();
    state.listening_port = web.as_ref().map(|server| server.local_addr().port());
    state.applied = wanted;
    state.failure = None;
    Ok(())
}
