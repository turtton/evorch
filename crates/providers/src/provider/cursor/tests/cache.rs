//! Event-driven Connect fixture. Cache hits derive from the actual received
//! prompt blobs and action, independently of production request construction.
use super::*;
use std::collections::HashMap;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::{Mutex, mpsc},
};

type Mailbox = (mpsc::Sender<Vec<u8>>, Option<mpsc::Receiver<Vec<u8>>>);
type ObservedInput = (Vec<u8>, Vec<Vec<u8>>, u64);
type NativeTurn = (Vec<u8>, Vec<Vec<u8>>);
type NativeInput = (Vec<NativeTurn>, Option<Vec<u8>>);
#[derive(Default)]
struct ServerState {
    native: Mutex<Vec<NativeInput>>,
    mailboxes: Mutex<HashMap<String, Mailbox>>,
    cache: Mutex<HashMap<Vec<u8>, Vec<Vec<u8>>>>,
    inputs: Mutex<Vec<ObservedInput>>,
    refused_opening: Mutex<Option<Vec<u8>>>,
    wire_requests: Mutex<Vec<WireRequest>>,
    /// Set once the client process is replaced: its in-memory server checkpoint is gone.
    restarted: std::sync::atomic::AtomicBool,
}
/// What the server saw of one Run opening, recorded independently of the client.
struct WireRequest {
    conversation: String,
    tools: Vec<(String, String, Value)>,
    checkpoint_tokens: Option<u64>,
}
impl ServerState {
    async fn sender(&self, id: &str) -> mpsc::Sender<Vec<u8>> {
        self.mailboxes
            .lock()
            .await
            .entry(id.into())
            .or_insert_with(|| {
                let (tx, rx) = mpsc::channel(32);
                (tx, Some(rx))
            })
            .0
            .clone()
    }
    async fn receiver(&self, id: &str) -> mpsc::Receiver<Vec<u8>> {
        self.sender(id).await;
        self.mailboxes
            .lock()
            .await
            .get_mut(id)
            .unwrap()
            .1
            .take()
            .unwrap()
    }
}
struct Harness {
    url: String,
    state: Arc<ServerState>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Harness {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Harness {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(ServerState::default());
        let shared = state.clone();
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    incoming=listener.accept() => { let (socket,_)=incoming.unwrap(); let shared=shared.clone(); connections.spawn(async move { handle(socket,shared).await; }); },
                    joined=connections.join_next(), if !connections.is_empty() => { joined.unwrap().unwrap(); }
                }
            }
        });
        Self { url, state, task }
    }
}
pub(super) async fn read_request(
    socket: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Option<(String, Vec<u8>)> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    let offset = loop {
        if let Some(offset) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
            break offset + 4;
        }
        let n = match socket.read(&mut buffer).await {
            Ok(0) if bytes.is_empty() => return None,
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof && bytes.is_empty() => {
                return None;
            }
            result => result.unwrap(),
        };
        assert_ne!(n, 0);
        bytes.extend_from_slice(&buffer[..n]);
        assert!(bytes.len() < 1024 * 1024);
    };
    let header = std::str::from_utf8(&bytes[..offset]).unwrap();
    let path = header
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_owned();
    let size: usize = header
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap_or(0);
    while bytes.len() < offset + size {
        let n = socket.read(&mut buffer).await.unwrap();
        assert_ne!(n, 0);
        bytes.extend_from_slice(&buffer[..n]);
    }
    Some((path, bytes[offset..offset + size].to_vec()))
}
pub(super) async fn send_frame(socket: &mut (impl tokio::io::AsyncWrite + Unpin), message: Proto) {
    let bytes = wire::frame(&message.0);
    send_chunk(socket, &bytes).await;
}
pub(super) async fn send_chunk(socket: &mut (impl tokio::io::AsyncWrite + Unpin), bytes: &[u8]) {
    socket
        .write_all(format!("{:x}\r\n", bytes.len()).as_bytes())
        .await
        .unwrap();
    socket.write_all(bytes).await.unwrap();
    socket.write_all(b"\r\n").await.unwrap();
}
async fn handle(
    mut socket: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send,
    state: Arc<ServerState>,
) {
    let Some((path, body)) = read_request(&mut socket).await else {
        return;
    };
    if path.ends_with("/GetUsableModels") || path.ends_with("/AvailableModels") {
        socket
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        return;
    }
    if path.ends_with("/BidiAppend") {
        let id = wire::string(child(&body, 2), 1).unwrap();
        let data = child(&body, 4).to_vec();
        state.sender(&id).await.send(data).await.unwrap();
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        return;
    }
    assert!(path.ends_with("/RunSSE"));
    let id = wire::string(&body[5..], 1).unwrap();
    let rx = state.receiver(&id).await;
    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/connect+proto\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut io = H1Exchange {
        socket: &mut socket,
        rx,
    };
    let initial = io.recv().await;
    if let Some(rejected) = state.refused_opening.lock().await.take() {
        assert_eq!(
            initial, rejected,
            "fallback sends the original opening protobuf bytes"
        );
    }
    serve(&initial, &mut io, &state).await;
    send_chunk(&mut socket, super::tls::CONNECT_END).await;
    socket.write_all(b"0\r\n\r\n").await.unwrap();
    let _ = socket.shutdown().await;
}

