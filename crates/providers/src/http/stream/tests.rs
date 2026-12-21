// allow: SIZE_OK — SSE pump の既存契約と指定された観測失敗経路表を同一テストモジュールに集約する。
use super::*;
mod truncated_tail;
mod usage_missing;
use crate::message::{ChatResponse, ContentBlock, Message, Role};
use crate::observe::AttemptObserver;
use event_bus::{EventBus, EventKind, ProviderEvent, ProviderFailureKind, UsageEvent};
use std::sync::Arc;
use std::time::Duration;

/// `data: {"text": "..."}` を [`StreamEvent::TextDelta`] へ、`[DONE]` を
/// 完了シグナルへ解釈する偽インタプリタ。
struct FakeInterpreter {
    /// この data を持つフレームで解釈エラーを起こす。
    fail_on: Option<String>,
    /// 完了シグナルを解釈時ではなく終端処理で返す。
    complete_on_tail: bool,
    /// 終端処理で解釈エラーを返す。
    fail_on_tail: bool,
}

impl FakeInterpreter {
    fn new() -> Self {
        Self {
            fail_on: None,
            complete_on_tail: false,
            fail_on_tail: false,
        }
    }

    fn failing_on(data: &str) -> Self {
        Self {
            fail_on: Some(data.to_string()),
            complete_on_tail: false,
            fail_on_tail: false,
        }
    }

    fn completing_on_tail() -> Self {
        Self {
            fail_on: None,
            complete_on_tail: true,
            fail_on_tail: false,
        }
    }

    fn failing_on_tail() -> Self {
        Self {
            fail_on: None,
            complete_on_tail: false,
            fail_on_tail: true,
        }
    }

    fn completion_stop() -> FrameInterpretation {
        FrameInterpretation {
            events: Vec::new(),
            completion: Some((
                Usage {
                    context_tokens: None,
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    reasoning_tokens: None,
                },
                FinishReason::Stop,
            )),
            generation_excluded: false,
        }
    }
}

impl WireStreamInterpreter for FakeInterpreter {
    fn interpret(&mut self, frame: SseFrame) -> Result<FrameInterpretation, ProviderError> {
        if Some(&frame.data) == self.fail_on.as_ref() {
            return Err(ProviderError::InvalidJson {
                detail: "壊れた JSON".to_string(),
            });
        }
        if frame.data == "[DONE]" {
            if self.complete_on_tail {
                return Ok(FrameInterpretation::default());
            }
            return Ok(Self::completion_stop());
        }
        let value: serde_json::Value =
            serde_json::from_str(&frame.data).map_err(|err| ProviderError::InvalidJson {
                detail: err.to_string(),
            })?;
        let event = if let Some(text) = value["reasoning"].as_str() {
            StreamEvent::ReasoningDelta {
                text: text.to_string(),
            }
        } else if value["tool"].as_bool() == Some(true) {
            StreamEvent::ToolCallDelta {
                index: 0,
                id: Some(value["id"].as_str().unwrap_or("call-1").to_string()),
                name: Some(value["name"].as_str().unwrap_or("tool").to_string()),
                arguments_delta: value["args"].as_str().unwrap_or_default().to_string(),
            }
        } else {
            StreamEvent::TextDelta {
                text: value["text"].as_str().unwrap_or_default().to_string(),
            }
        };
        Ok(FrameInterpretation {
            events: vec![event],
            completion: None,
            generation_excluded: false,
        })
    }

    fn finish(&mut self) -> Result<FrameInterpretation, ProviderError> {
        if self.fail_on_tail {
            return Err(ProviderError::InvalidJson {
                detail: "終端状態が不正".to_string(),
            });
        }
        if self.complete_on_tail {
            return Ok(FrameInterpretation {
                events: Vec::new(),
                completion: Some((Usage::default(), FinishReason::Length)),
                generation_excluded: false,
            });
        }
        Ok(FrameInterpretation::default())
    }
}

fn usage_emitter_with_bus() -> (UsageEmitter, Arc<EventBus>) {
    let bus = Arc::new(EventBus::new(8));
    (UsageEmitter::new(Some(bus.clone()), "test"), bus)
}

fn observer(bus: Option<Arc<EventBus>>) -> AttemptObserver {
    AttemptObserver::new(bus, "test", None, "test-protocol", "model-a", true, None)
}

