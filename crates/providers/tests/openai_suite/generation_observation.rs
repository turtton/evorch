//! The generation observation over the real OpenAI-compatible client and a local HTTP/SSE
//! server, on paused time: the wire chunks arrive one by one, and the clock is advanced only
//! after the client has taken each chunk.

use std::sync::Arc;
use std::time::Duration;

use event_bus::{EventBus, EventKind, EventReceiver, ProviderEvent};
use futures_util::{FutureExt, StreamExt};
use providers::provider::openai_compatible::OpenAiCompatibleClient;
use providers::{ChatRequest, ProviderAuth, ProviderClient, ProviderError, StreamEvent};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

const HEADERS: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";

fn chunk(body: &str) -> String {
    format!("{:x}\r\n{body}\r\n", body.len())
}

/// The final usage chunk and `[DONE]` in one chunked body, then the terminator.
fn trailer(usage: &str) -> String {
    let body = format!("data: {{\"id\":\"chatcmpl-gen\",\"choices\":[],\"usage\":{usage}}}\n\n");
    let chunks = format!("{}{}", chunk(&body), chunk("data: [DONE]\n\n"));
    format!("{}0\r\n\r\n", chunks)
}

fn frame(delta: serde_json::Value) -> String {
    chunk(&format!(
        "data: {}\n\n",
        serde_json::json!({"id": "chatcmpl-gen", "choices": [{"index": 0, "delta": delta}]})
    ))
}

fn request() -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: "compatible-model".into(),
        messages: vec![],
        tools: vec![],
        temperature: None,
        max_tokens: None,
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        observation: None,
        access_program: None,
    }
}

fn drain(receiver: &mut EventReceiver) -> Vec<EventKind> {
    let mut events = Vec::new();
    while let Some(event) = receiver.recv().now_or_never() {
        events.push(event.expect("観測イベント").kind);
    }
    events
}

// Given: an OpenAI-compatible streaming request whose server sends an empty role delta, a
//        reasoning delta, a text delta and the usage, each after a clock advance
// When: the client streams the response to completion
// Then: the new TTFT is the reasoning arrival, the old TTFT is the text arrival, the
//       generation span is usable, the duration is the whole request, and the response and
//       its single usage are unchanged
#[tokio::test(start_paused = true)]
async fn reasoning_then_text_records_the_new_ttft_apart_from_the_old_one() {
    let mut exchange = Exchange::start(Duration::from_secs(30)).await;

    tokio::time::advance(Duration::from_millis(100)).await;
    // The role and empty deltas arrive with the reasoning delta; only the reasoning delta is
    // generation output, so this waits on that one.
    exchange
        .write_progress(&format!(
            "{HEADERS}{}{}{}",
            frame(serde_json::json!({"role": "assistant"})),
            frame(serde_json::json!({"content": ""})),
            frame(serde_json::json!({"reasoning_content": "考察"})),
        ))
        .await;
    tokio::time::advance(Duration::from_millis(150)).await;
    exchange
        .write_progress(&frame(serde_json::json!({"content": "答え"})))
        .await;
    tokio::time::advance(Duration::from_millis(40)).await;
    exchange
        .write(&trailer(
            "{\"prompt_tokens\":11,\"completion_tokens\":20,\"total_tokens\":31}",
        ))
        .await;

    let (deltas, response, mut receiver) = exchange.finish().await;
    assert_eq!(
        deltas,
        [
            StreamEvent::ReasoningDelta {
                text: "考察".into()
            },
            StreamEvent::TextDelta {
                text: "答え".into()
            },
        ]
    );
    assert_eq!(response.usage.input_tokens, 11);
    assert_eq!(response.usage.output_tokens, 20);
    let events = drain(&mut receiver);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, EventKind::Usage(_)))
            .count(),
        1,
        "usage is emitted exactly once: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            EventKind::Provider(ProviderEvent::FirstTokenObserved { ttft_ms: 250, .. })
        )),
        "the old TTFT is the text arrival: {events:?}"
    );
    let completed = events
        .iter()
        .find_map(|event| match event {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                duration_ms,
                generation,
                streaming,
                output_tokens,
                ..
            }) => Some((*duration_ms, *generation, *streaming, *output_tokens)),
            _ => None,
        })
        .expect("one completed attempt");
    assert_eq!(
        completed,
        (
            290,
            Some(event_bus::GenerationObservation {
                first_ms: 100,
                usable_span: true,
            }),
            true,
            20
        )
    );
}

