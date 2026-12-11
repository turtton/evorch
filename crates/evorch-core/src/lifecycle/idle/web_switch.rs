//! A changed `[web]` is followed while the core runs: the listener is started, moved or stopped
//! by the lifecycle loop, the work a replaced server accepted stays tracked, and a planned
//! restart waits for it inside its fixed deadline. Waits are events (a reply, an EOF, a refused
//! connect); only the idle grace and the restart deadline use (virtual) time.
use super::*;
use crate::web_access::WebAccess;
use config::types::WebConfig;
use std::net::SocketAddr;
use tokio::net::TcpStream;
use workbench_host::areas::settings::web_access::{WebAccessRuntime, WebApplyError};

struct Rig {
    _dir: test_socket_dir::SplitDir,
    host: BootstrappedHost,
    backend: Arc<crate::backend::HostBackend>,
    access: Arc<WebAccess>,
    driver: LifecycleDriver,
    listener: Option<tokio::net::UnixListener>,
    server: Option<workbench_web::WebServer>,
}

fn signal() {
    // This is the opt-in child process (see `masked_child`), never the user's running core.
    assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);
}

fn config(enabled: bool, port: u16, hosts: &[&str]) -> WebConfig {
    WebConfig {
        enabled,
        port,
        allowed_hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
        allowed_origins: Vec::new(),
    }
}

/// A core whose web access started from `startup`.
async fn rig(forced: bool, startup: &WebConfig) -> Rig {
    let dir = test_socket_dir::SplitDir::new();
    let host = open(&dir).await;
    let listener = tokio::net::UnixListener::bind(dir.sockets().join("web.sock")).unwrap();
    let backend = Arc::new(crate::backend::HostBackend::new(
        host.host.clone(),
        "web-switch-core".into(),
    ));
    let (access, inbox) = WebAccess::new(forced);
    let server = access.start_at_boot(startup, &backend).await.unwrap();
    let mut driver = LifecycleDriver::new(&host);
    driver.attach_web(inbox, access.clone());
    Rig {
        _dir: dir,
        host,
        backend,
        access,
        driver,
        listener: Some(listener),
        server,
    }
}

macro_rules! run {
    ($rig:ident, $running:ident) => {
        let $running = $rig.driver.run_with_web(
            &$rig.host,
            $rig.backend.clone(),
            $rig.listener.take().unwrap(),
            $rig.server.take(),
            signals(),
        );
        tokio::pin!($running);
    };
}

/// Runs `body` while the lifecycle loop runs; the loop must not end before it.
async fn with_loop<T>(
    running: Pin<&mut impl Future<Output = std::io::Result<()>>>,
    body: impl Future<Output = T>,
) -> T {
    tokio::select! {
        result = running => panic!("the core stopped early: {result:?}"),
        out = body => out,
    }
}

async fn read_response(stream: &mut TcpStream) -> Option<u16> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await.ok()? == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let status = head.split_whitespace().nth(1)?.parse().unwrap();
    let length = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|value| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.ok()?;
    Some(status)
}

/// One request on `stream` (kept alive); `None`: the connection ended instead of answering.
async fn health_on(stream: &mut TcpStream, host: &str) -> Option<u16> {
    stream
        .write_all(format!("GET /api/v1/health HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
        .await
        .ok()?;
    read_response(stream).await
}

async fn health(address: SocketAddr, host: &str) -> Option<u16> {
    let mut stream = TcpStream::connect(address).await.ok()?;
    health_on(&mut stream, host).await
}

/// An open event stream; ends (EOF) when the server ends it.
async fn open_events(address: SocketAddr) -> TcpStream {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all("GET /api/v1/events?scope=all HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n".as_bytes())
        .await
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_ne!(stream.read(&mut byte).await.unwrap(), 0, "no stream head");
        head.push(byte[0]);
    }
    assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"));
    stream
}

async fn ended(stream: &mut TcpStream) -> bool {
    let mut buffer = [0u8; 4096];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => return true,
            Ok(_) => {}
        }
    }
}

