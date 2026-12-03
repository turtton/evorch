//! The test owns each response socket, so an ACK cannot arrive before its gate opens.
use super::{
    diagnostics::{exec_read, kinds, mcp_call, notice},
    observation::{read_request, send_chunk},
    *,
};
use event_bus::{
    CursorTransportObservation, DiagnosticEvent, EventBus, EventKind, EventReceiver, ProviderEvent,
    ProviderFailureKind, event::diagnostic_codes,
};
use futures_util::StreamExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinSet,
};

#[derive(Default)]
struct Appends {
    received: AtomicUsize,
    active: AtomicUsize,
    max_active: AtomicUsize,
}

struct Append {
    socket: TcpStream,
    id: String,
    seq: u64,
    payload: Vec<u8>,
    appends: Arc<Appends>,
    awaiting_response: bool,
}
impl Append {
    async fn ack(mut self, status: u16) {
        self.appends.active.fetch_sub(1, Ordering::SeqCst);
        self.awaiting_response = false;
        reply(&mut self.socket, status).await;
    }
}
impl Drop for Append {
    fn drop(&mut self) {
        if self.awaiting_response {
            self.appends.active.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

struct RunSse {
    socket: TcpStream,
    id: String,
}
impl RunSse {
    async fn headers(&mut self) {
        self.socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/connect+proto\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
    }

    async fn frame(&mut self, frame: Proto) {
        send_chunk(&mut self.socket, &wire::frame(&frame.0)).await;
    }

    async fn end(&mut self) {
        self.frame(end()).await;
        send_chunk(&mut self.socket, &[2, 0, 0, 0, 2, b'{', b'}']).await;
        // Keep the HTTP body open, so the reader closing its half is a signal
        // that it processed the Connect end (without an ACK to finish the run).
    }
}

async fn reply(socket: &mut TcpStream, status: u16) {
    socket
        .write_all(
            format!("HTTP/1.1 {status} Response\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
}

async fn client_disconnected(socket: &mut TcpStream) {
    assert_eq!(socket.read(&mut [0; 1]).await.unwrap(), 0);
}

struct Fixture {
    client: CursorClient,
    auth: ProviderAuth,
    request: ChatRequest,
    events: EventReceiver,
    runs: mpsc::Receiver<RunSse>,
    appends: mpsc::Receiver<Append>,
    stats: Arc<Appends>,
    server: JoinSet<()>,
}
impl Fixture {
    async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let store = Arc::new(InMemoryCursorTokenStore::new());
        store.save(&token()).unwrap();
        let bus = Arc::new(EventBus::new(32));
        let events = bus.subscribe();
        let client = CursorClient::new(
            CursorConfig {
                base_url: format!("http://{}", listener.local_addr().unwrap()),
                event_bus: Some(bus),
            },
            store,
        )
        .unwrap();
        let (run_tx, runs) = mpsc::channel(1);
        let (append_tx, appends) = mpsc::channel(16);
        let stats = Arc::new(Appends::default());
        let shared = stats.clone();
        let mut server = JoinSet::new();
        server.spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    incoming = listener.accept() => {
                        let (socket, _) = incoming.unwrap();
                        connections.spawn(request_socket(socket, run_tx.clone(), append_tx.clone(), shared.clone()));
                    }
                    joined = connections.join_next(), if !connections.is_empty() => joined.unwrap().unwrap(),
                }
            }
        });
        Self {
            client,
            auth: ProviderAuth::new(""),
            request: request(),
            events,
            runs,
            appends,
            stats,
            server,
        }
    }

    async fn open(&mut self) -> (DeltaStream, RunSse, Append) {
        let (stream, (run, first)) =
            tokio::join!(self.client.stream(&self.auth, &self.request), async {
                let mut run = self.runs.recv().await.unwrap();
                let first = receive_append(&mut self.appends, &run.id, 0).await;
                assert!(wire::nested(&first.payload, 1).unwrap().is_some());
                run.headers().await;
                (run, first)
            });
        (stream.unwrap(), run, first)
    }

    async fn append(&mut self, run: &RunSse, seq: u64) -> Append {
        receive_append(&mut self.appends, &run.id, seq).await
    }

    fn assert_appends(&self, total: usize) {
        assert_eq!(self.stats.received.load(Ordering::SeqCst), total);
        assert_eq!(self.stats.max_active.load(Ordering::SeqCst), 1);
    }

    fn assert_success(&mut self) -> CursorTransportObservation {
        let mut completed = Vec::new();
        let mut usage = 0;
        for event in self.events.drain_pending_snapshot() {
            match event.kind {
                EventKind::Provider(ProviderEvent::RequestCompleted {
                    cursor_transport, ..
                }) => {
                    completed.push(cursor_transport.unwrap());
                }
                EventKind::Provider(ProviderEvent::RequestFailed { .. }) => {
                    panic!("unexpected failure")
                }
                EventKind::Usage(_) => usage += 1,
                _ => {}
            }
        }
        assert_eq!(usage, 1);
        let [observation] = completed.try_into().unwrap();
        observation
    }

