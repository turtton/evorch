use sandbox::Secret;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
#[cfg(windows)]
use tempfile::TempDir as TestDir;
#[cfg(unix)]
use test_socket_dir::SplitDir as TestDir;
#[cfg(unix)]
use tokio::net::{UnixListener as Listener, UnixStream as Stream};
#[cfg(windows)]
#[path = "mcp_stdio/windows.rs"]
mod windows;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    sync::mpsc,
};
use tools::mcp::{
    McpErrorKind,
    approval::ApprovalLedger,
    transport::{
        stdio::{StdioShutdownClock, StdioShutdownPolicy, StdioTransport},
        *,
    },
    types::*,
};
#[cfg(windows)]
use windows::{Listener, Stream};

#[derive(Debug)]
struct TestClock(bool);
#[async_trait::async_trait]
impl StdioShutdownClock for TestClock {
    async fn expired(&self, _: Duration) {
        if !self.0 {
            std::future::pending::<()>().await;
        }
    }
}
struct Limiter {
    live: Arc<AtomicUsize>,
    released: mpsc::UnboundedSender<()>,
    limit: usize,
}
struct Permit {
    live: Arc<AtomicUsize>,
    released: mpsc::UnboundedSender<()>,
}
impl McpProcessPermit for Permit {}
impl Drop for Permit {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::AcqRel);
        let _ = self.released.send(());
    }
}
impl McpProcessLimiter for Limiter {
    fn try_acquire(&self, _: &Path) -> Result<Box<dyn McpProcessPermit>, McpErrorKind> {
        let mut live = self.live.load(Ordering::Acquire);
        loop {
            if live >= self.limit {
                return Err(McpErrorKind::ProcessLimitReached);
            }
            match self.live.compare_exchange_weak(
                live,
                live + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(current) => live = current,
            }
        }
        Ok(Box::new(Permit {
            live: self.live.clone(),
            released: self.released.clone(),
        }))
    }
}
// Bound waits for the Windows controls even when a peer fails before
// announcing itself. The Unix tests retain their event-driven timing.
async fn within<F: std::future::Future>(future: F) -> F::Output {
    #[cfg(windows)]
    return tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("MCP fixture deadline");
    #[cfg(unix)]
    future.await
}

struct Harness {
    dir: TestDir,
    control: PathBuf,
    listener: Listener,
    limiter: Arc<Limiter>,
    released: mpsc::UnboundedReceiver<()>,
    ledger: ApprovalLedger,
    inspection: McpApprovalInspection,
}
impl Harness {
    fn new(steps: &[Value]) -> Self {
        // Keep the Unix socket path below the OS's sockaddr_un limit even when
        // the runner's TMPDIR is a long scratch path.
        #[cfg(unix)]
        let dir = TestDir::new();
        #[cfg(windows)]
        let dir = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(
            root.join("peer.jsonl"),
            steps.iter().map(|s| format!("{s}\n")).collect::<String>(),
        )
        .unwrap();
        #[cfg(unix)]
        let (control, listener) = {
            let endpoint = dir.sockets().join("control");
            let listener = Listener::bind(&endpoint).unwrap();
            (endpoint, listener)
        };
        #[cfg(windows)]
        let (control, listener) = Listener::new();
        #[cfg(unix)]
        let executable = server_binary();
        #[cfg(windows)]
        let executable = {
            // Cargo output may be hard-linked. Use a fresh installed image.
            let image = root.join("MCP test server.exe");
            std::fs::copy(server_binary(), &image).unwrap();
            image
        };
        let (released, rx) = mpsc::unbounded_channel();
        let ledger = ApprovalLedger::at_user_config_dir(root.join("consent")).unwrap();
        let inspection = McpApprovalInspection {
            scope: ApprovalScope {
                canonical_root: root.clone(),
                server_id: "fixture".into(),
            },
            source_revision: config::mcp::SourceRevision::from_sources(None, Some(b"fixture")),
            fingerprint: ApprovalFingerprint::from_projection(b"stdio-test-fixture"),
            summary: McpApprovalSummary {
                executable: Some(executable),
                canonical_cwd: Some(root),
                destination: None,
                environment_keys: vec![],
                secret_references: vec![],
            },
            warnings: vec![ApprovalWarning::HostProcessOutsideSandbox],
            approved_ips: vec![],
        };
        Self {
            dir,
            control,
            listener,
            limiter: Arc::new(Limiter {
                live: Arc::new(AtomicUsize::new(0)),
                released,
                limit: 1,
            }),
            released: rx,
            ledger,
            inspection,
        }
    }
    fn server(&self) -> ResolvedMcpServer {
        let root = &self.inspection.scope.canonical_root;
        ResolvedMcpServer {
            scope: self.inspection.scope.clone(),
            fingerprint: self.inspection.fingerprint,
            transport: ResolvedMcpTransport::Stdio {
                executable: self.inspection.summary.executable.clone().unwrap(),
                args: vec![
                    Secret::from(root.join("peer.jsonl").to_string_lossy().into_owned()),
                    Secret::from(self.control.to_string_lossy().into_owned()),
                ],
                cwd: root.clone(),
                env: BTreeMap::new(),
            },
            startup_timeout: Duration::from_secs(600),
            request_timeout: Duration::from_secs(600),
        }
    }
    fn approval(&self) -> ApprovalPermit {
        let preview = self.ledger.preview(&self.inspection).unwrap();
        self.ledger
            .approve(
                &ConfirmMcpApproval {
                    preview_id: preview.id,
                    scope: preview.scope,
                    expected_revision: preview.source_revision,
                    expected_fingerprint: preview.fingerprint,
                },
                &self.inspection,
            )
            .unwrap();
        self.ledger.check(&self.inspection).unwrap()
    }
    async fn connect(&self) -> Arc<StdioTransport> {
        self.connect_clock(false).await
    }
    async fn connect_clock(&self, expires: bool) -> Arc<StdioTransport> {
        self.connect_cancel(expires, CancelContext::default()).await
    }
    async fn connect_cancel(&self, expires: bool, cancel: CancelContext) -> Arc<StdioTransport> {
        within(StdioTransport::connect_with_policy(
            self.server(),
            self.approval(),
            self.limiter.clone(),
            cancel,
            StdioShutdownPolicy {
                stdin_grace: Duration::ZERO,
                term_grace: Duration::ZERO,
                clock: Arc::new(TestClock(expires)),
            },
        ))
        .await
        .unwrap()
    }
    async fn connection(&self, descendant: bool) -> BufReader<Stream> {
        #[cfg(unix)]
        let stream = {
            let _ = descendant;
            self.listener.accept().await.unwrap().0
        };
        #[cfg(windows)]
        let stream = self.listener.accept(descendant).await;
        BufReader::new(stream)
    }

