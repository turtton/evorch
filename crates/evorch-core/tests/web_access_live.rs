//! The Web access card on a real core process and a real Unix client: the listener follows a
//! saved `[web]` at once, `--web` stays on, a listener that cannot start only stops a core
//! started with `--web`, and a huge host list from an include file does not stop the screen.
//! Every wait is a readiness line, a reply, an operation event, a refused connect or an EOF.
use std::{os::unix::fs::PermissionsExt, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::{Child, ChildStdout},
};
use workbench_client::{ClientConfig, UnixTransport, WorkbenchClient};
use workbench_protocol::{
    commands::Command,
    events::{Subscribe, SubscriptionScope, UiEvent},
    handshake::BuildInfo,
    ids::{ClientId, OperationId},
    namespaces::settings::*,
    operation::OperationState,
    queries::{Query, QueryReply},
};

struct Core {
    dir: test_socket_dir::SplitDir,
    child: Child,
    ready: serde_json::Value,
    client: WorkbenchClient,
    events: workbench_client::Subscription,
    _stdout: tokio::io::Lines<BufReader<ChildStdout>>,
}

fn command(dir: &test_socket_dir::SplitDir, args: &[&str]) -> tokio::process::Command {
    // On Linux the core refuses to run without its guard helpers bound to the executable it
    // runs from; elsewhere there are none.
    let executable = dir.path().join("evorch-core");
    std::fs::copy(
        std::env::var_os("CARGO_BIN_EXE_evorch-core").unwrap(),
        &executable,
    )
    .unwrap();
    #[cfg(target_os = "linux")]
    let guard_bundle = test_support::guard_bundle::bind_copy(&executable, "core").unwrap();
    let mut command = tokio::process::Command::new(executable);
    #[cfg(target_os = "linux")]
    command.env("EVORCH_PROCESS_GUARD_BUNDLE", guard_bundle);
    command
        .args(["--config-dir", dir.path().to_str().unwrap(), "--foreground"])
        .args(args)
        .env("XDG_STATE_HOME", dir.sockets().join("state"))
        .env("XDG_RUNTIME_DIR", dir.sockets())
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            test_support::absent_user_bus(dir.sockets()),
        )
        .current_dir(dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

fn dir_with(config: &str) -> test_socket_dir::SplitDir {
    let dir = test_socket_dir::SplitDir::new();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(dir.path().join("config.toml"), config).unwrap();
    dir
}

impl Core {
    async fn start(dir: test_socket_dir::SplitDir, args: &[&str]) -> Self {
        let mut child = command(&dir, args).spawn().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let ready: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().expect("readiness line"))
                .unwrap();
        assert_eq!(ready["status"], "ready");
        let client = WorkbenchClient::connect(
            UnixTransport::connect(ready["socket"].as_str().unwrap())
                .await
                .unwrap(),
            ClientConfig::new(
                ClientId::new("web-access-live").unwrap(),
                BuildInfo {
                    name: "test".into(),
                    version: "1".into(),
                    revision: None,
                },
            ),
        )
        .await
        .unwrap();
        let events = client
            .subscribe(Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .await
            .unwrap();
        Self {
            dir,
            child,
            ready,
            client,
            events,
            _stdout: lines,
        }
    }

    fn web(&self) -> Option<std::net::SocketAddr> {
        self.ready["web"].as_str().map(|web| web.parse().unwrap())
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("config.toml")).unwrap()
    }

    async fn view(&self) -> FeatureSettingsView {
        match self
            .client
            .query(Query::Settings(SettingsQuery::GetFeatureSettings {}))
            .await
            .unwrap()
        {
            QueryReply::Settings(SettingsReply::FeatureSettings(view)) => *view,
            other => panic!("{other:?}"),
        }
    }

    async fn completed(&mut self, id: &OperationId) -> SettingsOperationView {
        loop {
            let envelope = self
                .events
                .next()
                .await
                .expect("the subscription stays open");
            if let UiEvent::Settings(SettingsEvent::SettingsOperationCompleted { operation }) =
                envelope.event
                && &operation.operation.operation_id == id
            {
                return operation;
            }
        }
    }

    async fn run(&mut self, id: &str, command: SettingsCommand) -> SettingsOperationView {
        self.client
            .command(Command::Settings(command))
            .await
            .unwrap();
        self.completed(&OperationId::new(id).unwrap()).await
    }

    async fn save(&mut self, id: &str, web: WebAccessPatch) -> SettingsOperationView {
        let expected = self.view().await.revision;
        let done = self
            .run(
                id,
                SettingsCommand::SaveFeatureSettings(SaveFeatureSettings {
                    operation_id: OperationId::new(id).unwrap(),
                    expected_revision: expected,
                    changes: FeatureSettingsPatch {
                        web_access: Some(web),
                        ..Default::default()
                    },
                }),
            )
            .await;
        assert_eq!(done.operation.state, OperationState::Ready, "{done:?}");
        done
    }

    /// A Config file save of `text`.
    async fn save_document(&mut self, id: &str, text: &str) {
        let expected = match self
            .client
            .query(Query::Settings(SettingsQuery::GetSettingsSnapshot {}))
            .await
            .unwrap()
        {
            QueryReply::Settings(SettingsReply::Settings(snapshot)) => snapshot.revision,
            other => panic!("{other:?}"),
        };
        let done = self
            .run(
                id,
                SettingsCommand::SaveDocument(SaveDocument {
                    operation_id: OperationId::new(id).unwrap(),
                    expected_revision: expected,
                    text: text.to_owned(),
                }),
            )
            .await;
        assert_eq!(done.operation.state, OperationState::Ready, "{done:?}");
    }

    async fn stop(mut self) {
        rustix::process::kill_process(
            rustix::process::Pid::from_raw(self.child.id().unwrap() as i32).unwrap(),
            rustix::process::Signal::TERM,
        )
        .unwrap();
        assert!(self.child.wait().await.unwrap().success());
    }
}