trait TurnExchange {
    fn send(&mut self, message: Proto) -> impl Future<Output = ()> + Send;
    fn recv(&mut self) -> impl Future<Output = Vec<u8>> + Send;
}

struct H1Exchange<'a, S> {
    socket: &'a mut S,
    rx: mpsc::Receiver<Vec<u8>>,
}

impl<S: tokio::io::AsyncWrite + Unpin + Send> TurnExchange for H1Exchange<'_, S> {
    async fn send(&mut self, message: Proto) {
        send_frame(self.socket, message).await;
    }

    async fn recv(&mut self) -> Vec<u8> {
        loop {
            let message = self.rx.recv().await.unwrap();
            if wire::nested(&message, 7).unwrap().is_none() {
                return message;
            }
        }
    }
}

impl TurnExchange for super::tls::Exchange {
    async fn send(&mut self, message: Proto) {
        super::tls::send_data(&mut self.send, &wire::frame(&message.0)).await;
    }

    async fn recv(&mut self) -> Vec<u8> {
        self.recv.next().await.unwrap()
    }
}

async fn serve(initial: &[u8], io: &mut impl TurnExchange, state: &ServerState) {
    let run = child(initial, 1);
    let conversation = wire::string(run, 5).unwrap();
    assert!(!conversation.is_empty());
    let model = child(run, 9);
    assert_eq!(wire::string(model, 1).unwrap(), "gpt-5");
    let parameter = child(model, 3);
    assert_eq!(wire::string(parameter, 1).unwrap(), "reasoning");
    assert_eq!(wire::string(parameter, 2).unwrap(), "medium");
    let mut identity = conversation.as_bytes().to_vec();
    identity.extend_from_slice(child(run, 3));
    identity.extend_from_slice(child(run, 9));
    io.send(Proto::new().message(2, Proto::new().integer(1, 1).message(10, Proto::new())))
        .await;
    let context = io.recv().await;
    let context = child(child(&context, 2), 10);
    identity.extend_from_slice(context);
    let rules = child(child(context, 1), 1);
    assert_eq!(
        wire::string(child(rules, 2), 2).unwrap(),
        "System instructions"
    );
    let tools: Vec<_> = wire::fields(rules)
        .unwrap()
        .into_iter()
        .filter(|field| field.number == 7)
        .map(|field| {
            let name = wire::string(field.data, 1).unwrap();
            let description = wire::string(field.data, 2).unwrap();
            let schema =
                serde_json::from_str::<Value>(&wire::string(field.data, 6).unwrap()).unwrap();
            (name, description, schema)
        })
        .collect();
    assert_eq!(
        tools
            .iter()
            .map(|(name, _, schema)| (name.as_str(), schema.clone()))
            .collect::<Vec<_>>(),
        [
            (
                "lookup",
                json!({"type":"object", "properties":{"query":{"type":"string"}}, "required":["query"]})
            ),
            ("second_tool", json!({"type":"object","properties":{}})),
        ]
    );
    let checkpoint_tokens = wire::nested(child(run, 1), 5)
        .unwrap()
        .and_then(|tokens| wire::integer(tokens, 1).unwrap());
    state.wire_requests.lock().await.push(WireRequest {
        conversation: conversation.clone(),
        tools,
        checkpoint_tokens,
    });
    let root_ids: Vec<_> = wire::fields(child(run, 1))
        .unwrap()
        .into_iter()
        .filter(|f| f.number == 1)
        .map(|f| f.data.to_vec())
        .collect();
    let mut input = Vec::new();
    for (index, blob_id) in root_ids.iter().enumerate() {
        io.send(
            Proto::new().message(
                4,
                Proto::new()
                    .integer(1, index as u64 + 100)
                    .message(2, Proto::new().bytes(1, blob_id)),
            ),
        )
        .await;
        let blob = io.recv().await;
        input.push(child(child(child(&blob, 3), 2), 1).to_vec());
    }
    let mut native = Vec::new();
    for field in wire::fields(child(run, 1))
        .unwrap()
        .into_iter()
        .filter(|f| f.number == 8)
    {
        let turn = fetch_blob(io, field.data).await;
        let turn = child(&turn, 1);
        let user = fetch_blob(io, child(turn, 1)).await;
        let mut steps = Vec::new();
        for step in wire::fields(turn)
            .unwrap()
            .into_iter()
            .filter(|f| f.number == 2)
        {
            steps.push(fetch_blob(io, step.data).await);
        }
        native.push((user, steps));
    }
    let active = wire::nested(child(run, 2), 1)
        .unwrap()
        .map(|a| child(a, 1).to_vec());
    state.native.lock().await.push((native, active));
    if let Some(user) = wire::nested(child(run, 2), 1).unwrap() {
        let user = child(user, 1);
        let text = wire::string(user, 1).unwrap();
        let mut content = vec![json!({"type":"text","text":text})];
        if let Some(images) = wire::nested(user, 3).unwrap() {
            for image in wire::fields(images)
                .unwrap()
                .into_iter()
                .filter(|f| f.number == 1)
            {
                let mime = wire::string(image.data, 7).unwrap();
                let data = base64::engine::general_purpose::STANDARD.encode(child(image.data, 8));
                content.push(json!({"type":"image", "mediaType":mime, "image":format!("data:{mime};base64,{data}")}));
            }
        }
        input.push(serde_json::to_vec(&json!({"role":"user","content":content})).unwrap());
    }
    let cached = {
        let mut cache = state.cache.lock().await;
        let previous = cache.get(&identity);
        let reused = previous.map_or(0, |previous| {
            previous
                .iter()
                .zip(&input)
                .take_while(|(a, b)| a == b)
                .map(|(value, _)| value.len() as u64)
                .sum::<u64>()
        });
        cache.insert(identity.clone(), input.clone());
        reused
    };
    let round = {
        let mut inputs = state.inputs.lock().await;
        let round = inputs.len();
        inputs.push((identity, input.clone(), cached));
        round
    };
    if round != 0 && !state.restarted.load(std::sync::atomic::Ordering::SeqCst) {
        assert_eq!(checkpoint_tokens, Some(31));
    }
    if round == 0 {
        let args = Proto::new()
            .string(1, "lookup")
            .string(3, "cache_call")
            .string(5, "lookup")
            .message(
                2,
                Proto::new()
                    .string(1, "query")
                    .message(2, wire::encode_value(&json!("cache"))),
            );
        io.send(Proto::new().message(2, Proto::new().integer(1, 2).message(11, args)))
            .await;
        let handoff = io.recv().await;
        assert!(wire::nested(child(&handoff, 2), 11).unwrap().is_some());
    } else {
        io.send(Proto::new().message(
            1,
            Proto::new().message(1, Proto::new().string(1, "Complete")),
        ))
        .await;
    }
    // Server checkpoints intentionally use placeholders. Canonical history must
    // still reconstruct the next request's immutable prompt prefix.
    io.send(
        Proto::new().message(
            3,
            Proto::new()
                .bytes(1, b"server-placeholder")
                .string(4, "old tool call")
                .message(5, Proto::new().integer(1, 31)),
        ),
    )
    .await;
    let used = input.iter().map(|v| v.len() as u64).sum();
    io.send(
        Proto::new().message(
            1,
            Proto::new().message(
                14,
                Proto::new()
                    .integer(1, used)
                    .integer(2, 4)
                    .integer(3, cached),
            ),
        ),
    )
    .await;
}