    async fn peer(&self) -> BufReader<Stream> {
        let mut peer = self.connection(false).await;
        event(&mut peer, "started").await;
        peer
    }
    async fn assert_released(&mut self) {
        within(self.released.recv()).await.unwrap();
        assert_eq!(self.limiter.live.load(Ordering::Acquire), 0);
    }
}
fn server_binary() -> PathBuf {
    // Cargo exposes these variables at run time; do not content-key a checkout
    // path into the test binary with env!.
    std::env::var_os("CARGO_BIN_EXE_mcp-test-server")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            // nextest may omit binary variables; its package's binaries still live
            // beside deps/, not in a shared CARGO_TARGET_DIR.
            std::env::current_exe()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join(format!("mcp-test-server{}", std::env::consts::EXE_SUFFIX))
        })
}
async fn event(peer: &mut BufReader<Stream>, name: &str) -> Value {
    within(next_event(peer, name)).await
}
async fn next_event(peer: &mut BufReader<Stream>, name: &str) -> Value {
    loop {
        let mut line = String::new();
        assert_ne!(
            peer.read_line(&mut line).await.unwrap(),
            0,
            "peer closed before {name}"
        );
        let value: Value = serde_json::from_str(&line).unwrap();
        if value["event"] == name {
            return value;
        }
    }
}
fn request(id: i64, method: &str) -> RpcRequest {
    RpcRequest {
        jsonrpc: "2.0".into(),
        id: RpcId::Number(id),
        method: method.into(),
        params: json!({}),
    }
}
fn sent(value: impl serde::Serialize) -> Value {
    json!({"event":"send","value":value})
}
fn received(id: i64) -> Value {
    json!({"event":"receive","value":{"jsonrpc":"2.0","id":id,"result":{}}})
}
fn cancel_request(id: i64, era: ProtocolEra, phase: RequestPhase) -> CancelRequest {
    CancelRequest {
        id: RpcId::Number(id),
        era,
        phase,
        transport: TransportKind::Stdio,
        issued: true,
        in_flight: true,
    }
}
async fn golden(name: &str) {
    let path = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("fixtures/mcp")
        .join(name);
    let steps: Vec<Value> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let mut h = Harness::new(&steps);
    let transport = h.connect().await;
    let mut peer = h.peer().await;
    let mut client = within(tools::mcp::McpClient::connect_transport(
        transport.clone(),
        "fixture".into(),
        TransportKind::Stdio,
        McpClientInfo {
            name: "evorch".into(),
            version: "0.1.0".into(),
        },
        Duration::from_secs(600),
        CancelContext::default(),
    ))
    .await
    .unwrap();
    assert_eq!(
        client.era(),
        if name.starts_with("modern") {
            ProtocolEra::Modern
        } else {
            ProtocolEra::Legacy
        }
    );
    let tools = within(client.list_tools()).await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");
    let result = within(client.call_tool("echo", json!({"text":"hello"})))
        .await
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(result.text(), "hello");
    event(&mut peer, "complete").await;
    within(transport.shutdown(ShutdownReason::Completed))
        .await
        .unwrap();
    h.assert_released().await;
}
#[tokio::test]
async fn golden_modern_stdio() {
    golden("modern-stdio.jsonl").await;
}
#[tokio::test]
async fn golden_legacy_stdio() {
    golden("legacy-stdio.jsonl").await;
}

