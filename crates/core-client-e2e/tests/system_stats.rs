//! A real host over a socket and the shared desktop actor: the machine reading the footer
//! shows is the one the core published, not a local measurement. Only the reading is
//! substituted, by a value no desktop could measure for itself.
use async_trait::async_trait;
use gui::core_client::{
    Shared,
    connection::{Action, serve},
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use workbench_host::{
    areas::diagnostics::system_stats::test_support::with_readings,
    bootstrap::{BootstrapOptions, BootstrappedHost, TestSeams},
};
use workbench_protocol::namespaces::diagnostics::{ByteUsage, SystemStats};

struct Idle;
#[async_trait]
impl runtime::AgentModel for Idle {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        unreachable!("system stats never call a model")
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "unused".into()
    }
}
struct Unisolated;
impl runtime::SandboxFactory for Unisolated {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

/// Numbers no desktop measurement would produce: 42.42 % CPU, a 123-of-456 byte
/// memory and a 7-of-8 byte disk.
fn known() -> SystemStats {
    SystemStats {
        cpu_basis_points: Some(4242),
        memory: Some(ByteUsage {
            used_bytes: 123,
            total_bytes: 456,
        }),
        disk: Some(ByteUsage {
            used_bytes: 7,
            total_bytes: 8,
        }),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_core_reading_reaches_the_desktop_over_the_socket() {
    let dir = test_socket_dir::SplitDir::new();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("config.toml"), "version = 3\n").unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let mut boot = with_readings(
        Duration::from_millis(5),
        {
            let reads = Arc::clone(&reads);
            Arc::new(move || {
                reads.fetch_add(1, Ordering::SeqCst);
                known()
            })
        },
        BootstrappedHost::open_with_test_seams(
            BootstrapOptions {
                config_dir: root.clone(),
                project_root: root.clone(),
                ownership_root: dir.sockets().to_path_buf(),
            },
            TestSeams {
                model: Arc::new(Idle),
                sandbox: Arc::new(Unisolated),
            },
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "nothing is read before a desktop subscribes"
    );
    let identity = core_instance::ConfigIdentity::new(&root.join("config")).unwrap();
    let instance = evorch_core::instance::Instance::acquire(
        &core_instance::LaunchGuard::acquire(&identity).unwrap(),
        dir.sockets(),
    )
    .unwrap();
    let listener = instance.bind().unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    let backend = Arc::new(evorch_core::backend::HostBackend::new(
        boot.host.clone(),
        instance.identity.clone(),
    ));
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let serving = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        while let Ok((stream, _)) = listener.accept().await {
            connections.spawn(evorch_core::unix::connection(
                stream,
                backend.clone(),
                stopped.clone(),
            ));
        }
    });
    let launcher = core_launcher::Launcher::with_socket(
        identity,
        core_launcher::CoreBinary::explicit(&std::env::current_exe().unwrap()).unwrap(),
        gui::core_client::client_config(),
        instance.socket.clone(),
    )
    .unwrap();
    let (actions, rx) = tokio::sync::mpsc::channel(64);
    let shared = Arc::new(Mutex::new(Shared::default()));
    let desktop = tokio::spawn(serve(
        launcher,
        rx,
        shared.clone(),
        egui::Context::default(),
    ));

    let changed = shared.lock().unwrap().changed.clone();
    let received = loop {
        let notification = changed.notified();
        tokio::pin!(notification);
        notification.as_mut().enable();
        let reading = shared
            .lock()
            .unwrap()
            .features
            .diagnostics()
            .and_then(|diagnostics| diagnostics.system_stats().copied());
        if let Some(reading) = reading {
            break reading;
        }
        notification.await;
    };
    assert_eq!(received, known());
    assert!(reads.load(Ordering::SeqCst) >= 1);

    actions.send(Action::Shutdown).await.unwrap();
    desktop.await.unwrap();
    let _ = stop.send(true);
    serving.abort();
    let _ = serving.await;
    boot.shutdown().await.unwrap();
    drop(instance);
}