async fn fetch_blob(io: &mut impl TurnExchange, id: &[u8]) -> Vec<u8> {
    io.send(
        Proto::new().message(
            4,
            Proto::new()
                .integer(1, 900)
                .message(2, Proto::new().bytes(1, id)),
        ),
    )
    .await;
    let blob = io.recv().await;
    child(child(child(&blob, 3), 2), 1).to_vec()
}

#[tokio::test]
async fn cursor_cache_prefix_survives_tool_handoff_and_later_user_turn() {
    assert_cursor_cache_prefix(false, false).await;
    assert_cursor_cache_prefix(true, false).await;
}

#[tokio::test]
async fn ac12_cursor_preview_survives_native_handoff_and_cache_prefix() {
    assert_cursor_cache_prefix(false, true).await;
    assert_cursor_cache_prefix(true, true).await;
}

#[tokio::test]
async fn cursor_cache_prefix_survives_h2_tool_handoff_and_h1_fallback() {
    use super::tls::{CONNECT_END, Close, LoopbackTls, RequestFrames, send_data};
    let state = Arc::new(ServerState::default());
    let h1 = state.clone();
    let h2 = state.clone();
    let harness = LoopbackTls::start(
        false,
        false,
        move |socket| handle(socket, h1.clone()),
        move |mut incoming| {
            let state = h2.clone();
            async move {
                if !state.inputs.lock().await.is_empty() {
                    let mut reader = RequestFrames::new(incoming.request.into_body());
                    *state.refused_opening.lock().await = Some(reader.next().await.unwrap());
                    incoming
                        .respond
                        .send_response(
                            http::Response::builder().status(405).body(()).unwrap(),
                            true,
                        )
                        .unwrap();
                    return Close::Flush;
                }
                let mut io = incoming.split();
                let initial = io.recv().await;
                serve(&initial, &mut io, &state).await;
                send_data(&mut io.send, CONNECT_END).await;
                assert!(io.recv.next().await.is_none());
                io.send.send_data(bytes::Bytes::new(), true).unwrap();
                Close::Flush
            }
        },
    )
    .await;
    exercise_prefix(&harness.client(None, None), &state, true).await;
    assert_eq!(harness.counts(), (2, 2));
    assert!(state.refused_opening.lock().await.is_none());
}