#[tokio::test]
async fn stderr_does_not_deadlock() {
    let req = request(1, "tools/list");
    let mut h = Harness::new(&[
        sent(&req),
        json!({"event":"stderr","chunks":512}),
        received(1),
        json!({"event":"close"}),
    ]);
    let transport = h.connect().await;
    let mut peer = h.peer().await;
    let response = within(transport.exchange(req, CancelContext::default()))
        .await
        .unwrap();
    assert_eq!(response.frames().len(), 1);
    event(&mut peer, "stderr_drained").await;
    event(&mut peer, "complete").await;
    within(transport.shutdown(ShutdownReason::Completed))
        .await
        .unwrap();
    h.assert_released().await;
}
async fn cancellation(legacy_initialize: bool, sticky: bool) {
    let req = request(
        1,
        if legacy_initialize {
            "initialize"
        } else {
            "tools/call"
        },
    );
    let mut steps = vec![sent(&req)];
    if !legacy_initialize {
        steps.push(sent(
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}),
        ));
    }
    steps.extend([json!({"event":"stdin_closed"}), json!({"event":"close"})]);
    let mut h = Harness::new(&steps);
    let transport = h.connect().await;
    let mut peer = h.peer().await;
    let cancel = CancelContext::default();
    let task_transport = transport.clone();
    let task_cancel = cancel.clone();
    let task = tokio::spawn(async move { within(task_transport.exchange(req, task_cancel)).await });
    event(&mut peer, "read").await;
    if sticky {
        cancel.cancel();
    } else {
        within(transport.cancel(cancel_request(
            1,
            if legacy_initialize {
                ProtocolEra::Legacy
            } else {
                ProtocolEra::Modern
            },
            if legacy_initialize {
                RequestPhase::Initialize
            } else {
                RequestPhase::Request
            },
        )))
        .await
        .unwrap();
    }
    assert_eq!(
        within(task).await.unwrap().unwrap_err().kind,
        McpErrorKind::Cancelled
    );
    // Script rejects any initialize cancellation, and requires modern cancelled
    // to be read before EOF. Await an exact completion event, not a timeout.
    event(&mut peer, "complete").await;
    h.assert_released().await;
}
#[tokio::test]
async fn modern_stdio_sends_cancelled() {
    cancellation(false, false).await;
}
#[tokio::test]
async fn modern_stdio_context_sends_cancelled() {
    cancellation(false, true).await;
}
#[tokio::test]
async fn legacy_initialize_is_not_cancelled() {
    cancellation(true, false).await;
}