async fn next_provider_event(rx: &mut event_bus::EventReceiver) -> ProviderEvent {
    let event = rx.recv().await.expect("provider イベントを受信できる");
    match event.kind {
        EventKind::Provider(event) => event,
        other => panic!("Provider 以外のイベントを受信しました: {other:?}"),
    }
}

fn text_delta(text: &str) -> Result<StreamEvent, ProviderError> {
    Ok(StreamEvent::TextDelta {
        text: text.to_string(),
    })
}

fn completed_response(text: &str, usage: Usage) -> Result<StreamEvent, ProviderError> {
    Ok(StreamEvent::Completed {
        response: ChatResponse {
            usage_reported: true,
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: text.to_string(),
                }],
            },
            usage,
            finish_reason: FinishReason::Stop,
        },
    })
}

async fn collect(mut stream: DeltaStream) -> Vec<Result<StreamEvent, ProviderError>> {
    let mut items = Vec::new();
    while let Some(item) = stream.next().await {
        items.push(item);
    }
    items
}

// Given: 複数チャンクに分割した SSE バイト列 / When: アダプタを収集 / Then: 差分イベントが順に流れ Completed で結合応答が届く
#[tokio::test]
async fn sse_chunks_flow_as_ordered_events_then_completed() {
    let (emitter, bus) = usage_emitter_with_bus();
    let mut rx = bus.subscribe();
    let chunks = vec![
        Ok(Bytes::copy_from_slice(
            "data: {\"text\":\"こ\"}\n\n".as_bytes(),
        )),
        Ok(Bytes::copy_from_slice(
            "data: {\"text\":\"んに\"}\n".as_bytes(),
        )),
        Ok(Bytes::copy_from_slice(b"\ndata: [DONE]\n\n")),
    ];
    let stream = adapt_sse_stream(
        futures_util::stream::iter(chunks),
        FakeInterpreter::new(),
        emitter,
        "model-a".to_string(),
        observer(None),
    );

    let items = collect(stream).await;

    let usage = Usage {
        context_tokens: None,
        input_tokens: 10,
        output_tokens: 5,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: None,
    };
    assert_eq!(
        items,
        vec![
            text_delta("こ"),
            text_delta("んに"),
            completed_response("こんに", usage),
        ]
    );
    let event = rx.recv().await.expect("usage イベントを受信できる");
    match event.kind {
        EventKind::Usage(UsageEvent::Usage {
            model,
            input_tokens,
            output_tokens,
            ..
        }) => {
            assert_eq!(model, "model-a");
            assert_eq!((input_tokens, output_tokens), (10, 5));
        }
        other => panic!("Usage 以外のイベントを受信しました: {other:?}"),
    }
    let second = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await;
    assert!(second.is_err(), "usage は完了時に 1 回だけ発行される");
}

// Given: 完結行に不正 UTF-8 を含むチャンク / When: アダプタを収集 / Then: InvalidSse エラーが流れストリームが終わる
#[tokio::test]
async fn malformed_utf8_yields_invalid_sse_error_and_ends() {
    let chunks = vec![Ok(Bytes::copy_from_slice(b"data: \xff\xfe\n\n"))];
    let stream = adapt_sse_stream(
        futures_util::stream::iter(chunks),
        FakeInterpreter::new(),
        UsageEmitter::new(None, "test"),
        "m".to_string(),
        observer(None),
    );

    let items = collect(stream).await;

    assert_eq!(items.len(), 1);
    assert!(matches!(&items[0], Err(ProviderError::InvalidSse { .. })));
}

// Given: 特定フレームで失敗するインタプリタ / When: アダプタを収集 / Then: 直前のイベントの後に解釈エラーが流れる
#[tokio::test]
async fn interpreter_error_is_surfaced_and_stream_ends() {
    let chunks = vec![
        Ok(Bytes::copy_from_slice(b"data: {\"text\":\"a\"}\n\n")),
        Ok(Bytes::copy_from_slice(b"data: BAD\n\n")),
    ];
    let stream = adapt_sse_stream(
        futures_util::stream::iter(chunks),
        FakeInterpreter::failing_on("BAD"),
        UsageEmitter::new(None, "test"),
        "m".to_string(),
        observer(None),
    );

    let items = collect(stream).await;

    assert_eq!(items.len(), 2);
    assert!(matches!(&items[0], Ok(StreamEvent::TextDelta { .. })));
    assert!(matches!(&items[1], Err(ProviderError::InvalidJson { .. })));
}