async fn assert_cursor_cache_prefix(api_key: bool, image: bool) {
    let harness = Harness::start().await;
    let store = Arc::new(InMemoryCursorTokenStore::new());
    let mut bundle = token();
    if api_key {
        let server = MockServer::start().await;
        Mock::given(path("/exchange"))
            .and(header("authorization", "Bearer cursor-key-secret"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"accessToken":bundle.access_token})),
            )
            .expect(1)
            .mount(&server)
            .await;
        bundle = oauth(&server)
            .exchange_api_key("cursor-key-secret")
            .await
            .unwrap();
    }
    store.save(&bundle).unwrap();
    let client = CursorClient::new(
        CursorConfig {
            base_url: harness.url.clone(),
            event_bus: None,
        },
        store,
    )
    .unwrap();
    exercise_prefix(&client, &harness.state, image).await;
}

async fn exercise_prefix(client: &CursorClient, state: &ServerState, image: bool) {
    let mut request = request();
    request.model = "gpt-5".into();
    request.reasoning_effort = Some("medium".into());
    request.tools.push(ToolSpec {
        name: "second_tool".into(),
        input_schema: json!({"type":"object","properties":{}}),
        ..request.tools[0].clone()
    });
    if image {
        request.messages[1].content.push(ContentBlock::Image {
            media_type: "image/jpeg".into(),
            data: base64::engine::general_purpose::STANDARD.encode(b"existing-user-image"),
        });
    }
    let mut first = client.send(&ProviderAuth::new(""), &request).await.unwrap();
    assert_eq!(first.finish_reason, FinishReason::ToolUse);
    assert_eq!(first.usage.cache_read_tokens, 0);
    if image {
        first.message.content.push(ContentBlock::ToolUse {
            id: "cache_call_2".into(),
            name: "lookup".into(),
            input: json!({"query":"second"}),
        });
    }
    request.messages.push(first.message);
    request.messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_call_id: "cache_call".into(),
            content: std::iter::once(ToolResultContent::Text {
                text: "cache result".into(),
            })
            .chain(image.then(|| ToolResultContent::Image {
                media_type: "image/png".into(),
                data: base64::engine::general_purpose::STANDARD.encode(b"preview-bytes"),
                source: Some("material.png".into()),
            }))
            .collect(),
            is_error: false,
        }],
    });
    if image {
        request
            .messages
            .last_mut()
            .unwrap()
            .content
            .push(ContentBlock::ToolResult {
                tool_call_id: "cache_call_2".into(),
                content: vec![ToolResultContent::Text {
                    text: "second result".into(),
                }],
                is_error: false,
            });
    }
    let second = client.send(&ProviderAuth::new(""), &request).await.unwrap();
    assert!(second.usage.cache_read_tokens > 0);
    request.messages.push(second.message);
    request.messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: "Continue with the prior answer".into(),
        }],
    });
    let third = client.send(&ProviderAuth::new(""), &request).await.unwrap();
    assert!(third.usage.cache_read_tokens > second.usage.cache_read_tokens);
    if image {
        request.messages.push(third.message.clone());
        request.messages.push(Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "Fourth turn".into(),
            }],
        });
        client.send(&ProviderAuth::new(""), &request).await.unwrap();
        let native = state.native.lock().await;
        assert_eq!(native.len(), 4);
        assert_eq!(
            native[0].1.as_ref().unwrap(),
            &native[1].0[0].0,
            "active user bytes and ID survive becoming history"
        );
        assert_eq!(native[1].0[0].0, native[2].0[0].0);
        let original_image = child(child(&native[1].0[0].0, 3), 1);
        assert_eq!(wire::string(original_image, 7).unwrap(), "image/jpeg");
        assert_eq!(child(original_image, 8), b"existing-user-image");
        let steps = &native[1].0[0].1;
        assert_eq!(steps.len(), 2);
        for (step, id) in steps.iter().zip(["cache_call", "cache_call_2"]) {
            let call = child(child(step, 2), 15);
            assert_eq!(wire::string(child(call, 1), 3).unwrap(), id);
            assert!(
                wire::nested(call, 2).unwrap().is_some(),
                "tool results precede image turn"
            );
        }
        let preview = &native[1].0[1].0;
        let preview_image = child(child(preview, 3), 1);
        assert_eq!(wire::string(preview_image, 7).unwrap(), "image/png");
        assert_eq!(child(preview_image, 8), b"preview-bytes");
        assert_eq!(
            preview, &native[2].0[1].0,
            "native preview and ID remain stable"
        );
        assert_eq!(
            native[2].1.as_ref().unwrap(),
            &native[3].0[2].0,
            "later user message ID is stable after expanded image turns"
        );
    }
    let inputs = state.inputs.lock().await;
    assert_eq!(inputs.len(), if image { 4 } else { 3 });
    for pair in inputs.windows(2) {
        assert_eq!(
            pair[0].0, pair[1].0,
            "conversation/model/tool schema/rules affinity remains stable"
        );
        assert!(
            pair[1].1.starts_with(&pair[0].1),
            "actual wire prompt blobs preserve sent prefix"
        );
        assert_eq!(
            pair[1].2,
            pair[0].1.iter().map(|v| v.len() as u64).sum::<u64>()
        );
    }
    let second: Vec<Value> = inputs[1]
        .1
        .iter()
        .map(|bytes| serde_json::from_slice(bytes).unwrap())
        .collect();
    assert_eq!(second[2]["content"][0]["toolCallId"], "cache_call");
    if image {
        assert!(
            second[3]["content"][0]["result"]
                .as_str()
                .unwrap()
                .contains("material.png")
        );
        assert_eq!(second[4]["content"][0]["toolCallId"], "cache_call_2");
        assert_eq!(second[5]["role"], "user");
        assert_eq!(second[5]["content"][0]["type"], "image");
        assert_eq!(
            second[5]["content"][0]["image"],
            format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(b"preview-bytes")
            )
        );
    } else {
        assert_eq!(second[3]["content"][0]["result"], "cache result");
    }
}