#[tokio::test]
async fn completed_ids_are_not_cancelled() {
    let req = request(1, "tools/list");
    let mut h = Harness::new(&[
        sent(&req),
        received(1),
        json!({"event":"stdin_closed"}),
        json!({"event":"close"}),
    ]);
    let transport = h.connect().await;
    let mut peer = h.peer().await;
    within(transport.exchange(req, CancelContext::default()))
        .await
        .unwrap();
    within(transport.cancel(cancel_request(
        1,
        ProtocolEra::Modern,
        RequestPhase::Request,
    )))
    .await
    .unwrap();
    within(transport.shutdown(ShutdownReason::Completed))
        .await
        .unwrap();
    event(&mut peer, "complete").await;
    h.assert_released().await;
}
#[tokio::test]
async fn unknown_call_outcome_is_not_replayed() {
    let req = request(1, "tools/call");
    let mut h = Harness::new(&[sent(&req), json!({"event":"close"})]);
    let transport = h.connect().await;
    let mut peer = h.peer().await;
    assert_eq!(
        within(transport.exchange(req, CancelContext::default()))
            .await
            .unwrap_err()
            .kind,
        McpErrorKind::OutcomeUnknown
    );
    event(&mut peer, "read").await;
    event(&mut peer, "complete").await;
    h.assert_released().await;
    // An explicit replacement consumes the sole restart. It only launches: no
    // old tools/call may be sent into the replacement process.
    within(transport.restart(CancelContext::default()))
        .await
        .unwrap();
    let mut peer = h.peer().await;
    assert_eq!(
        within(transport.restart(CancelContext::default()))
            .await
            .unwrap_err()
            .kind,
        McpErrorKind::Unavailable
    );
    within(transport.shutdown(ShutdownReason::Completed))
        .await
        .unwrap();
    let mut remaining = String::new();
    within(peer.read_to_string(&mut remaining)).await.unwrap();
    assert!(!remaining.contains("\"event\":\"read\""));
    h.assert_released().await;
}
#[tokio::test]
async fn stdio_shutdown_reaps_descendants() {
    let mut h = Harness::new(&[
        json!({"event":"spawn_descendant"}),
        json!({"event":"gate","name":"remain_alive"}),
        json!({"event":"close"}),
    ]);
    let transport = h.connect_clock(true).await;
    let _peer = h.peer().await;
    let mut descendant = h.connection(true).await;
    event(&mut descendant, "descendant_ready").await;
    assert_eq!(h.limiter.live.load(Ordering::Acquire), 1);
    within(transport.shutdown(ShutdownReason::Completed))
        .await
        .unwrap();
    // Descendant deliberately holds the inherited stdio pipes and its own
    // control stream. EOF proves group cleanup, not merely leader reap.
    let mut byte = [0];
    assert_eq!(within(descendant.read(&mut byte)).await.unwrap(), 0);
    h.assert_released().await;
}
#[tokio::test]
async fn owner_drop_reaps_descendants() {
    let mut h = Harness::new(&[
        json!({"event":"spawn_descendant"}),
        json!({"event":"gate","name":"remain_alive"}),
        json!({"event":"close"}),
    ]);
    let transport = h.connect_clock(true).await;
    let _peer = h.peer().await;
    let mut descendant = h.connection(true).await;
    event(&mut descendant, "descendant_ready").await;
    drop(transport);
    let mut byte = [0];
    assert_eq!(within(descendant.read(&mut byte)).await.unwrap(), 0);
    h.assert_released().await;
}
#[tokio::test]
async fn unapproved_stdio_never_spawns() {
    let mut h = Harness::new(&[json!({"event":"close"})]);
    let mut server = h.server();
    server.fingerprint = ApprovalFingerprint::from_projection(b"not-approved");
    let result = within(StdioTransport::connect(
        server,
        h.approval(),
        h.limiter.clone(),
        CancelContext::default(),
    ))
    .await;
    assert!(matches!(result, Err(error) if error.kind == McpErrorKind::NeedsApproval));
    assert_eq!(h.limiter.live.load(Ordering::Acquire), 0);
    // No permit was even acquired, and a non-waiting admission denial must also
    // happen before spawn. Successful launch would connect to our socket.
    assert!(h.released.try_recv().is_err());
    let limited = Arc::new(Limiter {
        live: Arc::new(AtomicUsize::new(0)),
        released: h.limiter.released.clone(),
        limit: 0,
    });
    let result = within(StdioTransport::connect(
        h.server(),
        h.approval(),
        limited,
        CancelContext::default(),
    ))
    .await;
    assert!(matches!(result, Err(error) if error.kind == McpErrorKind::ProcessLimitReached));
    assert!(h.released.try_recv().is_err());
}
#[tokio::test]
async fn legacy_server_request_is_rejected_without_call_mutex() {
    let req = request(1, "initialize");
    let mut h = Harness::new(&[
        sent(&req),
        json!({"event":"receive","value":{"jsonrpc":"2.0","id":99,"method":"sampling/createMessage","params":{}}}),
        sent(json!({"jsonrpc":"2.0","id":99,"error":{"code":-32601,"message":"Method not found"}})),
        received(1),
        json!({"event":"close"}),
    ]);
    let transport = h.connect().await;
    let mut peer = h.peer().await;
    within(transport.exchange(req, CancelContext::default()))
        .await
        .unwrap();
    event(&mut peer, "complete").await;
    within(transport.shutdown(ShutdownReason::Completed))
        .await
        .unwrap();
    h.assert_released().await;
}
#[tokio::test]
async fn malformed_and_oversized_stdout_fail_bounded() {
    for (raw, kind) in [
        (
            json!({"event":"raw","bytes":"not-json\n"}),
            McpErrorKind::Protocol,
        ),
        (
            json!({"event":"raw","repeat":MAX_FRAME_BYTES+1}),
            McpErrorKind::LimitExceeded,
        ),
    ] {
        let req = request(1, "tools/list");
        let mut h = Harness::new(&[
            sent(&req),
            raw,
            json!({"event":"stdin_closed"}),
            json!({"event":"close"}),
        ]);
        let transport = h.connect().await;
        let _peer = h.peer().await;
        assert_eq!(
            within(transport.exchange(req, CancelContext::default()))
                .await
                .unwrap_err()
                .kind,
            kind
        );
        h.assert_released().await;
    }
}
#[tokio::test]
async fn unknown_ids_are_ignored_but_bounded() {
    let req = request(1, "tools/list");
    let mut h = Harness::new(&[
        sent(&req),
        received(999),
        received(1),
        json!({"event":"close"}),
    ]);
    let transport = h.connect().await;
    let mut peer = h.peer().await;
    let response = within(transport.exchange(req, CancelContext::default()))
        .await
        .unwrap();
    assert_eq!(response.frames().len(), 1);
    assert!(matches!(
        &response.frames()[0],
        RpcFrame::Result {
            id: RpcId::Number(1),
            ..
        }
    ));
    event(&mut peer, "complete").await;
    within(transport.shutdown(ShutdownReason::Completed))
        .await
        .unwrap();
    h.assert_released().await;
}
#[tokio::test]
async fn environment_is_allowlisted_and_explicit_env_wins() {
    let mut h = Harness::new(&[
        json!({"event":"environment"}),
        json!({"event":"stdin_closed"}),
        json!({"event":"close"}),
    ]);
    let mut server = h.server();
    if let ResolvedMcpTransport::Stdio { env, .. } = &mut server.transport {
        env.insert(
            "LANG".into(),
            Secret::from("explicit-test-locale".to_owned()),
        );
        env.insert(
            "MCP_EXPLICIT".into(),
            Secret::from("explicit-value".to_owned()),
        );
    }
    let transport = within(StdioTransport::connect_with_policy(
        server,
        h.approval(),
        h.limiter.clone(),
        CancelContext::default(),
        StdioShutdownPolicy {
            clock: Arc::new(TestClock(false)),
            ..Default::default()
        },
    ))
    .await
    .unwrap();
    let mut peer = h.peer().await;
    let state = event(&mut peer, "environment").await;
    #[cfg(unix)]
    assert_eq!(state["cwd"], h.dir.path().to_string_lossy().as_ref());
    #[cfg(windows)]
    windows::same_cwd(h.dir.path(), state["cwd"].as_str().unwrap());
    assert_eq!(state["env"]["LANG"], "explicit-test-locale");
    assert_eq!(state["env"]["MCP_EXPLICIT"], "explicit-value");
    for key in state["env"].as_object().unwrap().keys() {
        assert!(
            tools::mcp::transport::stdio::INHERITED_ENVIRONMENT.contains(&key.as_str())
                || key == "MCP_EXPLICIT",
            "unexpected inherited key {key}"
        );
    }
    within(transport.shutdown(ShutdownReason::Completed))
        .await
        .unwrap();
    event(&mut peer, "complete").await;
    h.assert_released().await;
}

