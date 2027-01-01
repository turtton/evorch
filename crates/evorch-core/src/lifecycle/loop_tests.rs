//! The product loop with the host it owns: endpoint republishing at the control drain, and the
//! connections taken over from the startup.
use super::{LifecycleDriver, OperatorSignals, product_exit};
use crate::{backend::HostBackend, restart::tests::restart_model};
use std::{future::Future, sync::Arc, task::Poll};
use tokio::sync::oneshot;
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams};

async fn boot(dir: &test_socket_dir::SplitDir) -> BootstrappedHost {
    BootstrappedHost::open_for_core_with_test_seams(
        BootstrapOptions {
            config_dir: dir.path().into(),
            project_root: dir.path().into(),
            ownership_root: dir.path().join("owners"),
        },
        TestSeams {
            model: Arc::new(restart_model::Model::default()),
            sandbox: Arc::new(restart_model::Direct),
        },
        &crate::recovery_service::CoreGraphRecovery,
    )
    .await
    .unwrap()
}
fn context(
    dir: &test_socket_dir::SplitDir,
    host: &BootstrappedHost,
    driver: &LifecycleDriver,
) -> (
    product_exit::ProductExitContext,
    OperatorSignals,
    Arc<HostBackend>,
) {
    let identity = core_instance::ConfigIdentity::new(dir.path()).unwrap();
    let launch = core_instance::LaunchGuard::acquire(&identity).unwrap();
    let instance = Arc::new(core_instance::Instance::acquire(&launch, dir.sockets()).unwrap());
    let mask = crate::signal_test_entry::mask().clone();
    let signals = OperatorSignals::new(&mask).unwrap();
    let backend = Arc::new(HostBackend::new(
        host.host.clone(),
        instance.identity.clone(),
    ));
    let context = product_exit::ProductExitContext::new(
        instance,
        mask,
        signals.clone(),
        driver.control_drain(),
        product_exit::ProductOptions::new(identity.config_dir().into(), false),
    );
    (context, signals, backend)
}
async fn pending<T>(mut future: std::pin::Pin<&mut impl Future<Output = T>>) {
    assert!(
        std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx)))
            .await
            .is_pending()
    );
}
async fn masked_child() -> bool {
    if std::env::var_os("EVORCH_MASKED_TEST_CHILD").is_none() {
        let name = std::thread::current().name().unwrap().to_owned();
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env("EVORCH_MASKED_TEST_CHILD", "1")
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return true;
    }
    false
}
fn signal() {
    rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::TERM)
        .unwrap();
}

#[tokio::test]
async fn control_drain_stops_endpoint_republishing_before_the_handoff() {
    if masked_child().await {
        return;
    }
    let dir = test_socket_dir::SplitDir::new();
    let mut host = boot(&dir).await;
    let mut driver = LifecycleDriver::new(&host);
    let (context, signals, backend) = context(&dir, &host, &driver);
    let listener = context.instance().bind().unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    backend
        .publish_endpoint(context.instance().clone())
        .unwrap();
    let booted = backend.instance_epoch();
    let mut published = backend.endpoint_published().unwrap();
    let control = driver.control_drain();
    let action = async {
        let drained = control
            .drain(tokio::time::Instant::now() + std::time::Duration::from_secs(120))
            .await
            .unwrap();
        backend.projection.invalidate();
        assert_ne!(backend.instance_epoch(), booted);
        assert!(published.changed().await.is_err());
        drop(drained);
        signal();
    };
    let running = driver.run_owned_with_web(
        &mut host,
        backend.clone(),
        listener,
        None,
        signals,
        &context,
    );
    let (outcome, ()) = tokio::join!(running, action);
    outcome.unwrap();
    let record = core_instance::ConfigIdentity::new(dir.path())
        .unwrap()
        .read_record()
        .unwrap()
        .unwrap();
    assert_eq!(record.epoch, booted);
    host.shutdown().await.unwrap();
}