fn lookup_catalog(second_description: &str) -> Vec<ToolSpec> {
    let lookup = request().tools.remove(0);
    vec![
        lookup.clone(),
        ToolSpec {
            name: "second_tool".into(),
            description: second_description.into(),
            input_schema: json!({"type":"object","properties":{}}),
            ..lookup
        },
    ]
}

fn new_client(harness: &Harness) -> CursorClient {
    let store = Arc::new(InMemoryCursorTokenStore::new());
    store.save(&token()).unwrap();
    CursorClient::new(
        CursorConfig {
            base_url: harness.url.clone(),
            event_bus: None,
        },
        store,
    )
    .unwrap()
}

fn text_turn(text: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

/// Plays the opening tool round trip (requests 1 and 2) and leaves `request` ready for turn 3.
async fn play_tool_round_trip(client: &CursorClient, request: &mut ChatRequest) {
    let auth = ProviderAuth::new("");
    let first = client.send(&auth, request).await.unwrap();
    assert_eq!(first.finish_reason, FinishReason::ToolUse);
    request.messages.push(first.message);
    request.messages.push(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_call_id: "cache_call".into(),
            content: vec![ToolResultContent::Text {
                text: "cache result".into(),
            }],
            is_error: false,
        }],
    });
    let second = client.send(&auth, request).await.unwrap();
    request.messages.push(second.message);
    request
        .messages
        .push(text_turn("Continue with the prior answer"));
}