#[tokio::test]
async fn request_future_drop_flushes_cancelled_and_reaps() {
    for keep_owner in [false, true] {
        let req = request(1, "tools/call");
        let mut h = Harness::new(&[
            sent(&req),
            sent(
                json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}),
            ),
            json!({"event":"stdin_closed"}),
            json!({"event":"close"}),
        ]);
        let transport = h.connect().await;
        let mut peer = h.peer().await;
        let task_transport = transport.clone();
        let task = tokio::spawn(async move {
            within(task_transport.exchange(req, CancelContext::default())).await
        });
        event(&mut peer, "read").await;
        let _owner = if keep_owner {
            Some(transport)
        } else {
            drop(transport);
            None
        };
        task.abort();
        assert!(within(task).await.unwrap_err().is_cancelled());
        event(&mut peer, "complete").await;
        h.assert_released().await;
    }
}
#[test]
fn runtime_teardown_still_reaps_before_releasing_permit() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (mut h, transport, witness) = runtime.block_on(async {
        let h = Harness::new(&[
            json!({"event":"spawn_descendant"}),
            json!({"event":"gate","name":"never_continue"}),
            json!({"event":"close"}),
        ]);
        let transport = h.connect().await;
        #[cfg(unix)]
        let witness = {
            let peer = h.peer().await;
            let mut descendant = h.connection(true).await;
            event(&mut descendant, "descendant_ready").await;
            let descendant = descendant.into_inner().into_std().unwrap();
            descendant.set_nonblocking(false).unwrap();
            (peer, descendant)
        };
        #[cfg(windows)]
        let witness = windows::Witness::observe(&h).await;
        (h, transport, witness)
    });
    // Aborts the supervisor rather than calling transport.shutdown/Drop first.
    // Its fallback must use OS wait without relying on that dead runtime.
    drop(runtime);
    #[cfg(unix)]
    {
        let (_peer, mut descendant) = witness;
        h.released.blocking_recv().unwrap();
        let mut byte = [0];
        assert_eq!(std::io::Read::read(&mut descendant, &mut byte).unwrap(), 0);
    }
    #[cfg(windows)]
    {
        // The expired runtime cannot be used to drive this receiver.
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(h.assert_released());
        witness.assert_gone();
    }
    assert_eq!(h.limiter.live.load(Ordering::Acquire), 0);
    drop(transport);
}
#[tokio::test]
async fn frame_limit_is_inclusive_and_unknown_flood_is_bounded() {
    let req = request(1, "tools/list");
    let prefix = r#"{"jsonrpc":"2.0","id":1,"result":{"text":""#;
    let suffix = r#""}}"#;
    let raw = format!(
        "{prefix}{}{suffix}\n",
        "x".repeat(MAX_FRAME_BYTES - prefix.len() - suffix.len())
    );
    let mut h = Harness::new(&[
        sent(&req),
        json!({"event":"raw","bytes":raw}),
        json!({"event":"close"}),
    ]);
    let transport = h.connect().await;
    let mut peer = h.peer().await;
    let response = within(transport.exchange(req, CancelContext::default()))
        .await
        .unwrap();
    assert_eq!(response.received_bytes, MAX_FRAME_BYTES);
    event(&mut peer, "complete").await;
    within(transport.shutdown(ShutdownReason::Completed))
        .await
        .unwrap();
    h.assert_released().await;

    let req = request(2, "tools/list");
    let mut steps = vec![sent(&req)];
    steps.extend((0..=MAX_FRAMES_PER_EXCHANGE).map(|_| received(999)));
    // The peer stays alive until the transport closes its stdin, which happens
    // only after the supervisor has taken the reader's verdict. Exiting right
    // after the flood would race the process exit against the frame count.
    steps.push(json!({"event":"stdin_closed"}));
    steps.push(json!({"event":"close"}));
    let mut h = Harness::new(&steps);
    let transport = h.connect_clock(true).await;
    let mut peer = h.peer().await;
    // Drain the fixture's control events too; those do not belong to MCP and
    // their own backpressure must not obstruct this flood scenario.
    let drain = tokio::spawn(async move {
        let mut discard = Vec::new();
        within(peer.read_to_end(&mut discard)).await.unwrap();
    });
    assert_eq!(
        within(transport.exchange(req, CancelContext::default()))
            .await
            .unwrap_err()
            .kind,
        McpErrorKind::LimitExceeded
    );
    h.assert_released().await;
    within(drain).await.unwrap();
}