// Given: 完了シグナル無しで入力が終了 / When: アダプタを収集 / Then: Completed は流れずイベントだけで終わる
#[tokio::test]
async fn stream_end_without_completion_signal_yields_no_completed() {
    let chunks = vec![Ok(Bytes::copy_from_slice(b"data: {\"text\":\"a\"}\n\n"))];
    let stream = adapt_sse_stream(
        futures_util::stream::iter(chunks),
        FakeInterpreter::new(),
        UsageEmitter::new(None, "test"),
        "m".to_string(),
        observer(None),
    );

    let items = collect(stream).await;

    assert_eq!(items, vec![text_delta("a")]);
}

// Given: 末尾が空行で終端していないフレーム / When: アダプタを収集 / Then: パーサーの finish で配送されイベントになる
#[tokio::test]
async fn tail_frame_without_blank_line_is_flushed() {
    let chunks = vec![Ok(Bytes::copy_from_slice(
        "data: {\"text\":\"a\"}\n\ndata: {\"text\":\"b\"}\n".as_bytes(),
    ))];
    let stream = adapt_sse_stream(
        futures_util::stream::iter(chunks),
        FakeInterpreter::new(),
        UsageEmitter::new(None, "test"),
        "m".to_string(),
        observer(None),
    );

    let items = collect(stream).await;

    assert_eq!(items, vec![text_delta("a"), text_delta("b")]);
}

// Given: 完了シグナルを終端処理でのみ返すインタプリタ / When: アダプタを収集 / Then: 終端処理の完了シグナルで Completed が流れる
#[tokio::test]
async fn interpreter_finish_completion_produces_completed() {
    let chunks = vec![Ok(Bytes::copy_from_slice(b"data: [DONE]\n"))];
    let stream = adapt_sse_stream(
        futures_util::stream::iter(chunks),
        FakeInterpreter::completing_on_tail(),
        UsageEmitter::new(None, "test"),
        "m".to_string(),
        observer(None),
    );

    let items = collect(stream).await;

    assert_eq!(items.len(), 1);
    assert!(matches!(
        &items[0],
        Ok(StreamEvent::Completed { response })
            if response.finish_reason == FinishReason::Length
    ));
}

// Given: 完了フレームと同じチャンクに後続フレームが含まれる / When: アダプタを収集 / Then: 完了後のフレームは破棄され Completed のみ流れる
#[tokio::test]
async fn frames_after_completion_are_dropped() {
    let chunks = vec![Ok(Bytes::copy_from_slice(
        b"data: [DONE]\n\ndata: {\"text\":\"x\"}\n\n",
    ))];
    let stream = adapt_sse_stream(
        futures_util::stream::iter(chunks),
        FakeInterpreter::new(),
        UsageEmitter::new(None, "test"),
        "m".to_string(),
        observer(None),
    );

    let items = collect(stream).await;

    assert_eq!(items.len(), 1);
    assert!(matches!(&items[0], Ok(StreamEvent::Completed { .. })));
}

// Given: paused time 上で reasoning-only frame の後に text frame が届く / When: pump が順に解釈 / Then: reasoning では発火せず text 到達時の累積時間を TTFT にする
#[tokio::test(start_paused = true)]
async fn reasoning_then_text_records_exact_ttft() {
    let bus = Arc::new(EventBus::new(8));
    let mut rx = bus.subscribe();
    let mut observer = observer(Some(bus));
    observer.emit_started();
    let _ = next_provider_event(&mut rx).await;
    let mut pump = SsePump::new(
        FakeInterpreter::new(),
        UsageEmitter::new(None, "test"),
        "model-a".to_string(),
        observer,
    );
    tokio::time::advance(Duration::from_millis(4)).await;

    pump.push_chunk("data: {\"reasoning\":\"考察\"}\n\n".as_bytes());

    assert!(
        tokio::time::timeout(Duration::from_millis(1), rx.recv())
            .await
            .is_err()
    );
    tokio::time::advance(Duration::from_millis(6)).await;
    pump.push_chunk("data: {\"text\":\"答え\"}\n\n".as_bytes());
    assert!(matches!(
        next_provider_event(&mut rx).await,
        ProviderEvent::FirstTokenObserved { ttft_ms: 11, .. }
    ));
}