fn total_len(input: &[Vec<u8>]) -> u64 {
    input.iter().map(|blob| blob.len() as u64).sum()
}

fn cache_request() -> ChatRequest {
    let mut request = request();
    request.model = "gpt-5".into();
    request.reasoning_effort = Some("medium".into());
    request.tools = lookup_catalog("Second tool");
    request
}

#[tokio::test]
async fn cursor_catalog_change_keeps_history_results_affinity_and_next_turn_prefix() {
    let harness = Harness::start().await;
    let client = new_client(&harness);
    let auth = ProviderAuth::new("");
    let mut request = cache_request();
    play_tool_round_trip(&client, &mut request).await;
    // Boundary: only the second tool's description changes; order is unchanged.
    request.tools = lookup_catalog("Second tool, revised");
    let boundary = client.send(&auth, &request).await.unwrap();
    request.messages.push(boundary.message);
    request.messages.push(text_turn("Fourth turn"));
    client.send(&auth, &request).await.unwrap();

    let wire_requests = harness.state.wire_requests.lock().await;
    assert_eq!(wire_requests.len(), 4);
    let conversations: Vec<_> = wire_requests
        .iter()
        .map(|wire| wire.conversation.as_str())
        .collect();
    assert!(
        conversations.iter().all(|id| *id == conversations[0]),
        "logical run affinity unchanged across the catalog change: {conversations:?}"
    );
    // The catalog on the wire changes only in the revised tool; its order is kept.
    let descriptions: Vec<Vec<&str>> = wire_requests
        .iter()
        .map(|wire| wire.tools.iter().map(|tool| tool.1.as_str()).collect())
        .collect();
    assert_eq!(descriptions[1], ["Lookup data", "Second tool"]);
    assert_eq!(descriptions[2], descriptions[3]);
    assert_eq!(descriptions[2][1], "Second tool, revised");
    assert_eq!(descriptions[2][0], descriptions[1][0]);
    let inputs = harness.state.inputs.lock().await;
    assert!(
        inputs[2].1.starts_with(&inputs[1].1),
        "history and ToolResults kept"
    );
    assert!(inputs[3].1.starts_with(&inputs[2].1));
    // The next normal turn reuses the full input of the boundary request.
    assert_eq!(inputs[3].2, total_len(&inputs[2].1));
}

#[tokio::test]
async fn cursor_restart_keeps_affinity_history_and_next_turn_prefix() {
    let harness = Harness::start().await;
    let mut request = cache_request();
    play_tool_round_trip(&new_client(&harness), &mut request).await;
    // The process restarts: new client, empty in-memory conversations and checkpoint.
    harness
        .state
        .restarted
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let restarted = new_client(&harness);
    let auth = ProviderAuth::new("");
    let resumed = restarted.send(&auth, &request).await.unwrap();
    request.messages.push(resumed.message);
    request.messages.push(text_turn("Fourth turn"));
    restarted.send(&auth, &request).await.unwrap();

    let wire_requests = harness.state.wire_requests.lock().await;
    assert_eq!(wire_requests.len(), 4);
    let conversations: Vec<_> = wire_requests
        .iter()
        .map(|wire| wire.conversation.as_str())
        .collect();
    assert!(
        conversations.iter().all(|id| *id == conversations[0]),
        "logical run affinity unchanged across the restart: {conversations:?}"
    );
    assert_eq!(wire_requests[2].checkpoint_tokens, None);
    let inputs = harness.state.inputs.lock().await;
    assert!(inputs[2].1.starts_with(&inputs[1].1), "history replayed");
    // Both the first request after the restart and the next normal turn hit the prefix.
    assert_eq!(inputs[2].2, total_len(&inputs[1].1));
    assert_eq!(inputs[3].2, total_len(&inputs[2].1));
}

