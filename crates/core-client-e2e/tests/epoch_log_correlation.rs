//! A real core and the real desktop actor in one process, each writing its own log
//! through the layer the product saves it with. When the projection epoch changes, the
//! core log says why (`workbench_host::projection`, `epoch`) and the GUI log says which
//! epoch its subscription was ended by (`ended_epoch`, from the cursor of the notice it
//! received). The client library reports an epoch change with the last cursor it saw, so
//! that is the epoch the subscription belonged to: the core's `previous_epoch`. The two
//! lines are matched by that number, and by time.
use gui::core_client::{Shared, connection::serve};
use std::sync::{Arc, Mutex};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost};

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Log {
    fn lines(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

/// The value of `name=` in a log line, and its first token (the timestamp).
fn field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let at = line.find(&format!(" {name}="))? + name.len() + 2;
    line[at..].split_whitespace().next()
}
fn timestamp(line: &str) -> &str {
    line.split_whitespace().next().unwrap()
}

async fn changed(shared: &Arc<Mutex<Shared>>, condition: impl Fn(&Shared) -> bool) {
    let changed = shared.lock().unwrap().changed.clone();
    loop {
        let notification = changed.notified();
        tokio::pin!(notification);
        notification.as_mut().enable();
        if condition(&shared.lock().unwrap()) {
            return;
        }
        notification.await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_epoch_change_in_the_core_log_matches_the_epoch_the_gui_log_ended_by() {
    let (core_log, gui_log) = (Log::default(), Log::default());
    let (core_sink, gui_sink) = (core_log.clone(), gui_log.clone());
    tracing_subscriber::registry()
        .with(evorch_core::logging::file_layer(move || core_sink.clone()))
        .with(gui::logging::file_layer(move || gui_sink.clone()))
        .init();

    let dir = test_socket_dir::SplitDir::new();
    let root = dir.path().canonicalize().unwrap();
    let mut boot = BootstrappedHost::open(BootstrapOptions {
        config_dir: root.clone(),
        project_root: root.clone(),
        ownership_root: dir.sockets().join("threads"),
    })
    .await
    .unwrap();
    let identity = evorch_core::instance::ConfigIdentity::new(&root.join("core")).unwrap();
    let launch = evorch_core::instance::LaunchGuard::acquire(&identity).unwrap();
    let instance =
        Arc::new(evorch_core::instance::Instance::acquire(&launch, dir.sockets()).unwrap());
    drop(launch);
    let backend = Arc::new(evorch_core::backend::HostBackend::new(
        boot.host.clone(),
        instance.identity.clone(),
    ));
    let listener = instance.bind().unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let serving = backend.clone();
    let server = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(evorch_core::unix::connection(
                stream,
                serving.clone(),
                stopped.clone(),
            ));
        }
    });
    backend.publish_endpoint(instance.clone()).unwrap();

    let launcher = core_launcher::Launcher::with_socket(
        identity.clone(),
        core_launcher::CoreBinary::explicit(&std::env::current_exe().unwrap()).unwrap(),
        gui::core_client::client_config(),
        instance.socket.clone(),
    )
    .unwrap();
    let (actions, rx) = tokio::sync::mpsc::channel(8);
    let shared = Arc::new(Mutex::new(Shared::default()));
    let desktop = tokio::spawn(serve(
        launcher,
        rx,
        shared.clone(),
        egui::Context::default(),
    ));
    let epoch_of = |s: &Shared| s.cache.cursor().map(|c| c.core_epoch.get());
    let booted = backend.instance_epoch();
    changed(&shared, |s| s.connected && epoch_of(s) == Some(booted)).await;

    // Two changes in a row, each followed to the GUI's new session: the time between
    // them alone would not say which line belongs to which.
    let projection = boot.host.lock().unwrap().projection().clone();
    let mut epochs = vec![booted];
    for _ in 0..2 {
        projection.invalidate();
        let next = projection.instance_epoch().get();
        assert_eq!(next, epochs.last().unwrap() + 1);
        changed(&shared, |s| s.connected && epoch_of(s) == Some(next)).await;
        epochs.push(next);
    }

    let core_lines: Vec<_> = core_log
        .lines()
        .into_iter()
        .filter(|line| line.contains("event=\"epoch_changed\""))
        .collect();
    assert_eq!(core_lines.len(), 2, "{core_lines:?}");
    let gui_text = gui_log.lines();
    for (core, pair) in core_lines.iter().zip(epochs.windows(2)) {
        assert_eq!(field(core, "previous_epoch"), Some(&*pair[0].to_string()));
        assert_eq!(field(core, "epoch"), Some(&*pair[1].to_string()));
        assert_eq!(field(core, "reason"), Some("\"Explicit\""));
        let matching: Vec<_> = gui_text
            .iter()
            .filter(|line| field(line, "ended_epoch") == Some(&*pair[0].to_string()))
            .collect();
        assert_eq!(matching.len(), 1, "{pair:?}: {gui_text:?}");
        let gui = matching[0];
        assert!(
            gui.contains("the core ended the subscription") && gui.contains("EpochChanged"),
            "{gui}"
        );
        // The same clock and format: the core logs the change, then the GUI learns of it.
        assert!(timestamp(core) <= timestamp(gui), "{core}\n{gui}");
    }
    // The connection was never re-opened, so its hello epoch stayed `booted`: the second
    // line carries the epoch of the first change, which no handshake supplied.
    assert_ne!(epochs[1], booted);
    assert!(
        gui_text
            .iter()
            .any(|line| field(line, "ended_epoch") == Some(&*epochs[1].to_string()))
    );

    drop(actions);
    let _ = desktop.await;
    server.abort();
    drop(stop);
    boot.shutdown().await.unwrap();
}