// Given: paused time 上の pump で、別の chunk に reasoning と text が届き、遅れて完了する
// When: 各 chunk を読み、時計を進めながら完了する
// Then: 新 TTFT は reasoning の chunk、従来 TTFT は text の chunk で、生成区間は使える
#[tokio::test(start_paused = true)]
async fn generation_ttft_follows_the_reasoning_chunk_while_the_old_ttft_waits_for_text() {
    let bus = Arc::new(EventBus::new(16));
    let mut rx = bus.subscribe();
    let mut observer = observer(Some(bus));
    observer.emit_started();
    let _ = next_provider_event(&mut rx).await;
    let mut pump = SsePump::new(
        FakeInterpreter::new(),
        UsageEmitter::new(None, "test"),
        "model-a".to_string(),
        observer,
    );

    tokio::time::advance(Duration::from_millis(4)).await;
    pump.push_chunk("data: {\"reasoning\":\"考察\"}\n\n".as_bytes());
    assert!(
        tokio::time::timeout(Duration::from_millis(1), rx.recv())
            .await
            .is_err(),
        "reasoning では従来 TTFT を発行しない"
    );
    tokio::time::advance(Duration::from_millis(7)).await;
    pump.push_chunk("data: {\"text\":\"答え\"}\n\n".as_bytes());
    assert!(matches!(
        next_provider_event(&mut rx).await,
        ProviderEvent::FirstTokenObserved { ttft_ms: 12, .. }
    ));
    tokio::time::advance(Duration::from_millis(89)).await;
    pump.push_chunk("data: [DONE]\n\n".as_bytes());

    let completed = loop {
        match rx.recv().await.expect("観測イベント").kind {
            EventKind::Provider(event @ ProviderEvent::RequestCompleted { .. }) => break event,
            EventKind::Provider(_) | EventKind::Usage(_) | EventKind::Diagnostic(_) => continue,
            other => panic!("unexpected event: {other:?}"),
        }
    };
    let ProviderEvent::RequestCompleted {
        duration_ms,
        generation,
        output_tokens,
        ..
    } = completed
    else {
        unreachable!()
    };
    assert_eq!(duration_ms, 101);
    assert_eq!(output_tokens, 5);
    assert_eq!(
        generation,
        Some(event_bus::GenerationObservation {
            first_ms: 4,
            usable_span: true,
        })
    );
}

// Given: a Responses custom tool call whose named start arrives with an empty input, then an
//        input fragment in a later chunk, then the completion
// When: the pump runs on paused time
// Then: the new TTFT is the named start (not the fragment), the span is usable, and the old
//       TTFT still fires at the tool-call delta the start carries
#[tokio::test(start_paused = true)]
async fn a_named_custom_tool_start_sets_the_generation_ttft_before_its_input_fragment() {
    let bus = Arc::new(EventBus::new(16));
    let mut rx = bus.subscribe();
    let mut observer = observer(Some(bus));
    observer.emit_started();
    let _ = next_provider_event(&mut rx).await;
    let mut pump = SsePump::new(
        crate::wire::responses::ResponsesStreamInterpreter::new(),
        UsageEmitter::new(None, "test"),
        "model-a".to_string(),
        observer,
    );

    tokio::time::advance(Duration::from_millis(4)).await;
    pump.push_chunk(
        concat!(
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,",
            "\"item\":{\"type\":\"custom_tool_call\",\"id\":\"ctc_1\",",
            "\"call_id\":\"call_1\",\"name\":\"apply_patch\",\"input\":\"\"}}\n\n"
        )
        .as_bytes(),
    );
    let first = next_provider_event(&mut rx).await;
    assert!(matches!(
        first,
        ProviderEvent::FirstTokenObserved { ttft_ms: 4, .. }
    ));
    tokio::time::advance(Duration::from_millis(11)).await;
    pump.push_chunk(
        b"data: {\"type\":\"response.custom_tool_call_input.delta\",\"item_id\":\"ctc_1\",\"output_index\":0,\"delta\":\"*** Begin Patch\"}\n\n",
    );
    tokio::time::advance(Duration::from_millis(20)).await;
    pump.push_chunk(
        b"data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n",
    );

    let completed = loop {
        match rx
            .recv()
            .await
            .expect("\u{89b3}\u{6e2c}\u{30a4}\u{30d9}\u{30f3}\u{30c8}")
            .kind
        {
            EventKind::Provider(event @ ProviderEvent::RequestCompleted { .. }) => break event,
            EventKind::Provider(_) | EventKind::Usage(_) | EventKind::Diagnostic(_) => continue,
            other => panic!("unexpected event: {other:?}"),
        }
    };
    let ProviderEvent::RequestCompleted {
        duration_ms,
        generation,
        ..
    } = completed
    else {
        unreachable!()
    };
    assert_eq!(duration_ms, 35);
    assert_eq!(
        generation,
        Some(event_bus::GenerationObservation {
            first_ms: 4,
            usable_span: true,
        })
    );
}