#[tokio::test]
async fn owner_cancellation_cleans_up_idle_and_active_sessions() {
    for (active, shared_cancel) in [(false, false), (true, false), (true, true)] {
        let req = request(1, "tools/call");
        let mut steps = Vec::new();
        if active {
            steps.push(sent(&req));
            steps.push(sent(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}})));
        }
        steps.extend([json!({"event":"stdin_closed"}), json!({"event":"close"})]);
        let mut h = Harness::new(&steps);
        let cancel = CancelContext::default();
        let transport = h.connect_cancel(false, cancel.clone()).await;
        let mut peer = h.peer().await;
        let task = if active {
            let transport = transport.clone();
            let request_cancel = if shared_cancel {
                cancel.clone()
            } else {
                CancelContext::default()
            };
            let task =
                tokio::spawn(async move { within(transport.exchange(req, request_cancel)).await });
            event(&mut peer, "read").await;
            Some(task)
        } else {
            None
        };
        cancel.cancel();
        event(&mut peer, "complete").await;
        if let Some(task) = task {
            assert_eq!(
                within(task).await.unwrap().unwrap_err().kind,
                McpErrorKind::Cancelled
            );
        }
        h.assert_released().await;
    }
}

#[tokio::test]
async fn discover_deadline_drop_quarantines_late_stdio_response() {
    let probe = request(1, "server/discover");
    let initialize = request(2, "initialize");
    let mut h = Harness::new(&[
        sent(&probe),
        sent(&initialize),
        received(1),
        received(2),
        json!({"event":"close"}),
    ]);
    let transport = h.connect().await;
    let mut peer = h.peer().await;
    let task_transport = transport.clone();
    let task = tokio::spawn(async move {
        within(task_transport.exchange(probe, CancelContext::default())).await
    });
    event(&mut peer, "read").await;
    // A protocol-layer deadline drops this future in exactly the same way.
    // We test the drop boundary, not elapsed time in an external subprocess.
    task.abort();
    assert!(within(task).await.unwrap_err().is_cancelled());
    let response = within(transport.exchange(initialize, CancelContext::default()))
        .await
        .unwrap();
    assert_eq!(response.frames().len(), 1);
    assert!(matches!(
        &response.frames()[0],
        RpcFrame::Result {
            id: RpcId::Number(2),
            ..
        }
    ));
    event(&mut peer, "complete").await;
    within(transport.shutdown(ShutdownReason::Completed))
        .await
        .unwrap();
    h.assert_released().await;
}

#[tokio::test]
async fn server_shutdown_does_not_cancel_the_shared_run() {
    let shared_run = CancelContext::default();
    let initialize = request(1, "initialize");
    let mut failed = Harness::new(&[
        sent(&initialize),
        json!({"event":"raw","bytes":"invalid\n"}),
        json!({"event":"close"}),
    ]);
    let failed_transport = failed.connect_cancel(false, shared_run.clone()).await;
    let _failed_peer = failed.peer().await;
    assert!(
        within(failed_transport.exchange(initialize, CancelContext::default()))
            .await
            .is_err()
    );
    failed.assert_released().await;
    assert!(!shared_run.is_cancelled());
    within(failed_transport.restart(shared_run.clone()))
        .await
        .unwrap();
    let _replacement_peer = failed.peer().await;
    assert!(!shared_run.is_cancelled());
    within(failed_transport.shutdown(ShutdownReason::InitializationFailed))
        .await
        .unwrap();
    failed.assert_released().await;
    assert!(!shared_run.is_cancelled());
    let req = request(1, "tools/list");
    let mut healthy = Harness::new(&[
        sent(&req),
        received(1),
        json!({"event":"stdin_closed"}),
        json!({"event":"close"}),
    ]);
    let transport = healthy.connect_cancel(false, shared_run.clone()).await;
    let mut peer = healthy.peer().await;
    within(transport.exchange(req, shared_run.clone()))
        .await
        .unwrap();
    within(transport.shutdown(ShutdownReason::Completed))
        .await
        .unwrap();
    event(&mut peer, "complete").await;
    healthy.assert_released().await;
    assert!(!shared_run.is_cancelled());
}

#[tokio::test]
async fn legacy_stdio_sends_cancelled_for_calls() {
    let initialize = request(1, "initialize");
    let call = request(2, "tools/call");
    let mut h = Harness::new(&[
        sent(&initialize),
        received(1),
        sent(&call),
        sent(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}})),
        json!({"event":"stdin_closed"}),
        json!({"event":"close"}),
    ]);
    let transport = h.connect().await;
    let mut peer = h.peer().await;
    within(transport.exchange(initialize, CancelContext::default()))
        .await
        .unwrap();
    // Consume initialization's read event before waiting for the call's event.
    event(&mut peer, "read").await;
    let task_transport = transport.clone();
    let task = tokio::spawn(async move {
        within(task_transport.exchange(call, CancelContext::default())).await
    });
    event(&mut peer, "read").await;
    within(transport.cancel(cancel_request(
        2,
        ProtocolEra::Legacy,
        RequestPhase::Request,
    )))
    .await
    .unwrap();
    assert_eq!(
        within(task).await.unwrap().unwrap_err().kind,
        McpErrorKind::Cancelled
    );
    event(&mut peer, "complete").await;
    h.assert_released().await;
}