// Given: an OpenAI-compatible stream whose reasoning and text arrive in one SSE frame and
//        whose usage arrives in a later chunk
// When: the client streams it to completion
// Then: the new TTFT is observed, but the span is not usable: one receive unit is not a rate
#[tokio::test(start_paused = true)]
async fn one_frame_carrying_the_whole_output_observes_its_ttft_but_no_usable_span() {
    let mut exchange = Exchange::start(Duration::from_secs(30)).await;

    tokio::time::advance(Duration::from_millis(80)).await;
    exchange
        .write_progress(&format!(
            "{HEADERS}{}",
            frame(serde_json::json!({"reasoning_content": "考察", "content": "答え"})),
        ))
        .await;
    tokio::time::advance(Duration::from_millis(20)).await;
    exchange
        .write(&trailer(
            "{\"prompt_tokens\":11,\"completion_tokens\":20,\"total_tokens\":31}",
        ))
        .await;

    let (_, _, mut receiver) = exchange.finish().await;
    let events = drain(&mut receiver);
    let completed = events
        .iter()
        .find_map(|event| match event {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                duration_ms,
                generation,
                ..
            }) => Some((*duration_ms, *generation)),
            _ => None,
        })
        .expect("one completed attempt");
    assert_eq!(
        completed,
        (
            100,
            Some(event_bus::GenerationObservation {
                first_ms: 80,
                usable_span: false,
            })
        )
    );
}

// Given: a stream that observes two deltas and reports reasoning tokens but sends no
//        reasoning delta
// When: the client streams it to completion
// Then: the span is not usable: the unobserved reasoning was not measured
#[tokio::test(start_paused = true)]
async fn reported_reasoning_without_a_reasoning_delta_is_not_rated() {
    let mut exchange = Exchange::start(Duration::from_secs(30)).await;

    tokio::time::advance(Duration::from_millis(50)).await;
    exchange
        .write_progress(&format!(
            "{HEADERS}{}",
            frame(serde_json::json!({"content": "答え"}))
        ))
        .await;
    tokio::time::advance(Duration::from_millis(100)).await;
    exchange
        .write_progress(&frame(serde_json::json!({"content": "の続き"})))
        .await;
    tokio::time::advance(Duration::from_millis(10)).await;
    exchange
        .write(&trailer(
            "{\"prompt_tokens\":11,\"completion_tokens\":30,\"total_tokens\":41,\"completion_tokens_details\":{\"reasoning_tokens\":20}}",
        ))
        .await;

    let (_, _, mut receiver) = exchange.finish().await;
    let events = drain(&mut receiver);
    let completed = events
        .iter()
        .find_map(|event| match event {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                generation,
                reasoning_tokens,
                ..
            }) => Some((*generation, *reasoning_tokens)),
            _ => None,
        })
        .expect("one completed attempt");
    assert_eq!(
        completed,
        (
            Some(event_bus::GenerationObservation {
                first_ms: 50,
                usable_span: false,
            }),
            Some(20)
        )
    );
}

// Given: a stream whose body ends cleanly after one delta, without a completion signal
// When: the client's stream ends
// Then: no completed attempt and no generation observation are emitted, only the failure
#[tokio::test(start_paused = true)]
async fn a_stream_without_a_completion_signal_emits_no_generation_observation() {
    let mut exchange = Exchange::start(Duration::from_secs(30)).await;

    tokio::time::advance(Duration::from_millis(20)).await;
    exchange
        .write_progress(&format!(
            "{HEADERS}{}",
            frame(serde_json::json!({"content": "途中"})),
        ))
        .await;
    exchange.write("0\r\n\r\n").await;

    let events = exchange.finish_truncated().await;
    assert!(
        !events.iter().any(|event| matches!(
            event,
            EventKind::Provider(ProviderEvent::RequestCompleted { .. })
        )),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            EventKind::Provider(ProviderEvent::RequestFailed { .. })
        )),
        "{events:?}"
    );
}

/// One HTTP round trip over real TCP, with the request future and its deltas observed from
/// the test side.
struct Exchange {
    socket: TcpStream,
    request: JoinHandle<Result<Vec<StreamEvent>, ProviderError>>,
    checkpoints: mpsc::UnboundedSender<oneshot::Sender<()>>,
    consumed: Arc<Notify>,
    receiver: EventReceiver,
    _clock: ManualClock,
}