fn enabled(value: bool) -> WebAccessPatch {
    WebAccessPatch {
        enabled: Some(value),
        ..Default::default()
    }
}

async fn health(address: std::net::SocketAddr) -> Option<u16> {
    let mut stream = TcpStream::connect(address).await.ok()?;
    health_on(&mut stream, address).await
}

async fn health_on(stream: &mut TcpStream, address: std::net::SocketAddr) -> Option<u16> {
    stream
        .write_all(format!("GET /api/v1/health HTTP/1.1\r\nHost: {address}\r\n\r\n").as_bytes())
        .await
        .ok()?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await.ok()? == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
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
    head.split_whitespace().nth(1)?.parse().ok()
}

async fn open_events(address: std::net::SocketAddr) -> TcpStream {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(
            format!("GET /api/v1/events?scope=all HTTP/1.1\r\nHost: {address}\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
    stream
}

/// Reads until `needle` is in what the stream sent; `false` if it ended first.
async fn stream_has(stream: &mut TcpStream, seen: &mut String, needle: &str) -> bool {
    let mut buffer = [0u8; 8192];
    while !seen.contains(needle) {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => return false,
            Ok(count) => seen.push_str(&String::from_utf8_lossy(&buffer[..count])),
        }
    }
    true
}

async fn ended(stream: &mut TcpStream) -> bool {
    let mut buffer = [0u8; 8192];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => return true,
            Ok(_) => {}
        }
    }
}

#[tokio::test]
async fn a_configured_listener_that_cannot_start_leaves_the_core_running_with_a_failure_on_the_card()
 {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = taken.local_addr().unwrap().port();
    let dir = dir_with(&format!(
        "version = 3\n[web]\nenabled = true\nport = {busy}\n"
    ));

    let core = Core::start(dir, &[]).await;

    assert!(core.web().is_none(), "no listener: {}", core.ready);
    let view = core.view().await;
    let status = view.web_access.as_ref().unwrap();
    assert_eq!(status.listening_port, None);
    assert_eq!(
        status.failure.as_deref(),
        Some(format!("port {busy} is already in use").as_str())
    );
    assert!(!status.forced);
    assert!(view.restart_pending.is_empty(), "{view:?}");
    core.stop().await;
    drop(taken);
}

#[tokio::test]
async fn the_same_failure_stops_a_core_started_with_web() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = taken.local_addr().unwrap().port();
    let dir = dir_with(&format!("version = 3\n[web]\nport = {busy}\n"));

    let output = command(&dir, &["--web"]).output().await.unwrap();

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cannot bind the web listener"), "{stderr}");
    drop(taken);
}

#[tokio::test]
async fn saving_on_and_off_starts_and_stops_the_listener_at_once() {
    let dir = dir_with("version = 3\n[core]\nidle_grace_secs = 3600\n");
    let mut core = Core::start(dir, &[]).await;
    assert!(core.web().is_none());

    let started = core
        .save(
            "on",
            WebAccessPatch {
                enabled: Some(true),
                port: Some(0),
                ..Default::default()
            },
        )
        .await;

    assert_eq!(started.message, None);
    let view = core.view().await;
    let port = view
        .web_access
        .as_ref()
        .unwrap()
        .listening_port
        .expect("it listens");
    assert!(view.restart_pending.is_empty(), "{view:?}");
    let address: std::net::SocketAddr = ([127, 0, 0, 1], port).into();
    assert_eq!(health(address).await, Some(200));

    core.save("off", enabled(false)).await;

    let refused = TcpStream::connect(address).await.unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
    assert_eq!(core.view().await.web_access.unwrap().listening_port, None);
    core.stop().await;
}