    fn assert_no_success(&mut self) -> Vec<ProviderFailureKind> {
        self.failures_and_diagnostics().0
    }

    fn failures_and_diagnostics(&mut self) -> (Vec<ProviderFailureKind>, Vec<DiagnosticEvent>) {
        let mut failures = Vec::new();
        let mut diagnostics = Vec::new();
        for event in self.events.drain_pending_snapshot() {
            match event.kind {
                EventKind::Provider(ProviderEvent::RequestFailed { failure, .. }) => {
                    failures.push(failure)
                }
                EventKind::Provider(ProviderEvent::RequestCompleted { .. })
                | EventKind::Usage(_) => {
                    panic!("unexpected success before or without a successful drain");
                }
                EventKind::Diagnostic(event)
                    if event.code == diagnostic_codes::CURSOR_TOOL_OBSERVATION =>
                {
                    diagnostics.push(event);
                }
                _ => {}
            }
        }
        (failures, diagnostics)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort_all();
    }
}

async fn request_socket(
    mut socket: TcpStream,
    runs: mpsc::Sender<RunSse>,
    appends: mpsc::Sender<Append>,
    stats: Arc<Appends>,
) {
    let Some((path, body)) = read_request(&mut socket).await else {
        return;
    };
    match path.as_str() {
        "/agent.v1.AgentService/RunSSE" => {
            let id = wire::string(&body[5..], 1).unwrap();
            assert!(!id.is_empty());
            assert!(runs.send(RunSse { socket, id }).await.is_ok());
        }
        "/aiserver.v1.BidiService/BidiAppend" => {
            let id = wire::string(child(&body, 2), 1).unwrap();
            let seq = wire::integer(&body, 3).unwrap().unwrap();
            let payload = child(&body, 4).to_vec();
            stats.received.fetch_add(1, Ordering::SeqCst);
            let active = stats.active.fetch_add(1, Ordering::SeqCst) + 1;
            stats.max_active.fetch_max(active, Ordering::SeqCst);
            assert!(
                appends
                    .send(Append {
                        socket,
                        id,
                        seq,
                        payload,
                        appends: stats,
                        awaiting_response: true
                    })
                    .await
                    .is_ok()
            );
        }
        "/agent.v1.AgentService/GetUsableModels" | "/aiserver.v1.AiService/AvailableModels" => {
            reply(&mut socket, 404).await
        }
        path => panic!("unexpected RPC: {path}"),
    }
}

async fn receive_append(mailbox: &mut mpsc::Receiver<Append>, id: &str, seq: u64) -> Append {
    let append = mailbox.recv().await.unwrap();
    assert_eq!(append.id, id);
    assert_eq!(append.seq, seq);
    append
}