/// A held connection, as `serve()` accepts it while the core starts.
async fn held_startup(
    dir: &test_socket_dir::SplitDir,
    backend: &Arc<HostBackend>,
    progress: &crate::startup_gate::Progress,
) -> (
    crate::startup_gate::EarlyAccept,
    std::path::PathBuf,
    crate::startup_gate::tests::Client,
) {
    let path = dir.sockets().join("startup.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let early =
        crate::startup_gate::EarlyAccept::start(listener, backend.clone(), progress.subscribe());
    let mut client = crate::startup_gate::tests::Client::hello(&path, "held").await;
    client.starting().await;
    (early, path, client)
}
fn startup_progress() -> crate::startup_gate::Progress {
    crate::startup_gate::Progress::new(
        crate::startup_timing::ServeClock::start(),
        workbench_protocol::handshake::StartupStep::PreparingRecovery,
    )
}

// A connection handed over keeps the loop's rules: it ends with the loop's
// shutdown, and a panic while starting fails the control drain's reply only.
#[tokio::test]
async fn adopted_connections_end_with_the_loop_and_their_panic_fails_only_the_drain() {
    use crate::startup_gate::tests::Client;
    use workbench_protocol::handshake::HandshakeReply;
    if masked_child().await {
        return;
    }
    let dir = test_socket_dir::SplitDir::new();
    let mut host = boot(&dir).await;
    let mut driver = LifecycleDriver::new(&host);
    let (context, signals, backend) = context(&dir, &host, &driver);
    let progress = startup_progress();
    let (early, path, mut held) = held_startup(&dir, &backend, &progress).await;
    progress.panic_next_held_connection();
    let mut panicked = Client::hello(&path, "panicked").await;
    assert_eq!(panicked.reply().await, None);
    // Accepting another one first reaps the panicked task.
    let mut later = Client::hello(&path, "later").await;
    later.starting().await;
    let (listener, adopted) = early.finish().await.unwrap();
    assert!(adopted.failure.is_some());
    driver.adopt_connections(adopted);
    progress.ready();
    let control = driver.control_drain();
    let (reply, drained) = oneshot::channel();
    let action = async {
        assert!(matches!(
            held.reply().await,
            Some(HandshakeReply::Accepted(_))
        ));
        control
            .0
            .send(crate::lifecycle::control::Request {
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(120),
                reply,
            })
            .unwrap();
        assert!(
            drained.await.unwrap().is_err(),
            "the drain reports the panic"
        );
        signal();
        // Frames of the goodbye may precede the end of the stream.
        tokio::io::copy(&mut held.0, &mut tokio::io::sink())
            .await
            .unwrap();
    };
    let running = driver.run_owned_with_web(&mut host, backend, listener, None, signals, &context);
    let (outcome, ()) = tokio::join!(running, action);
    outcome.unwrap();
    host.shutdown().await.unwrap();
}

// The loop refuses to start after `ready`: a handed-over connection may be
// running a job, which the reaping waits for instead of detaching it.
#[tokio::test]
async fn reaping_unstarted_connections_waits_for_their_running_job() {
    use workbench_protocol::{
        envelope::{RequestBody, RequestEnvelope},
        framing::encode_frame,
        handshake::HandshakeReply,
        ids::{RequestId, SessionId},
        namespaces::LifecycleQuery,
        queries::Query,
    };
    if masked_child().await {
        return;
    }
    let dir = test_socket_dir::SplitDir::new();
    let mut host = boot(&dir).await;
    let mut driver = LifecycleDriver::new(&host);
    let (context, signals, backend) = context(&dir, &host, &driver);
    let progress = startup_progress();
    let (early, _path, mut client) = held_startup(&dir, &backend, &progress).await;
    let (listener, adopted) = early.finish().await.unwrap();
    driver.adopt_connections(adopted);
    progress.ready();
    assert!(matches!(
        client.reply().await,
        Some(HandshakeReply::Accepted(_))
    ));
    let gate = backend
        .blocking_hooks
        .lock()
        .unwrap()
        .hold(crate::blocking::Job::Request, false);
    let request = RequestEnvelope {
        request_id: RequestId::new("held-job").unwrap(),
        session_id: SessionId::new("startup-session").unwrap(),
        body: RequestBody::Query(Query::Lifecycle(LifecycleQuery::GetCoreStatus)),
    };
    tokio::io::AsyncWriteExt::write_all(&mut client.0, &encode_frame(&request, 1 << 20).unwrap())
        .await
        .unwrap();
    gate.started.await.unwrap();
    // A second registration of the signal watchdog is refused, before the loop starts.
    let observer = crate::lifecycle::shutdown_watchdog::test_clock::TestClock::default().observer();
    driver.set_shutdown_watchdog(observer.clone()).unwrap();
    signals.set_shutdown_watchdog(observer).unwrap();
    let error = driver
        .run_owned_with_web(
            &mut host,
            backend.clone(),
            listener,
            None,
            signals,
            &context,
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("signal watchdog already installed"),
        "{error}"
    );
    {
        let reaping = driver.reap_unstarted(&backend);
        tokio::pin!(reaping);
        pending(reaping.as_mut()).await;
        // An aborted connection task would be gone once the others have run.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        pending(reaping.as_mut()).await;
        gate.release.send(()).unwrap();
        reaping.await;
    }
    gate.completed.await.unwrap();
    tokio::io::copy(&mut client.0, &mut tokio::io::sink())
        .await
        .unwrap();
    assert!(driver.adopted.is_none());
    host.shutdown().await.unwrap();
}