#[tokio::test]
async fn a_huge_host_list_in_an_include_file_does_not_stop_the_screen_or_the_save() {
    // 3,000 valid names of about 200 bytes: 600 KiB, over what a view carries.
    let hosts: Vec<String> = (0..3000)
        .map(|n| {
            format!(
                "host{n:05}-{}.{}.{}.test",
                "a".repeat(55),
                "b".repeat(60),
                "c".repeat(60)
            )
        })
        .collect();
    let list = hosts
        .iter()
        .map(|host| format!("\"{host}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let dir = dir_with(
        "version = 3\ninclude = [\"hosts.toml\"]\n[web]\nport = 0\n[core]\nidle_grace_secs = 3600\n",
    );
    let included = dir.path().join("hosts.toml");
    std::fs::write(&included, format!("[web]\nallowed_hosts = [{list}]\n")).unwrap();
    let before = std::fs::read(&included).unwrap();
    let mut core = Core::start(dir, &[]).await;

    let view = core.view().await;
    assert_eq!(view.saved.web_access.allowed_hosts, None);
    assert_eq!(view.saved.web_access.allowed_hosts_count, 3000);
    assert_eq!(view.running.web_access.allowed_hosts_count, 3000);

    core.save("on", enabled(true)).await;
    let port = core
        .view()
        .await
        .web_access
        .unwrap()
        .listening_port
        .unwrap();
    assert_eq!(health(([127, 0, 0, 1], port).into()).await, Some(200));
    core.save("off", enabled(false)).await;

    assert_eq!(std::fs::read(&included).unwrap(), before);
    core.stop().await;
}

#[tokio::test]
async fn a_core_started_with_web_stays_on_when_off_is_saved() {
    let dir =
        dir_with("version = 3\n[web]\nenabled = false\nport = 0\n[core]\nidle_grace_secs = 3600\n");
    let mut core = Core::start(dir, &["--web"]).await;
    let address = core.web().expect("--web listens");
    let view = core.view().await;
    assert!(view.web_access.as_ref().unwrap().forced);
    assert!(view.restart_pending.is_empty(), "{view:?}");

    let done = core.save("off", enabled(false)).await;

    assert_eq!(
        done.message.as_deref(),
        Some("Saved. Web access stays on: the core was started with --web.")
    );
    assert!(core.file().contains("enabled = false"));
    assert_eq!(health(address).await, Some(200));
    assert!(core.view().await.restart_pending.is_empty());
    core.stop().await;
}

#[tokio::test]
async fn under_web_an_enabled_save_leaves_the_listener_and_its_streams_alone_and_only_a_retry_applies()
 {
    // 1. A core started with --web on port 0, with an origin.
    let dir = dir_with(
        "version = 3\n[web]\nenabled = true\nport = 0\nallowed_origins = [\"https://a.test\"]\n[core]\nidle_grace_secs = 3600\n",
    );
    let mut core = Core::start(dir, &["--web"]).await;
    let address = core.web().unwrap();
    let port = address.port();
    // 2. The port it got is saved: it stays the same listener.
    core.save(
        "fix-port",
        WebAccessPatch {
            port: Some(port),
            ..Default::default()
        },
    )
    .await;
    // 3. An event stream and a kept-alive connection on that port.
    let mut kept = TcpStream::connect(address).await.unwrap();
    assert_eq!(health_on(&mut kept, address).await, Some(200));
    let mut events = open_events(address).await;
    let mut seen = String::new();
    // 4. Another key waits for a restart: an origin saved in the Config file.
    let text = core.file().replace("https://a.test", "https://b.test");
    core.save_document("origin", &text).await;
    // 5. What the restart band says now.
    let band = core.view().await.restart_pending;
    assert_eq!(band, [FeatureSection::WebAccess]);
    // 6. and 7. Off, then the same off again, from the Features screen.
    for id in ["off-1", "off-2"] {
        let done = core.save(id, enabled(false)).await;
        assert_eq!(
            done.message.as_deref(),
            Some("Saved. Web access stays on: the core was started with --web.")
        );
        assert!(core.file().contains("enabled = false"));
        assert_eq!(health_on(&mut kept, address).await, Some(200), "{id}");
        // The stream is alive: it carries this very operation.
        assert!(
            stream_has(&mut events, &mut seen, id).await,
            "{id}: the stream ended"
        );
        let view = core.view().await;
        assert_eq!(view.web_access.unwrap().listening_port, Some(port), "{id}");
        assert_eq!(view.restart_pending, band, "{id}");
    }
    // 8. An explicit Retry applies what was saved.
    let before = core.file();
    let done = core
        .save(
            "retry",
            WebAccessPatch {
                enabled: Some(false),
                retry: true,
                ..Default::default()
            },
        )
        .await;
    assert_eq!(done.message.as_deref(), Some("Web access started."));
    assert_eq!(core.file(), before);
    let view = core.view().await;
    assert_eq!(view.web_access.as_ref().unwrap().listening_port, Some(port));
    assert!(view.restart_pending.is_empty(), "{view:?}");
    // The listener was made again for the new origin: the old stream ended.
    assert!(ended(&mut events).await);
    assert_eq!(health(address).await, Some(200));
    core.stop().await;
}