impl Exchange {
    async fn start(timeout: Duration) -> Self {
        let clock = ManualClock::new();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (received, request_received) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            socket.set_nodelay(true).unwrap();
            let mut reader = BufReader::new(socket);
            let mut content_length = None;
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut body = vec![0; content_length.expect("JSON request has content-length")];
            reader.read_exact(&mut body).await.unwrap();
            received.send(reader.into_inner()).unwrap();
        });
        let bus = Arc::new(EventBus::new(64));
        let receiver = bus.subscribe();
        let client =
            OpenAiCompatibleClient::new(base_url, "compatible", timeout, Some(bus)).unwrap();
        let (checkpoints, mut checkpoint_rx) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
        let consumed = Arc::new(Notify::new());
        let request_consumed = consumed.clone();
        let mut request = tokio::spawn(async move {
            let call = async {
                let mut stream = client
                    .stream(&ProviderAuth::new("sk-test"), &request())
                    .await?;
                let mut deltas = Vec::new();
                while let Some(event) = stream.next().await {
                    let event = event?;
                    deltas.push(event);
                    request_consumed.notify_one();
                }
                Ok::<_, ProviderError>(deltas)
            };
            tokio::pin!(call);
            loop {
                tokio::select! {
                    biased;
                    result = &mut call => return result,
                    checkpoint = checkpoint_rx.recv() => {
                        checkpoint.unwrap().send(()).unwrap();
                    }
                }
            }
        });
        let socket = tokio::select! {
            biased;
            result = &mut request => panic!("request ended before the server received it: {result:?}"),
            socket = request_received => socket.unwrap(),
        };
        server.await.unwrap();
        let mut exchange = Self {
            socket,
            request,
            checkpoints,
            consumed,
            receiver,
            _clock: clock,
        };
        exchange.assert_pending().await;
        exchange
    }

    fn checkpoint(&self) -> oneshot::Receiver<()> {
        let (send, receive) = oneshot::channel();
        let _ = self.checkpoints.send(send);
        receive
    }

    async fn assert_pending(&mut self) {
        if self.checkpoint().await.is_err() {
            panic!("request ended prematurely: {:?}", (&mut self.request).await);
        }
    }

    async fn write(&self, response: &str) {
        self.socket.writable().await.unwrap();
        assert_eq!(
            self.socket.try_write(response.as_bytes()).unwrap(),
            response.len(),
            "the small SSE fixture must fit in the socket send buffer"
        );
    }

    /// Writes a response and waits until the request future has taken what it produced, then
    /// confirms it is still pending.
    async fn write_progress(&mut self, response: &str) {
        self.write(response).await;
        tokio::select! {
            biased;
            result = &mut self.request => panic!("request ended while receiving progress: {result:?}"),
            () = self.consumed.notified() => {}
        }
        self.assert_pending().await;
    }

    /// Ends the stream and returns the deltas, the completed response and the observation bus.
    async fn finish(mut self) -> (Vec<StreamEvent>, providers::ChatResponse, EventReceiver) {
        let deltas = (&mut self.request)
            .await
            .expect("request task")
            .expect("stream completes");
        let response = deltas
            .iter()
            .find_map(|event| match event {
                StreamEvent::Completed { response } => Some(response.clone()),
                _ => None,
            })
            .expect("the stream completes with a response");
        let deltas: Vec<_> = deltas
            .into_iter()
            .filter(|event| !matches!(event, StreamEvent::Completed { .. }))
            .collect();
        (deltas, response, self.receiver)
    }

    /// Ends a stream that carries no completion signal and returns the observed events.
    async fn finish_truncated(mut self) -> Vec<EventKind> {
        let deltas = (&mut self.request).await.expect("request task");
        let deltas = deltas.expect("a stream without a completion signal ends quietly");
        assert!(
            !deltas
                .iter()
                .any(|event| matches!(event, StreamEvent::Completed { .. })),
            "no completion is synthesized"
        );
        drain(&mut self.receiver)
    }
}

/// Paused Tokio time otherwise advances automatically while socket readiness is delivered by
/// the OS. Keeping a runnable task makes advance() the only clock driver.
struct ManualClock(JoinHandle<()>);

impl ManualClock {
    fn new() -> Self {
        Self(tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        }))
    }
}

impl Drop for ManualClock {
    fn drop(&mut self) {
        self.0.abort();
    }
}
