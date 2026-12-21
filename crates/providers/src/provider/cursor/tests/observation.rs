//! Per-attempt transport observation over a loopback keep-alive server.
//!
//! The server counts what it independently sees (accepted connections, requests already
//! served on each connection, appends), so the observation is checked against that ground
//! truth and not against the client's own bookkeeping. No assertion depends on elapsed time.
use super::*;
use event_bus::{
    CursorHttpVersion, CursorTransportObservation, CursorTransportPath, EventBus, EventKind,
    ProviderEvent,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
};

const TEXT_SENTINEL: &str = "SENTINEL-TEXT-7f3a";
const REASONING_SENTINEL: &str = "SENTINEL-REASONING-91cd";
const ARGUMENT_SENTINEL: &str = "SENTINEL-ARGUMENT-b52e";
const BLOB_SENTINEL: &str = "SENTINEL-BLOB-04aa";
const BEARER_SENTINEL: &str = "SENTINEL-BEARER-e8d1";

#[derive(Clone)]
enum Finish {
    /// Connect end frame, then the chunked body terminator.
    End,
    /// The connection ends without a Connect end frame.
    HangUp,
    /// The body stays open until the client goes away.
    Hold,
}
#[derive(Clone)]
struct Behavior {
    run_status: u16,
    frames: Vec<Vec<u8>>,
    finish: Finish,
    close_connections: bool,
}
impl Behavior {
    fn run(frames: Vec<Proto>) -> Self {
        Self {
            run_status: 200,
            frames: frames
                .into_iter()
                .map(|frame| wire::frame(&frame.0))
                .collect(),
            finish: Finish::End,
            close_connections: false,
        }
    }
    fn finish(mut self, finish: Finish) -> Self {
        self.finish = finish;
        self
    }
}
struct RunSeen {
    served_before_on_connection: usize,
}
struct ServerState {
    behavior: std::sync::Mutex<Behavior>,
    accepts: AtomicUsize,
    appends: AtomicUsize,
    runs: std::sync::Mutex<Vec<RunSeen>>,
    client_gone: Semaphore,
}
struct Fixture {
    url: String,
    state: Arc<ServerState>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Fixture {
    async fn start(behavior: Behavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(ServerState {
            behavior: std::sync::Mutex::new(behavior),
            accepts: AtomicUsize::new(0),
            appends: AtomicUsize::new(0),
            runs: std::sync::Mutex::new(Vec::new()),
            client_gone: Semaphore::new(0),
        });
        let shared = state.clone();
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                shared.accepts.fetch_add(1, Ordering::SeqCst);
                connections.spawn(serve(socket, shared.clone()));
            }
        });
        Self { url, state, task }
    }
    fn client(&self, bus: &Arc<EventBus>, access_token: String) -> CursorClient {
        let store = Arc::new(InMemoryCursorTokenStore::new());
        let mut bundle = token();
        bundle.access_token = access_token;
        store.save(&bundle).unwrap();
        CursorClient::new(
            CursorConfig {
                base_url: self.url.clone(),
                event_bus: Some(bus.clone()),
            },
            store,
        )
        .unwrap()
    }
    fn set_behavior(&self, behavior: Behavior) {
        *self.state.behavior.lock().unwrap() = behavior;
    }
}
pub(super) async fn read_request(socket: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    let offset = loop {
        if let Some(offset) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break offset + 4;
        }
        let read = socket.read(&mut buffer).await.ok()?;
        if read == 0 {
            return None;
        }
        bytes.extend_from_slice(&buffer[..read]);
    };
    let header = std::str::from_utf8(&bytes[..offset]).unwrap();
    let path = header.lines().next()?.split_whitespace().nth(1)?.to_owned();
    let size: usize = header
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap_or(0);
    while bytes.len() < offset + size {
        let read = socket.read(&mut buffer).await.ok()?;
        if read == 0 {
            return None;
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    Some((path, bytes[offset..offset + size].to_vec()))
}
pub(super) async fn send_chunk(socket: &mut TcpStream, bytes: &[u8]) {
    let mut chunk = format!("{:x}\r\n", bytes.len()).into_bytes();
    chunk.extend_from_slice(bytes);
    chunk.extend_from_slice(b"\r\n");
    socket.write_all(&chunk).await.unwrap();
}
async fn serve(mut socket: TcpStream, state: Arc<ServerState>) {
    let mut served = 0;
    while let Some((path, _body)) = read_request(&mut socket).await {
        let behavior = state.behavior.lock().unwrap().clone();
        let connection_header = if behavior.close_connections {
            "Connection: close\r\n"
        } else {
            ""
        };
        if path.ends_with("/BidiAppend") {
            state.appends.fetch_add(1, Ordering::SeqCst);
            socket
                .write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n{connection_header}\r\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
        } else if path.ends_with("/RunSSE") {
            state.runs.lock().unwrap().push(RunSeen {
                served_before_on_connection: served,
            });
            if behavior.run_status != 200 {
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {} Failed\r\nContent-Length: 0\r\n{connection_header}\r\n",
                            behavior.run_status
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            } else {
                socket
                    .write_all(
                        format!("HTTP/1.1 200 OK\r\nContent-Type: application/connect+proto\r\nTransfer-Encoding: chunked\r\n{connection_header}\r\n")
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
                for frame in &behavior.frames {
                    send_chunk(&mut socket, frame).await;
                }
                match behavior.finish {
                    Finish::End => {
                        send_chunk(&mut socket, &[2, 0, 0, 0, 2, b'{', b'}']).await;
                        socket.write_all(b"0\r\n\r\n").await.unwrap();
                    }
                    Finish::HangUp => return,
                    Finish::Hold => {
                        let mut buffer = [0; 64];
                        while socket.read(&mut buffer).await.is_ok_and(|read| read > 0) {}
                        state.client_gone.add_permits(1);
                        return;
                    }
                }
            }
        } else {
            // Model discovery is not under test: an unsupported catalog keeps the guessed route.
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n{connection_header}\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
        served += 1;
        if behavior.close_connections {
            return;
        }
    }
}

fn reasoning(text: &str) -> Proto {
    Proto::new().message(1, Proto::new().message(4, Proto::new().string(1, text)))
}
fn text(text: &str) -> Proto {
    Proto::new().message(1, Proto::new().message(1, Proto::new().string(1, text)))
}
fn checkpoint(used: u64) -> Proto {
    Proto::new().message(3, Proto::new().message(5, Proto::new().integer(1, used)))
}
fn blob_set(id: u64, data: &str) -> Proto {
    Proto::new().message(
        4,
        Proto::new().integer(1, id).message(
            3,
            Proto::new()
                .bytes(1, b"observed-blob")
                .bytes(2, data.as_bytes()),
        ),
    )
}
fn tool_call(argument: &str) -> Proto {
    let args = Proto::new()
        .string(1, "lookup")
        .string(3, "call_1")
        .string(5, "lookup")
        .message(
            2,
            Proto::new()
                .string(1, "query")
                .message(2, wire::encode_value(&json!(argument))),
        );
    Proto::new().message(
        2,
        Proto::new()
            .integer(1, 3)
            .string(15, "exec-3")
            .message(11, args),
    )
}
fn turn_ended() -> Proto {
    end()
}

fn request_of_run(run: usize) -> ChatRequest {
    let mut request = request();
    request.observation.as_mut().unwrap().run_id = format!("cursor-contract-{run}");
    request
}

struct Observed {
    completed: Vec<CursorTransportObservation>,
    failed: Vec<CursorTransportObservation>,
    json: Vec<String>,
    generations: Vec<Option<event_bus::GenerationObservation>>,
}
fn observed(receiver: &mut event_bus::EventReceiver) -> Observed {
    let mut observed = Observed {
        completed: Vec::new(),
        failed: Vec::new(),
        json: Vec::new(),
        generations: Vec::new(),
    };
    for event in receiver.drain_pending_snapshot() {
        let EventKind::Provider(provider) = event.kind else {
            continue;
        };
        observed
            .json
            .push(serde_json::to_string(&provider).unwrap());
        match provider {
            ProviderEvent::RequestCompleted {
                cursor_transport,
                generation,
                ..
            } => {
                observed.generations.push(generation);
                observed.completed.push(
                    cursor_transport.expect("a started Cursor attempt carries its transport"),
                );
            }
            ProviderEvent::RequestFailed {
                cursor_transport, ..
            } => observed
                .failed
                .push(cursor_transport.expect("a started Cursor attempt carries its transport")),
            _ => {}
        }
    }
    observed
}
fn bus() -> (Arc<EventBus>, event_bus::EventReceiver) {
    let bus = Arc::new(EventBus::new(256));
    let receiver = bus.subscribe();
    (bus, receiver)
}

// Given: a turn with reasoning, a blob request, text, a checkpoint (31) and turnEnded
// When: the attempt completes
// Then: RequestCompleted carries every measured field, counted against the server's own view
#[tokio::test]
async fn completed_attempt_reports_measured_transport_fields() {
    let fixture = Fixture::start(Behavior::run(vec![
        reasoning("thinking"),
        blob_set(20, "saved"),
        text("Hi"),
        checkpoint(31),
        turn_ended(),
    ]))
    .await;
    let (bus, mut receiver) = bus();
    let client = fixture.client(&bus, token().access_token);

    let response = client
        .send(&ProviderAuth::new(""), &request())
        .await
        .unwrap();

    assert_eq!(response.usage.context_tokens, Some(31));
    let observed = observed(&mut receiver);
    assert!(observed.failed.is_empty());
    let [run] = observed.completed.as_slice() else {
        panic!("exactly one terminal event");
    };
    assert_eq!(run.transport_path, CursorTransportPath::RunSse);
    assert_eq!(run.http_version, Some(CursorHttpVersion::Http11));
    assert_eq!(run.context_tokens, Some(31));
    let first_body = run.first_body_byte_ms.expect("body arrived");
    let first_reasoning = run.first_reasoning_ms.expect("reasoning arrived");
    assert!(first_body <= first_reasoning, "a chunk precedes its parse");
    // The generation observation of the same attempt starts at or after the reasoning delta's
    // own timestamp: the transport records the reasoning first, then the observer notes the
    // generation delta against its own clock, so `first_ms >= first_reasoning_ms` holds. Whether
    // the span is usable depends on the wall-clock gap between chunks, which this real-socket
    // test does not control.
    let generation = observed.generations[0].expect("the reasoning and text were observed");
    assert!(generation.first_ms >= first_reasoning);
    // The opening append plus the reply to the blob request.
    assert_eq!(fixture.state.appends.load(Ordering::SeqCst), 2);
    assert_eq!(run.append_count, 2);
    let max = run.append_rtt_max_ms.expect("appends completed");
    assert!(max <= run.append_rtt_total_ms);
    let runs = fixture.state.runs.lock().unwrap();
    assert_eq!(
        run.connection_reused,
        Some(runs[0].served_before_on_connection > 0),
        "the client's verdict equals whether the server had already served that connection"
    );
}

// Given: a tool-only turn without reasoning or a checkpoint
// When: the attempt completes
// Then: reasoning and occupancy stay unknown instead of reading 0
#[tokio::test]
async fn tool_only_turn_without_reasoning_or_checkpoint_leaves_them_unknown() {
    let fixture = Fixture::start(Behavior::run(vec![tool_call("needle"), turn_ended()])).await;
    let (bus, mut receiver) = bus();
    let client = fixture.client(&bus, token().access_token);

    let response = client
        .send(&ProviderAuth::new(""), &request())
        .await
        .unwrap();

    assert_eq!(response.finish_reason, FinishReason::ToolUse);
    let observed = observed(&mut receiver);
    let [run] = observed.completed.as_slice() else {
        panic!("exactly one terminal event");
    };
    assert!(run.first_body_byte_ms.is_some());
    assert_eq!(run.first_reasoning_ms, None);
    assert_eq!(run.context_tokens, None);
    // The opening append and the tool handoff reply.
    assert_eq!(run.append_count, 2);
    // The tool name is a generation output, so an observation exists.
    observed.generations[0].expect("the tool start was observed");
}

// Given: a server that keeps connections alive, and one that closes them after each response
// When: several attempts run in sequence
// Then: every attempt's verdict equals the server's view of whether its connection had served before
#[tokio::test]
async fn connection_reuse_follows_the_servers_view_of_each_connection() {
    let fixture = Fixture::start(Behavior::run(vec![text("Hi"), turn_ended()])).await;
    let (bus, mut receiver) = bus();
    let client = fixture.client(&bus, token().access_token);
    for run in 0..3 {
        client
            .send(&ProviderAuth::new(""), &request_of_run(run))
            .await
            .unwrap();
    }
    let mut behavior = Behavior::run(vec![text("Hi"), turn_ended()]);
    behavior.close_connections = true;
    fixture.set_behavior(behavior);
    let accepted_before_close = fixture.state.accepts.load(Ordering::SeqCst);
    for run in 3..5 {
        client
            .send(&ProviderAuth::new(""), &request_of_run(run))
            .await
            .unwrap();
    }

    let observed = observed(&mut receiver);
    let runs = fixture.state.runs.lock().unwrap();
    assert_eq!(observed.completed.len(), 5);
    assert_eq!(runs.len(), 5);
    for (attempt, seen) in observed.completed.iter().zip(runs.iter()) {
        assert_eq!(
            attempt.connection_reused,
            Some(seen.served_before_on_connection > 0)
        );
    }
    // Connections that announced `close` cannot be reused afterwards: the last run opens a new one.
    assert!(fixture.state.accepts.load(Ordering::SeqCst) > accepted_before_close);
    assert_eq!(
        runs.iter()
            .filter(|seen| seen.served_before_on_connection > 0)
            .count(),
        observed
            .completed
            .iter()
            .filter(|attempt| attempt.connection_reused == Some(true))
            .count(),
    );
    let truth: Vec<bool> = runs
        .iter()
        .map(|seen| seen.served_before_on_connection > 0)
        .collect();
    assert!(
        truth.contains(&true) && truth.contains(&false),
        "the scenario must exercise both a reused and a new connection: {truth:?}"
    );
    assert_eq!(observed.completed[4].connection_reused, Some(false));
}

// Given: RunSSE rejected before any body
// When: the attempt fails
// Then: RequestFailed carries what was measured so far and nothing it did not observe
#[tokio::test]
async fn failure_before_the_body_reports_only_what_was_observed() {
    let mut behavior = Behavior::run(Vec::new());
    behavior.run_status = 500;
    let fixture = Fixture::start(behavior).await;
    let (bus, mut receiver) = bus();
    let client = fixture.client(&bus, token().access_token);

    let error = client
        .send(&ProviderAuth::new(""), &request())
        .await
        .unwrap_err();

    assert!(matches!(error, ProviderError::Http { status: 500, .. }));
    let observed = observed(&mut receiver);
    assert!(observed.completed.is_empty());
    let [run] = observed.failed.as_slice() else {
        panic!("exactly one terminal event");
    };
    assert_eq!(run.http_version, Some(CursorHttpVersion::Http11));
    assert_eq!(run.first_body_byte_ms, None);
    assert_eq!(run.first_reasoning_ms, None);
    assert_eq!(run.context_tokens, None);
    // A RunSSE rejection can win the race with the opening writer.
    assert!(run.append_count <= 1);
}

// Given: a stream that ends after reasoning and a checkpoint, without turnEnded
// When: the attempt fails mid-stream
// Then: the partial reasoning timing and the occupancy survive on RequestFailed
#[tokio::test]
async fn mid_stream_failure_keeps_the_partial_observation() {
    let fixture = Fixture::start(
        Behavior::run(vec![reasoning("thinking"), checkpoint(31)]).finish(Finish::HangUp),
    )
    .await;
    let (bus, mut receiver) = bus();
    let client = fixture.client(&bus, token().access_token);

    client
        .send(&ProviderAuth::new(""), &request())
        .await
        .unwrap_err();

    let observed = observed(&mut receiver);
    assert!(observed.completed.is_empty());
    let [run] = observed.failed.as_slice() else {
        panic!("exactly one terminal event");
    };
    assert!(run.first_body_byte_ms.is_some());
    assert!(run.first_reasoning_ms.is_some());
    assert_eq!(run.context_tokens, Some(31));
    assert_eq!(run.http_version, Some(CursorHttpVersion::Http11));
}

// Given: a consumer that stops after the first text delta while the body stays open
// When: the stream is dropped
// Then: one failed terminal event carries the partial observation and nothing completes
#[tokio::test]
async fn dropped_stream_reports_a_single_failed_terminal_with_partial_observation() {
    let fixture = Fixture::start(
        Behavior::run(vec![reasoning("thinking"), text("partial")]).finish(Finish::Hold),
    )
    .await;
    let (bus, mut receiver) = bus();
    let client = fixture.client(&bus, token().access_token);
    let mut stream = client
        .stream(&ProviderAuth::new(""), &request())
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        if matches!(event.unwrap(), StreamEvent::TextDelta { .. }) {
            break;
        }
    }

    drop(stream);
    // The server sees the connection go away before the events are read back.
    fixture.state.client_gone.acquire().await.unwrap().forget();

    let observed = observed(&mut receiver);
    assert!(observed.completed.is_empty());
    let [run] = observed.failed.as_slice() else {
        panic!("exactly one terminal event");
    };
    assert!(run.first_body_byte_ms.is_some());
    assert!(run.first_reasoning_ms.is_some());
}

// Given: sentinels in the text, reasoning, tool argument, blob data and bearer token
// When: a completed and a failed attempt are observed
// Then: no published provider event carries any sentinel, and the observation is JSON of numbers only
#[tokio::test]
async fn observation_never_carries_content_or_credentials() {
    let frames = vec![
        reasoning(REASONING_SENTINEL),
        blob_set(20, BLOB_SENTINEL),
        tool_call(ARGUMENT_SENTINEL),
        text(TEXT_SENTINEL),
        checkpoint(31),
    ];
    let mut completed_frames = frames.clone();
    completed_frames.push(turn_ended());
    let fixture = Fixture::start(Behavior::run(completed_frames)).await;
    let (bus, mut receiver) = bus();
    let access_token = format!("{}{BEARER_SENTINEL}", token().access_token);
    let client = fixture.client(&bus, access_token.clone());
    client
        .send(&ProviderAuth::new(""), &request())
        .await
        .unwrap();
    fixture.set_behavior(Behavior::run(frames).finish(Finish::HangUp));
    let mut second = request();
    second.observation.as_mut().unwrap().run_id = "cursor-contract-failed".into();
    second.messages[1].content = vec![ContentBlock::Text {
        text: "A different conversation".into(),
    }];
    client
        .send(&ProviderAuth::new(""), &second)
        .await
        .unwrap_err();

    let observed = observed(&mut receiver);
    assert_eq!(observed.completed.len(), 1);
    assert_eq!(observed.failed.len(), 1);
    assert!(observed.json.len() >= 4);
    for json in &observed.json {
        for sentinel in [
            TEXT_SENTINEL,
            REASONING_SENTINEL,
            ARGUMENT_SENTINEL,
            BLOB_SENTINEL,
            BEARER_SENTINEL,
            access_token.as_str(),
        ] {
            assert!(!json.contains(sentinel), "{sentinel} leaked into {json}");
        }
    }
    for observation in observed.completed.iter().chain(&observed.failed) {
        let value = serde_json::to_value(observation).unwrap();
        assert_eq!(value["run_sse_reason"], "plain_http");
        for (key, field) in value.as_object().unwrap() {
            let closed_label = matches!(
                key.as_str(),
                "http_version" | "transport_path" | "run_sse_reason"
            );
            assert!(
                field.is_null()
                    || field.is_number()
                    || field.is_boolean()
                    || (closed_label && field.is_string()),
                "{key} must be a number, a boolean or a closed label: {field}"
            );
        }
    }
}