// Given: 1 つの chunk に reasoning と text の両方が入る pump / When: 完了する
// Then: 新 TTFT は観測されるが、同じ受信単位だけでは生成区間は使えない
#[tokio::test(start_paused = true)]
async fn deltas_in_one_chunk_do_not_make_a_usable_generation_span() {
    let bus = Arc::new(EventBus::new(16));
    let mut rx = bus.subscribe();
    let mut observer = observer(Some(bus));
    observer.emit_started();
    let _ = next_provider_event(&mut rx).await;
    let mut pump = SsePump::new(
        FakeInterpreter::new(),
        UsageEmitter::new(None, "test"),
        "model-a".to_string(),
        observer,
    );

    tokio::time::advance(Duration::from_millis(30)).await;
    pump.push_chunk(
        b"data: {\"reasoning\":\"\xe8\x80\x83\"}\n\ndata: {\"text\":\"\xe7\xad\x94\"}\n\n",
    );
    tokio::time::advance(Duration::from_millis(70)).await;
    pump.push_chunk(b"data: [DONE]\n\n");

    let completed = loop {
        match rx.recv().await.expect("観測イベント").kind {
            EventKind::Provider(event @ ProviderEvent::RequestCompleted { .. }) => break event,
            EventKind::Provider(_) | EventKind::Usage(_) | EventKind::Diagnostic(_) => continue,
            other => panic!("unexpected event: {other:?}"),
        }
    };
    let ProviderEvent::RequestCompleted { generation, .. } = completed else {
        unreachable!()
    };
    assert_eq!(
        generation,
        Some(event_bus::GenerationObservation {
            first_ms: 30,
            usable_span: false,
        })
    );
}

// Given: 空 text・tool call・後続 text を含む frame 列 / When: pump が解釈 / Then: tool call でのみ TTFT を一度発行する
#[tokio::test]
async fn empty_text_does_not_trigger_but_tool_delta_triggers_once() {
    let bus = Arc::new(EventBus::new(8));
    let mut rx = bus.subscribe();
    let mut observer = observer(Some(bus));
    observer.emit_started();
    let _ = next_provider_event(&mut rx).await;
    let mut pump = SsePump::new(
        FakeInterpreter::new(),
        UsageEmitter::new(None, "test"),
        "model-a".to_string(),
        observer,
    );

    pump.push_chunk(b"data: {\"text\":\"\"}\n\n");
    assert!(
        tokio::time::timeout(Duration::from_millis(10), rx.recv())
            .await
            .is_err()
    );
    pump.push_chunk(b"data: {\"tool\":true}\n\n");
    pump.push_chunk(b"data: {\"text\":\"later\"}\n\n");

    assert!(matches!(
        next_provider_event(&mut rx).await,
        ProviderEvent::FirstTokenObserved { .. }
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(10), rx.recv())
            .await
            .is_err()
    );
}