fn port_of(access: &WebAccess) -> u16 {
    access.running().listening_port.expect("the core listens")
}

fn local(port: u16) -> SocketAddr {
    ([127, 0, 0, 1], port).into()
}

#[tokio::test]
async fn off_to_on_listens_on_the_new_port_at_once() {
    if masked_child().await {
        return;
    }
    let mut rig = rig(false, &config(false, 0, &[])).await;
    assert_eq!(rig.access.running().listening_port, None);
    let access = rig.access.clone();
    {
        run!(rig, running);
        with_loop(running.as_mut(), async {
            access.apply(config(true, 0, &[])).await.unwrap();
            let port = port_of(&access);
            assert_eq!(health(local(port), "127.0.0.1").await, Some(200));
            assert!(access.running().failure.is_none());
        })
        .await;
        signal();
        running.await.unwrap();
    }
    rig.host.shutdown().await.unwrap();
}

#[tokio::test]
async fn on_to_off_refuses_connections_and_the_core_then_goes_idle() {
    if masked_child().await {
        return;
    }
    let mut rig = rig(false, &config(true, 0, &[])).await;
    let access = rig.access.clone();
    let address = local(port_of(&access));
    {
        run!(rig, running);
        with_loop(running.as_mut(), async {
            access.apply(config(false, 0, &[])).await.unwrap();
            let refused = TcpStream::connect(address).await.unwrap_err();
            assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
            assert_eq!(access.running().listening_port, None);
        })
        .await;
        // Nothing is retained any more: the idle grace, once the stopped server has closed, ends it.
        tokio::time::pause();
        loop {
            tokio::time::advance(Duration::from_secs(60)).await;
            let state = std::future::poll_fn(|cx| Poll::Ready(running.as_mut().poll(cx))).await;
            if let Poll::Ready(result) = state {
                result.unwrap();
                break;
            }
        }
    }
    rig.host.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_same_port_with_other_hosts_ends_old_streams_and_applies_the_new_hosts() {
    if masked_child().await {
        return;
    }
    let mut rig = rig(false, &config(true, 0, &["old.test"])).await;
    let access = rig.access.clone();
    let port = port_of(&access);
    {
        run!(rig, running);
        with_loop(running.as_mut(), async {
            // The port the core got is saved: nothing is rebound.
            access
                .apply(config(true, port, &["old.test"]))
                .await
                .unwrap();
            let mut events = open_events(local(port)).await;
            assert_eq!(health(local(port), "old.test").await, Some(200));
            // Other hosts on that same port: the listener is rebound, the old streams end.
            access
                .apply(config(true, port, &["new.test"]))
                .await
                .unwrap();
            assert!(ended(&mut events).await);
            assert_eq!(port_of(&access), port);
            assert_eq!(health(local(port), "new.test").await, Some(200));
            assert_eq!(health(local(port), "old.test").await, Some(403));
        })
        .await;
        signal();
        running.await.unwrap();
    }
    rig.host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_new_port_answers_when_apply_returns_and_the_old_one_refuses_new_connections() {
    if masked_child().await {
        return;
    }
    let mut rig = rig(false, &config(true, 0, &["old.test"])).await;
    let access = rig.access.clone();
    let old = port_of(&access);
    {
        run!(rig, running);
        with_loop(running.as_mut(), async {
            access.apply(config(true, 0, &["new.test"])).await.unwrap();
            let new = port_of(&access);
            assert_ne!(new, old);
            assert_eq!(health(local(new), "new.test").await, Some(200));
            let refused = TcpStream::connect(local(old)).await.unwrap_err();
            assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
        })
        .await;
        signal();
        running.await.unwrap();
    }
    rig.host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_port_in_use_keeps_the_old_listener_and_the_failure_goes_when_the_old_value_is_saved() {
    if masked_child().await {
        return;
    }
    let start = config(true, 0, &[]);
    let mut rig = rig(false, &start).await;
    let access = rig.access.clone();
    let port = port_of(&access);
    // Somebody else's listener.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = taken.local_addr().unwrap().port();
    {
        run!(rig, running);
        with_loop(running.as_mut(), async {
            let current = config(true, port, &[]);
            access.apply(current.clone()).await.unwrap();
            let wanted = config(true, busy, &[]);
            let error = access.apply(wanted.clone()).await.unwrap_err();
            assert_eq!(
                error,
                WebApplyError {
                    reason: format!("port {busy} is already in use"),
                    listening_port: Some(port),
                }
            );
            assert_eq!(health(local(port), "127.0.0.1").await, Some(200));
            let state = access.running();
            assert_eq!(
                state.failure.as_ref().map(|(tried, _)| tried),
                Some(&wanted)
            );
            assert_eq!(state.listening_port, Some(port));
            // The value that is being served is saved again: the failure is gone, nothing rebound.
            access.apply(current).await.unwrap();
            assert!(access.running().failure.is_none());
            assert_eq!(port_of(&access), port);
            assert_eq!(health(local(port), "127.0.0.1").await, Some(200));
        })
        .await;
        signal();
        running.await.unwrap();
    }
    rig.host.shutdown().await.unwrap();
    drop(taken);
}

#[tokio::test]
async fn saving_the_port_the_core_got_for_port_zero_keeps_the_listener_and_its_connections() {
    if masked_child().await {
        return;
    }
    let mut rig = rig(false, &config(true, 0, &[])).await;
    let access = rig.access.clone();
    let port = port_of(&access);
    {
        run!(rig, running);
        with_loop(running.as_mut(), async {
            let mut kept = TcpStream::connect(local(port)).await.unwrap();
            assert_eq!(health_on(&mut kept, "127.0.0.1").await, Some(200));
            access.apply(config(true, port, &[])).await.unwrap();
            // The same connection still answers: the server was not replaced.
            assert_eq!(health_on(&mut kept, "127.0.0.1").await, Some(200));
            assert_eq!(port_of(&access), port);
            assert_eq!(access.running().applied.port, port);
        })
        .await;
        signal();
        running.await.unwrap();
    }
    rig.host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_core_started_with_web_stays_on_when_it_is_asked_to_turn_off() {
    if masked_child().await {
        return;
    }
    let mut rig = rig(true, &config(false, 0, &[])).await;
    let access = rig.access.clone();
    let port = port_of(&access);
    {
        run!(rig, running);
        with_loop(running.as_mut(), async {
            access.apply(config(false, 0, &[])).await.unwrap();
            assert_eq!(health(local(port), "127.0.0.1").await, Some(200));
            assert!(access.running().applied.enabled);
            assert!(access.running().forced);
        })
        .await;
        signal();
        running.await.unwrap();
    }
    rig.host.shutdown().await.unwrap();
}

#[tokio::test]
async fn after_a_planned_restart_drain_no_change_is_accepted() {
    if masked_child().await {
        return;
    }
    let mut rig = rig(false, &config(true, 0, &[])).await;
    let access = rig.access.clone();
    let control = rig.driver.control_drain();
    {
        run!(rig, running);
        with_loop(running.as_mut(), async {
            access.apply(config(false, 0, &[])).await.unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3600);
            control.drain(deadline).await.unwrap();
            let error = access.apply(config(true, 0, &[])).await.unwrap_err();
            assert_eq!(error.reason, "the core is stopping");
        })
        .await;
        signal();
        running.await.unwrap();
    }
    rig.host.shutdown().await.unwrap();
}

/// What a planned restart does while an accepted request of a stopped server is still held in the
/// core's shared tasks.
enum Ending {
    Release,
    Deadline,
    Signal,
}

async fn held_work_during_a_planned_restart(ending: Ending) {
    let mut rig = rig(false, &config(true, 0, &[])).await;
    let access = rig.access.clone();
    // Tells when the loop has begun the drain, so that a signal comes after it.
    let (began, drain_began) = tokio::sync::oneshot::channel();
    let (proceed, held_at_start) = tokio::sync::oneshot::channel();
    rig.driver.drain_barrier = Some((began, held_at_start));
    let control = rig.driver.control_drain();
    // An accepted request of the running server, held until the test lets it go.
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let held = access
        .tasks()
        .spawn(async move {
            let _ = released.await;
        })
        .unwrap();
    {
        run!(rig, running);
        let signalled = matches!(ending, Ending::Signal);
        let body = async {
            // Turning web off answers at once: the held request is not waited for.
            access.apply(config(false, 0, &[])).await.unwrap();
            tokio::time::pause();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            let draining = control.drain(deadline);
            tokio::pin!(draining);
            let first = std::future::poll_fn(|cx| Poll::Ready(draining.as_mut().poll(cx))).await;
            assert!(first.is_pending());
            drain_began.await.unwrap();
            proceed.send(()).unwrap();
            // The loop gets its turns after it was let go; with the request held it has to be waiting.
            for _ in 0..64 {
                tokio::task::yield_now().await;
                let state =
                    std::future::poll_fn(|cx| Poll::Ready(draining.as_mut().poll(cx))).await;
                assert!(state.is_pending(), "the drain finished with a request held");
            }
            match ending {
                Ending::Release => {
                    release.send(()).unwrap();
                    held.await.unwrap();
                    draining.await.map(|_| ())
                }
                Ending::Deadline => {
                    tokio::time::advance(Duration::from_secs(60) + Duration::from_millis(1)).await;
                    draining.await.map(|_| ())
                }
                Ending::Signal => {
                    signal();
                    let result = draining.await.map(|_| ());
                    drop(release);
                    result
                }
            }
        };
        let outcome = if signalled {
            // The signal ends the loop too, after it answered the drain.
            let (stopped, outcome) = tokio::join!(running.as_mut(), body);
            stopped.unwrap();
            outcome
        } else {
            with_loop(running.as_mut(), body).await
        };
        match ending {
            Ending::Release => outcome.unwrap(),
            Ending::Deadline => assert!(
                outcome
                    .unwrap_err()
                    .to_string()
                    .contains("exceeded fixed boot deadline"),
                "the deadline is a failure"
            ),
            Ending::Signal => assert!(
                outcome
                    .unwrap_err()
                    .to_string()
                    .contains("interrupted by operator shutdown")
            ),
        }
        if !signalled {
            signal();
            running.await.unwrap();
        }
    }
    rig.host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_planned_restart_waits_for_the_request_a_stopped_server_accepted() {
    if masked_child().await {
        return;
    }
    held_work_during_a_planned_restart(Ending::Release).await;
}

#[tokio::test]
async fn that_wait_ends_at_the_fixed_restart_deadline() {
    if masked_child().await {
        return;
    }
    held_work_during_a_planned_restart(Ending::Deadline).await;
}

#[tokio::test]
async fn that_wait_ends_at_an_operator_signal() {
    if masked_child().await {
        return;
    }
    held_work_during_a_planned_restart(Ending::Signal).await;
}

#[tokio::test]
async fn an_ordinary_stop_does_not_wait_for_the_request_a_stopped_server_accepted() {
    if masked_child().await {
        return;
    }
    let mut rig = rig(false, &config(true, 0, &[])).await;
    let access = rig.access.clone();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let held = access
        .tasks()
        .spawn(async move {
            let _ = released.await;
        })
        .unwrap();
    {
        run!(rig, running);
        with_loop(running.as_mut(), async {
            access.apply(config(false, 0, &[])).await.unwrap();
        })
        .await;
        signal();
        running.await.unwrap();
    }
    rig.host.shutdown().await.unwrap();
    // Still held: the stop did not wait for it, and did not cancel it.
    assert!(!held.is_finished());
    release.send(()).unwrap();
    held.await.unwrap();
}

mod server {
    //! The two additions of the web server itself, with a real backend behind it.
    use super::*;
    use tokio::sync::{Notify, mpsc};
    use workbench_authority::IngressContext;
    use workbench_protocol::{
        envelope::{ReplyEnvelope, RequestEnvelope},
        errors::WorkbenchError,
        events::Subscribe,
        handshake::ServerHello,
        ids::ClientId,
    };
    use workbench_web::{BackendSubscription, RestartTasks, WebSession, WorkbenchBackend};

    struct Held {
        inner: Arc<crate::backend::HostBackend>,
        entered: mpsc::UnboundedSender<()>,
        release: Notify,
    }
    impl WorkbenchBackend for Held {
        fn protect_output(&self, value: serde_json::Value) -> serde_json::Value {
            self.inner.protect_output(value)
        }
        async fn handle_request(
            &self,
            session: &WebSession,
            request: RequestEnvelope,
            provenance: IngressContext,
        ) -> ReplyEnvelope {
            self.entered.send(()).unwrap();
            self.release.notified().await;
            self.inner
                .handle_request(session, request, provenance)
                .await
        }
        async fn subscribe(
            &self,
            client: ClientId,
            subscribe: Subscribe,
            context: IngressContext,
        ) -> Result<BackendSubscription, WorkbenchError> {
            self.inner.subscribe(client, subscribe, context).await
        }
        async fn server_hello(
            &self,
            context: &IngressContext,
        ) -> Result<ServerHello, WorkbenchError> {
            self.inner.server_hello(context).await
        }
        async fn drain_for_restart(&self) -> Result<(), WorkbenchError> {
            self.inner.drain_for_restart().await
        }
    }

    fn web_config() -> workbench_web::WebServerConfig {
        workbench_web::WebServerConfig {
            enabled: true,
            bind: ([127, 0, 0, 1], 0).into(),
            shutdown_grace: Duration::from_secs(1),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn stop_listening_releases_the_port_while_a_connection_is_still_open() {
        let dir = test_socket_dir::SplitDir::new();
        let host = open(&dir).await;
        let backend = Arc::new(crate::backend::HostBackend::new(
            host.host.clone(),
            "stop-listening".into(),
        ));
        let mut server = workbench_web::WebServer::start(web_config(), backend)
            .await
            .unwrap()
            .unwrap();
        let address = server.local_addr();
        let open_connection = TcpStream::connect(address).await.unwrap();
        server.stop_listening().await;
        // The port can be bound again at once, and nobody listens there before that.
        let rebound = std::net::TcpListener::bind(address).unwrap();
        drop(rebound);
        drop(open_connection);
        server.shutdown().await.unwrap();
        let mut host = host;
        host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_accepted_request_is_tracked_in_the_tasks_the_server_was_given() {
        let dir = test_socket_dir::SplitDir::new();
        let mut host = open(&dir).await;
        let inner = Arc::new(crate::backend::HostBackend::new(
            host.host.clone(),
            "shared-tasks".into(),
        ));
        let (entered, mut request_entered) = mpsc::unbounded_channel();
        let backend = Arc::new(Held {
            inner,
            entered,
            release: Notify::new(),
        });
        let tasks = RestartTasks::default();
        let server = workbench_web::WebServer::start_with_tasks(
            web_config(),
            backend.clone(),
            tasks.clone(),
        )
        .await
        .unwrap()
        .unwrap();
        let address = server.local_addr();
        let mut client = TcpStream::connect(address).await.unwrap();
        let body = serde_json::json!({
            "request_id": "held", "session_id": "web", "kind": "query",
            "payload": {"type": "lifecycle", "payload": {"type": "get_core_status"}}
        })
        .to_string();
        client
            .write_all(
                format!(
                    "POST /api/v1/request HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        request_entered.recv().await.unwrap();
        assert_eq!(
            tasks.activity().snapshot().0,
            1,
            "tracked in the given tasks"
        );
        // The ordinary shutdown neither waits for it nor cancels it.
        server.shutdown().await.unwrap();
        {
            let drained = tasks.drain();
            tokio::pin!(drained);
            let state = std::future::poll_fn(|cx| Poll::Ready(drained.as_mut().poll(cx))).await;
            assert!(state.is_pending(), "the accepted request is still held");
            backend.release.notify_one();
            drained.await.unwrap();
        }
        host.shutdown().await.unwrap();
    }
}