#[tokio::test]
async fn cursor_restart_with_a_changed_catalog_resumes_the_same_conversation() {
    let harness = Harness::start().await;
    let mut request = cache_request();
    // The old process sent a tool result under the old catalog.
    play_tool_round_trip(&new_client(&harness), &mut request).await;
    // The process restarts with an empty checkpoint and a revised catalog.
    harness
        .state
        .restarted
        .store(true, std::sync::atomic::Ordering::SeqCst);
    request.tools = lookup_catalog("Second tool, revised");
    let restarted = new_client(&harness);
    let auth = ProviderAuth::new("");
    let resumed = restarted.send(&auth, &request).await.unwrap();
    request.messages.push(resumed.message);
    request.messages.push(text_turn("Fourth turn"));
    restarted.send(&auth, &request).await.unwrap();

    let wire_requests = harness.state.wire_requests.lock().await;
    assert_eq!(wire_requests.len(), 4);
    let conversations: Vec<_> = wire_requests
        .iter()
        .map(|wire| wire.conversation.as_str())
        .collect();
    assert!(
        conversations.iter().all(|id| *id == conversations[0]),
        "same conversation across restart and catalog change: {conversations:?}"
    );
    assert_eq!(wire_requests[2].checkpoint_tokens, None);
    // Only the second tool's description changes at the resume; order and schemas are kept.
    let catalogs: Vec<_> = wire_requests.iter().map(|wire| &wire.tools).collect();
    assert_eq!(catalogs[2], catalogs[3]);
    assert_ne!(catalogs[1], catalogs[2]);
    assert_eq!(catalogs[1][0], catalogs[2][0]);
    assert_eq!(catalogs[1][1].0, catalogs[2][1].0);
    assert_eq!(catalogs[1][1].2, catalogs[2][1].2);
    assert_eq!(catalogs[1][1].1, "Second tool");
    assert_eq!(catalogs[2][1].1, "Second tool, revised");

    let inputs = harness.state.inputs.lock().await;
    assert!(
        inputs[2].1.starts_with(&inputs[1].1),
        "history and the old-catalog ToolResult are replayed on resume"
    );
    let replayed: Vec<Value> = inputs[2]
        .1
        .iter()
        .map(|bytes| serde_json::from_slice(bytes).unwrap())
        .collect();
    assert_eq!(replayed[2]["content"][0]["toolCallId"], "cache_call");
    assert_eq!(replayed[3]["content"][0]["result"], "cache result");
    // The next normal turn reuses the full input of the resume request.
    assert!(inputs[3].1.starts_with(&inputs[2].1));
    assert_eq!(inputs[3].2, total_len(&inputs[2].1));
}

#[tokio::test]
async fn cursor_requests_without_a_run_do_not_share_a_conversation_id() {
    let harness = Harness::start().await;
    harness
        .state
        .restarted
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut request = cache_request();
    request.observation = None;
    let auth = ProviderAuth::new("");
    let client = new_client(&harness);
    client.send(&auth, &request).await.unwrap();
    // The same client keeps its own anonymous conversation stable.
    client.send(&auth, &request).await.unwrap();
    new_client(&harness).send(&auth, &request).await.unwrap();
    let wire_requests = harness.state.wire_requests.lock().await;
    assert_eq!(wire_requests[0].conversation, wire_requests[1].conversation);
    assert_ne!(wire_requests[0].conversation, wire_requests[2].conversation);
}

#[tokio::test]
async fn cursor_conversation_id_is_per_run_and_independent_of_the_catalog() {
    let harness = Harness::start().await;
    // A different run starts with an empty server checkpoint by design.
    harness
        .state
        .restarted
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let client = new_client(&harness);
    let auth = ProviderAuth::new("");
    let mut request = cache_request();
    client.send(&auth, &request).await.unwrap();
    request.observation.as_mut().unwrap().run_id = "another-run".into();
    request.tools = lookup_catalog("Second tool, revised");
    client.send(&auth, &request).await.unwrap();
    let wire_requests = harness.state.wire_requests.lock().await;
    assert_ne!(wire_requests[0].conversation, wire_requests[1].conversation);
}