impl Harness {
    async fn connect_owned(
        &self,
        ledger: &sandbox::SpawnLedger,
    ) -> Result<Arc<StdioTransport>, tools::mcp::McpError> {
        within(StdioTransport::connect_owned(
            self.server(),
            self.approval(),
            self.limiter.clone(),
            CancelContext::default(),
            StdioShutdownPolicy {
                stdin_grace: Duration::ZERO,
                term_grace: Duration::ZERO,
                clock: Arc::new(TestClock(true)),
            },
            Some(ledger.clone()),
        ))
        .await
    }
}

fn descendant_script() -> Vec<Value> {
    vec![
        json!({"event":"spawn_descendant"}),
        json!({"event":"gate","name":"remain_alive"}),
        json!({"event":"close"}),
    ]
}

// Given: a server registered in the core's ledger / When: the fence closes and
// the ledger stops and reaps what it owns / Then: the server, its descendant and
// its supervisor are all gone and the permit is released, without any Drop
#[tokio::test]
async fn ledger_stops_and_reaps_a_stdio_server_its_descendant_and_supervisor() {
    let mut h = Harness::new(&descendant_script());
    let ledger = sandbox::SpawnLedger::new();
    let _transport = h.connect_owned(&ledger).await.unwrap();
    let _peer = h.peer().await;
    let mut descendant = h.connection(true).await;
    event(&mut descendant, "descendant_ready").await;

    let children = ledger.children();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].kind, sandbox::ChildKind::McpStdio);
    assert_eq!(children[0].label.as_deref(), Some("fixture"));
    assert_eq!(ledger.workers().len(), 3);

    ledger.close_fence();
    assert_eq!(ledger.stop_all_children(), 1);
    within(ledger.reap_all_children()).await.unwrap();
    within(ledger.join_workers()).await.unwrap();

    let mut byte = [0];
    assert_eq!(within(descendant.read(&mut byte)).await.unwrap(), 0);
    assert_eq!(h.limiter.live.load(Ordering::Acquire), 0);
    assert!(ledger.workers().is_empty());
    assert_eq!(ledger.child_stats().reaped, 1);
    h.assert_released().await;
}

// Given: a live server whose workers the ledger aborts / When: the workers are
// joined and the children reaped / Then: the supervisor, reader, drainer and the
// fallback cleanup are all confirmed ended, the server and its descendant are
// gone, and the permit is released
#[tokio::test]
async fn aborting_the_supervisor_still_confirms_reader_drainer_and_cleanup() {
    let mut h = Harness::new(&descendant_script());
    let ledger = sandbox::SpawnLedger::new();
    let _transport = h.connect_owned(&ledger).await.unwrap();
    let _peer = h.peer().await;
    let mut descendant = h.connection(true).await;
    event(&mut descendant, "descendant_ready").await;
    assert_eq!(ledger.workers().len(), 3);

    ledger.close_fence();
    assert_eq!(ledger.abort_workers(), 3);
    within(ledger.join_workers()).await.unwrap();
    within(ledger.reap_all_children()).await.unwrap();

    assert!(ledger.workers().is_empty());
    let mut byte = [0];
    assert_eq!(within(descendant.read(&mut byte)).await.unwrap(), 0);
    assert_eq!(h.limiter.live.load(Ordering::Acquire), 0);
    assert_eq!(ledger.child_stats().reaped, 1);
    h.assert_released().await;
}

// Given: a closed spawn fence / When: a server connects, or a live one restarts /
// Then: no process starts, and the refusal is Unavailable
#[tokio::test]
async fn closed_fence_refuses_stdio_connect_and_restart() {
    let h = Harness::new(&descendant_script());
    let ledger = sandbox::SpawnLedger::new();
    let transport = h.connect_owned(&ledger).await.unwrap();
    let mut peer = h.peer().await;
    let mut descendant = h.connection(true).await;
    event(&mut descendant, "descendant_ready").await;

    ledger.close_fence();
    let restart = within(transport.restart(CancelContext::default())).await;

    assert!(matches!(restart, Err(error) if error.kind == McpErrorKind::Unavailable));
    let mut byte = [0];
    assert_eq!(within(descendant.read(&mut byte)).await.unwrap(), 0);
    assert_eq!(within(peer.read(&mut byte)).await.unwrap(), 0);
    within(ledger.join_workers()).await.unwrap();
    assert!(ledger.children().is_empty());
    assert_eq!(ledger.child_stats().registered, 1);

    let refused = h.connect_owned(&ledger).await;
    assert!(matches!(refused, Err(error) if error.kind == McpErrorKind::Unavailable));
    assert_eq!(ledger.child_stats().registered, 1);
    assert_eq!(h.limiter.live.load(Ordering::Acquire), 0);
}

/// A shutdown clock that decides nothing until the test releases it, so the
/// supervisor leaves a stopped-but-alive server alone and the test can look at it.
#[derive(Debug)]
struct GatedClock(tokio::sync::watch::Receiver<bool>);
#[async_trait::async_trait]
impl StdioShutdownClock for GatedClock {
    async fn expired(&self, _: Duration) {
        let _ = within(self.0.clone().wait_for(|released| *released)).await;
    }
}