// Given: 応答由来の ID・名と、JSON として壊れた引数を持つツール呼び出し / When: 完了する
// Then: ID・名・本文を含まない診断を 1 件だけ発行し（call_id なし）、呼び出し側の応答には元の ID・名が残り入力は null になる
#[test]
fn malformed_tool_arguments_emit_one_diagnostic_without_the_arguments() {
    let bus = Arc::new(EventBus::new(16));
    let mut rx = bus.subscribe();
    let mut pump = SsePump::new(
        FakeInterpreter::new(),
        UsageEmitter::new(None, "test"),
        "model-a".to_string(),
        observer(Some(bus)),
    );

    let chunk = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({
            "tool": true,
            "id": "UPSTREAM_CALL_958",
            "name": "UPSTREAM_NAME_958",
            "args": "{\"PRIVATE_ARG_958\": ",
        })
    );
    pump.push_chunk(chunk.as_bytes());

    let diagnostics: Vec<_> = rx
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Diagnostic(diagnostic) => Some(diagnostic),
            _ => None,
        })
        .collect();
    assert_eq!(diagnostics.len(), 1);
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic.code, "ToolArgumentsMalformed");
    assert_eq!(diagnostic.call_id, None);
    assert!(
        diagnostic.detail.contains("arguments_len="),
        "{}",
        diagnostic.detail
    );
    assert!(
        diagnostic.detail.contains("arguments_sha256="),
        "{}",
        diagnostic.detail
    );
    assert!(
        diagnostic.detail.contains("request_id="),
        "{}",
        diagnostic.detail
    );
    for sentinel in ["UPSTREAM_CALL_958", "UPSTREAM_NAME_958", "PRIVATE_ARG_958"] {
        assert!(
            !format!("{diagnostic:?}").contains(sentinel),
            "{sentinel}: {diagnostic:?}"
        );
    }
    let completed = std::iter::from_fn(|| pump.pop_pending())
        .filter_map(Result::ok)
        .find_map(|event| match event {
            StreamEvent::Completed { response } => Some(response),
            _ => None,
        })
        .expect("completed");
    assert!(matches!(
        &completed.message.content[..],
        [ContentBlock::ToolUse {
            id,
            name,
            input: serde_json::Value::Null,
        }] if id == "UPSTREAM_CALL_958" && name == "UPSTREAM_NAME_958"
    ));
}

#[test]
fn non_object_tool_arguments_emit_one_diagnostic_without_the_arguments() {
    for arguments in ["null", "[1]", "42", "\"sensitive argument\""] {
        let bus = Arc::new(EventBus::new(16));
        let mut rx = bus.subscribe();
        let mut pump = SsePump::new(
            FakeInterpreter::new(),
            UsageEmitter::new(None, "test"),
            "model-a".to_string(),
            observer(Some(bus)),
        );
        let chunk = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({"tool":true,"args":arguments})
        );

        pump.push_chunk(chunk.as_bytes());

        let diagnostics: Vec<_> = rx
            .drain_pending_snapshot()
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::Diagnostic(diagnostic) => Some(diagnostic),
                _ => None,
            })
            .collect();
        assert_eq!(diagnostics.len(), 1, "arguments={arguments}");
        assert_eq!(diagnostics[0].code, "ToolArgumentsMalformed");
        assert_eq!(diagnostics[0].call_id, None);
        assert!(
            !diagnostics[0].detail.contains("sensitive argument"),
            "{}",
            diagnostics[0].detail
        );
    }
}