fn text(text: &str) -> Proto {
    Proto::new().message(1, Proto::new().message(1, Proto::new().string(1, text)))
}
fn kv(id: u64, field: u32, value: Proto) -> Proto {
    Proto::new().message(4, Proto::new().integer(1, id).message(field, value))
}
fn get(id: u64) -> Proto {
    kv(id, 2, Proto::new().bytes(1, b"key"))
}
async fn next(stream: &mut DeltaStream) -> StreamEvent {
    stream.next().await.unwrap().unwrap()
}
async fn assert_completed(stream: &mut DeltaStream) {
    assert!(matches!(next(stream).await, StreamEvent::Completed { .. }));
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn opening_and_mid_run_acks_do_not_gate_later_deltas() {
    let mut fixture = Fixture::new().await;
    let (mut stream, mut run, first) = fixture.open().await;
    run.frame(text("before opening ACK")).await;
    assert!(
        matches!(next(&mut stream).await, StreamEvent::TextDelta { text } if text == "before opening ACK")
    );
    first.ack(200).await;

    run.frame(get(2)).await;
    let (delta, second) = tokio::join!(next(&mut stream), async {
        let second = fixture.append(&run, 1).await;
        run.frame(Proto::new().message(
            1,
            Proto::new().message(4, Proto::new().string(1, "before KV ACK")),
        ))
        .await;
        second
    });
    assert!(matches!(delta, StreamEvent::ReasoningDelta { text } if text == "before KV ACK"));
    second.ack(200).await;
    run.end().await;
    assert_completed(&mut stream).await;
    fixture.assert_appends(2);
    let observation = fixture.assert_success();
    assert_eq!(observation.append_count, 2);
    assert_eq!(observation.receive_blocked_on_append_ms, 0);
}

#[tokio::test]
async fn replies_stay_in_wire_order_across_a_full_queue_and_drain() {
    let mut fixture = Fixture::new().await;
    let (mut stream, mut run, first) = fixture.open().await;
    first.ack(200).await;
    run.frame(kv(1, 3, Proto::new().bytes(1, b"key").bytes(2, b"value")))
        .await;

    let (delta, set) = tokio::join!(next(&mut stream), async {
        let set = fixture.append(&run, 1).await;
        run.frame(get(2)).await;
        run.frame(Proto::new().message(7, Proto::new().integer(1, 3).message(2, Proto::new())))
            .await;
        run.frame(Proto::new().message(2, Proto::new().integer(1, 4).message(4, Proto::new())))
            .await;
        run.frame(text("four replies queued")).await;
        set
    });
    assert!(matches!(delta, StreamEvent::TextDelta { text } if text == "four replies queued"));
    assert_eq!(
        set.payload,
        Proto::new()
            .message(3, Proto::new().integer(1, 1).message(3, Proto::new()))
            .0
    );

    // Another required reply arrives while set is still in flight and four replies are queued.
    run.frame(get(5)).await;
    run.end().await;
    let mut completion = std::pin::pin!(stream.next());
    tokio::select! {
        result = &mut completion => panic!("run finished before releasing any queued reply: {result:?}"),
        () = async {
            set.ack(200).await;
            let get = fixture.append(&run, 2).await;
            assert_eq!(get.payload, Proto::new().message(3, Proto::new().integer(1, 2).message(2, Proto::new().bytes(1, b"value"))).0);
            get.ack(200).await;
            let query = fixture.append(&run, 3).await;
            let reply = child(&query.payload, 6);
            assert_eq!(wire::integer(reply, 1).unwrap(), Some(3));
            assert!(!wire::string(child(child(reply, 2), 2), 1).unwrap().is_empty());
            query.ack(200).await;
            let throw = fixture.append(&run, 4).await;
            let reply = child(child(&throw.payload, 5), 2);
            assert_eq!(wire::integer(reply, 1).unwrap(), Some(4));
            assert_eq!(wire::string(reply, 4).unwrap(), "UNSUPPORTED_EXEC");
            throw.ack(200).await;
            let close = fixture.append(&run, 5).await;
            assert_eq!(close.payload, Proto::new().message(5, Proto::new().message(1, Proto::new().integer(1, 4))).0);
            close.ack(200).await;
        } => {}
    }
    let last = fixture.append(&run, 6).await;
    assert_eq!(
        last.payload,
        Proto::new()
            .message(
                3,
                Proto::new()
                    .integer(1, 5)
                    .message(2, Proto::new().bytes(1, b"value"))
            )
            .0
    );
    tokio::select! {
        result = &mut completion => panic!("run finished before the final ACK: {result:?}"),
        () = client_disconnected(&mut run.socket) => {}
    }
    assert!(futures_util::poll!(&mut completion).is_pending());
    assert!(fixture.assert_no_success().is_empty());
    last.ack(200).await;
    assert!(matches!(
        completion.await.unwrap().unwrap(),
        StreamEvent::Completed { .. }
    ));
    fixture.assert_appends(7);
    assert_eq!(fixture.assert_success().append_count, 7);
}

#[tokio::test]
async fn failing_final_ack_fails_the_drain_without_usage() {
    let mut fixture = Fixture::new().await;
    let (mut stream, mut run, first) = fixture.open().await;
    run.end().await;

    let mut completion = std::pin::pin!(stream.next());
    tokio::select! {
        result = &mut completion => panic!("run finished before the final ACK: {result:?}"),
        () = client_disconnected(&mut run.socket) => {}
    }
    assert!(futures_util::poll!(&mut completion).is_pending());
    assert!(fixture.assert_no_success().is_empty());
    first.ack(503).await;
    assert!(matches!(
        completion.await,
        Some(Err(ProviderError::Http { status: 503, .. }))
    ));
    assert_eq!(
        fixture.assert_no_success(),
        [ProviderFailureKind::Http { status: 503 }]
    );
    fixture.assert_appends(1);
}

#[tokio::test]
async fn writer_failure_interrupts_a_wait_for_run_headers() {
    let mut fixture = Fixture::new().await;
    let (mut run, error) = {
        let mut start = std::pin::pin!(fixture.client.stream(&fixture.auth, &fixture.request));
        let pair = tokio::select! {
            _ = &mut start => panic!("RunSSE has not sent headers"),
            pair = opening_requests(&mut fixture.runs, &mut fixture.appends) => pair,
        };
        let (run, first) = pair;
        first.ack(503).await;
        (
            run,
            start.await.err().expect("opening append must fail the run"),
        )
    };
    assert!(matches!(error, ProviderError::Http { status: 503, .. }));
    client_disconnected(&mut run.socket).await;
    assert_eq!(
        fixture.assert_no_success(),
        [ProviderFailureKind::Http { status: 503 }]
    );
    fixture.assert_appends(1);
}

#[tokio::test]
async fn writer_failure_interrupts_a_wait_for_body() {
    let mut fixture = Fixture::new().await;
    let (mut stream, mut run, first) = fixture.open().await;
    let mut waiting = std::pin::pin!(stream.next());
    assert!(futures_util::poll!(&mut waiting).is_pending());
    first.ack(503).await;
    assert!(matches!(
        waiting.await,
        Some(Err(ProviderError::Http { status: 503, .. }))
    ));
    client_disconnected(&mut run.socket).await;
    assert_eq!(
        fixture.assert_no_success(),
        [ProviderFailureKind::Http { status: 503 }]
    );
    fixture.assert_appends(1);
}

#[tokio::test]
async fn receive_failure_cancels_sends_and_reports_only_acknowledged_rejections() {
    for ack_throw in [false, true] {
        let mut fixture = Fixture::new().await;
        let (mut stream, mut run, first) = fixture.open().await;
        first.ack(200).await;
        run.frame(notice(2, "e1", mcp_call("lookup", "c1"), ""))
            .await;
        run.frame(exec_read(1, "r1")).await;
        run.frame(text("throw and close enqueued")).await;
        assert!(matches!(
            next(&mut stream).await,
            StreamEvent::TextDelta { .. }
        ));

        let throw = fixture.append(&run, 1).await;
        assert_eq!(
            wire::string(child(child(&throw.payload, 5), 2), 4).unwrap(),
            "UNSUPPORTED_EXEC"
        );
        let (mut pending, expected): (_, &[_]) = if ack_throw {
            throw.ack(200).await;
            let close = fixture.append(&run, 2).await;
            (close, &["unsupported_native_exec"])
        } else {
            (throw, &[])
        };
        let mut error_frame = wire::frame(br#"{"error":{"code":"internal"}}"#);
        error_frame[0] = 2;
        send_chunk(&mut run.socket, &error_frame).await;
        assert!(matches!(
            stream.next().await,
            Some(Err(ProviderError::Http { status: 500, .. }))
        ));
        assert!(stream.next().await.is_none());

        tokio::join!(
            client_disconnected(&mut run.socket),
            client_disconnected(&mut pending.socket)
        );
        let (failures, diagnostics) = fixture.failures_and_diagnostics();
        assert_eq!(failures, [ProviderFailureKind::Http { status: 500 }]);
        assert_eq!(kinds(&diagnostics), expected);
        fixture.assert_appends(if ack_throw { 3 } else { 2 });
    }
}

#[tokio::test]
async fn dropping_start_cancels_the_writer_and_releases_the_conversation() {
    let mut fixture = Fixture::new().await;
    let (mut run, mut first) = {
        let mut start = std::pin::pin!(fixture.client.stream(&fixture.auth, &fixture.request));
        tokio::select! {
            _ = &mut start => panic!("RunSSE has not sent headers"),
            pair = opening_requests(&mut fixture.runs, &mut fixture.appends) => pair,
        }
    };
    assert_cancelled(&mut fixture, &mut run, &mut first).await;
}

#[tokio::test]
async fn dropping_stream_discards_queued_replies_and_cancels_in_flight_append() {
    let mut fixture = Fixture::new().await;
    let (mut stream, mut run, mut first) = fixture.open().await;
    run.frame(get(1)).await;
    run.frame(text("queued")).await;
    assert!(matches!(next(&mut stream).await, StreamEvent::TextDelta { text } if text == "queued"));
    drop(stream);
    assert_cancelled(&mut fixture, &mut run, &mut first).await;
}

async fn assert_cancelled(fixture: &mut Fixture, run: &mut RunSse, first: &mut Append) {
    tokio::join!(
        client_disconnected(&mut run.socket),
        client_disconnected(&mut first.socket)
    );
    let session = fixture
        .client
        .sessions
        .lock()
        .await
        .values()
        .next()
        .unwrap()
        .clone();
    assert!(
        session.try_lock().is_ok(),
        "the same conversation lock must be released"
    );
    assert_eq!(fixture.assert_no_success().len(), 1);
    fixture.assert_appends(1);
}

async fn opening_requests(
    runs: &mut mpsc::Receiver<RunSse>,
    appends: &mut mpsc::Receiver<Append>,
) -> (RunSse, Append) {
    let run = runs.recv().await.unwrap();
    let first = receive_append(appends, &run.id, 0).await;
    (run, first)
}