/// A limiter that parks the launch (on its blocking thread) inside
/// `try_acquire`, after telling the test it got there, until the test opens the gate.
struct ParkedLimiter {
    inner: Arc<Limiter>,
    entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    gate: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}
impl McpProcessLimiter for ParkedLimiter {
    fn try_acquire(&self, root: &Path) -> Result<Box<dyn McpProcessPermit>, McpErrorKind> {
        if let Some(entered) = self.entered.lock().unwrap().take() {
            let _ = entered.send(());
        }
        #[cfg(unix)]
        let _ = self.gate.lock().unwrap().recv();
        #[cfg(windows)]
        self.gate
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(30))
            .unwrap();
        self.inner.try_acquire(root)
    }
}

// Given: a launch parked mid-way on its blocking thread / When: the caller
// drops its future, and only then the launch is released / Then: the launch is
// not cancelled: the server and its descendant start, the nobody-took-it session
// is stopped, both processes end, the ledger confirms the reap and the permit is
// released. (A FIFO write end held by both processes ends only when both are gone.)
#[tokio::test]
async fn a_launch_abandoned_mid_way_still_stops_its_server_descendant_and_releases_the_permit() {
    let mut h = Harness::new(&descendant_script());
    let ledger = sandbox::SpawnLedger::new();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (open_gate, gate) = std::sync::mpsc::channel();
    let limiter = Arc::new(ParkedLimiter {
        inner: h.limiter.clone(),
        entered: std::sync::Mutex::new(Some(entered_tx)),
        gate: std::sync::Mutex::new(gate),
    });
    let (release_clock, clock) = tokio::sync::watch::channel(false);
    #[cfg(windows)]
    let server = h.server();
    #[cfg(unix)]
    let (server, fifo) = {
        let root = h.inspection.scope.canonical_root.clone();
        let fifo = root.join("alive.fifo");
        make_fifo(&fifo);
        let server = ResolvedMcpServer {
            transport: ResolvedMcpTransport::Stdio {
                executable: "/bin/sh".into(),
                args: [
                    "-c",
                    "exec 3>\"$0\"; sleep 3600 & echo ready >&3; wait",
                    fifo.to_str().unwrap(),
                ]
                .map(|arg| Secret::from(arg.to_owned()))
                .to_vec(),
                cwd: root.clone(),
                env: BTreeMap::new(),
            },
            ..h.server()
        };
        (server, fifo)
    };
    let approval = h.approval();
    let launch = tokio::spawn(StdioTransport::connect_owned(
        server,
        approval,
        limiter,
        CancelContext::default(),
        StdioShutdownPolicy {
            stdin_grace: Duration::ZERO,
            term_grace: Duration::ZERO,
            clock: Arc::new(GatedClock(clock)),
        },
        Some(ledger.clone()),
    ));

    // When: the launch is parked and its caller is dropped, then it is released.
    within(entered_rx).await.unwrap();
    launch.abort();
    assert!(within(launch).await.err().unwrap().is_cancelled());
    assert_eq!(ledger.child_stats().registered, 0, "nothing started yet");
    open_gate.send(()).unwrap();

    // Then: the server and its descendant start despite the abandoned launch.
    #[cfg(windows)]
    let alive = windows::Witness::observe(&h).await;
    #[cfg(unix)]
    let alive = {
        let mut alive = tokio::io::BufReader::new(
            tokio::net::unix::pipe::OpenOptions::new()
                .open_receiver(&fifo)
                .unwrap(),
        );
        let mut ready = String::new();
        alive.read_line(&mut ready).await.unwrap();
        assert_eq!(ready, "ready\n");

        alive
    };
    // The server can write "ready" before the launch thread registers it.
    // Wait for the ledger's own event while the clock still gates shutdown.
    within(
        ledger
            .watch_children()
            .wait_for(|activity| activity.live > 0),
    )
    .await
    .unwrap();
    let children = ledger.children();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].kind, sandbox::ChildKind::McpStdio);

    // Releasing the clock lets the supervisor stop and reap them.
    #[cfg(windows)]
    alive.assert_live();
    release_clock.send(true).unwrap();
    #[cfg(unix)]
    {
        assert!(alive.buffer().is_empty());
        // A blocking read: kqueue does not wake a FIFO reader when its last writer
        // closes, so on Apple systems Tokio would wait on the end forever.
        let alive = alive.into_inner().into_blocking_fd().unwrap();
        let rest = tokio::task::spawn_blocking(move || {
            let mut rest = Vec::new();
            std::io::Read::read_to_end(&mut std::fs::File::from(alive), &mut rest).map(|_| rest)
        })
        .await
        .unwrap()
        .unwrap();
        assert!(rest.is_empty());
    }
    h.assert_released().await;
    within(ledger.reap_all_children()).await.unwrap();
    within(ledger.join_workers()).await.unwrap();
    #[cfg(windows)]
    alive.assert_gone();
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (1, 1, 0)
    );
    assert_eq!(h.limiter.live.load(Ordering::Acquire), 0);
}

/// `rustix::fs::mknodat` does not exist on Apple targets, `mkfifo(3)` does on every Unix.
#[cfg(unix)]
fn make_fifo(path: &std::path::Path) {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    let rc = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo: {}", std::io::Error::last_os_error());
}