// Given: pump の各失敗入口 / When: エラーを発生させる / Then: 対応する failure の RequestFailed をちょうど1回発行する
#[tokio::test]
async fn every_failure_path_emits_one_terminal_failure() {
    enum FailurePath {
        InvalidSse,
        Transport,
        Interpret,
        FinishSse,
        FinishInterpret,
        Eof,
    }

    for (path, expected) in [
        (
            FailurePath::InvalidSse,
            ProviderFailureKind::InvalidResponse,
        ),
        (FailurePath::Transport, ProviderFailureKind::Transport),
        (FailurePath::Interpret, ProviderFailureKind::InvalidResponse),
        // issue #108: 未終端 tail の UTF-8 失敗は構造的 EOF として扱う。
        (FailurePath::FinishSse, ProviderFailureKind::Transport),
        (
            FailurePath::FinishInterpret,
            ProviderFailureKind::InvalidResponse,
        ),
        (FailurePath::Eof, ProviderFailureKind::Transport),
    ] {
        let bus = Arc::new(EventBus::new(8));
        let mut rx = bus.subscribe();
        let mut observer = observer(Some(bus));
        observer.emit_started();
        let started = next_provider_event(&mut rx).await;
        let interpreter = if matches!(path, FailurePath::Interpret) {
            FakeInterpreter::failing_on("BAD")
        } else if matches!(path, FailurePath::FinishInterpret) {
            FakeInterpreter::failing_on_tail()
        } else {
            FakeInterpreter::new()
        };
        let mut pump = SsePump::new(
            interpreter,
            UsageEmitter::new(None, "test"),
            "model-a".to_string(),
            observer,
        );

        match path {
            FailurePath::InvalidSse => pump.push_chunk(b"data: \xff\xfe\n\n"),
            FailurePath::Transport => {
                pump.push_transport_error(ProviderError::Request("reset".to_string()))
            }
            FailurePath::Interpret => pump.push_chunk(b"data: BAD\n\n"),
            FailurePath::FinishSse => {
                pump.push_chunk(b"data: \xff");
                pump.finish_tail();
            }
            FailurePath::FinishInterpret | FailurePath::Eof => pump.finish_tail(),
        }
        drop(pump);

        let ProviderEvent::RequestStarted { request_id, .. } = started else {
            panic!("started を期待")
        };
        assert!(matches!(
            next_provider_event(&mut rx).await,
            ProviderEvent::RequestFailed { request_id: failed_id, failure, .. }
                if failed_id == request_id && failure == expected
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), rx.recv())
                .await
                .is_err()
        );
    }
}

// Given: Started 済みの streaming adapter / When: consumer が最初の delta 後に stream を破棄 / Then: Other の RequestFailed を1件発行する
#[tokio::test]
async fn consumer_drop_emits_other_failure() {
    let bus = Arc::new(EventBus::new(8));
    let mut rx = bus.subscribe();
    let mut observer = observer(Some(bus));
    observer.emit_started();
    let started = next_provider_event(&mut rx).await;
    let chunks = vec![Ok(Bytes::copy_from_slice(b"data: {\"text\":\"a\"}\n\n"))];
    let mut stream = adapt_sse_stream(
        futures_util::stream::iter(chunks),
        FakeInterpreter::new(),
        UsageEmitter::new(None, "test"),
        "model-a".to_string(),
        observer,
    );

    let _ = stream.next().await;
    let _ = next_provider_event(&mut rx).await;
    drop(stream);

    let ProviderEvent::RequestStarted { request_id, .. } = started else {
        panic!("started を期待")
    };
    assert!(matches!(
        next_provider_event(&mut rx).await,
        ProviderEvent::RequestFailed { request_id: failed_id, failure: ProviderFailureKind::Other, .. }
            if failed_id == request_id
    ));
}

// Given: 完了シグナルを返さない interpreter と EventBus 接続済みの adapter。
// When: 入力終端まで canonical stream を収集する。
// Then: canonical イベント列は delta のみで静かに終わり、観測 bus 上には
//       Transport の RequestFailed がちょうど 1 件発行される (観測のみの追加)。
#[tokio::test]
async fn stream_end_without_completion_reports_transport_failure_on_bus_only() {
    let bus = Arc::new(EventBus::new(8));
    let mut rx = bus.subscribe();
    let mut observer = observer(Some(bus));
    observer.emit_started();
    let started = next_provider_event(&mut rx).await;
    let chunks = vec![Ok(Bytes::copy_from_slice(b"data: {\"text\":\"a\"}\n\n"))];
    let stream = adapt_sse_stream(
        futures_util::stream::iter(chunks),
        FakeInterpreter::new(),
        UsageEmitter::new(None, "test"),
        "model-a".to_string(),
        observer,
    );

    let items: Vec<Result<StreamEvent, ProviderError>> = stream.collect().await;

    assert_eq!(
        items,
        vec![text_delta("a")],
        "canonical 列は delta のみで終わる"
    );
    let ProviderEvent::RequestStarted { request_id, .. } = started else {
        panic!("started を期待")
    };
    assert!(matches!(
        next_provider_event(&mut rx).await,
        ProviderEvent::FirstTokenObserved { .. }
    ));
    assert!(matches!(
        next_provider_event(&mut rx).await,
        ProviderEvent::RequestFailed { request_id: failed_id, failure: ProviderFailureKind::Transport, .. }
            if failed_id == request_id
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(10), rx.recv())
            .await
            .is_err(),
        "Transport 失敗は 1 件だけ発行される"
    );
}
