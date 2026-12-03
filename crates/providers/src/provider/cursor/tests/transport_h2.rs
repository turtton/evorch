use super::{
    cache::{read_request, send_chunk},
    tls::{CONNECT_END, Close, Incoming, LoopbackTls, RequestFrames, Socket, send_data},
    *,
};
use bytes::Bytes;
use event_bus::{
    CursorHttpVersion, CursorRunSseReason, CursorTransportPath, EventKind, EventReceiver,
    ProviderEvent,
};
use http::{HeaderMap, StatusCode};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Mutex, oneshot},
    task::JoinSet,
};

#[derive(Default)]
struct H1Calls {
    runs: AtomicUsize,
    initial: Mutex<Vec<Vec<u8>>>,
}

async fn h1(mut socket: Socket, calls: Arc<H1Calls>, run_status: u16) {
    let Some((path, body)) = read_request(&mut socket).await else {
        return;
    };
    if path.ends_with("/GetUsableModels") || path.ends_with("/AvailableModels") {
        h1_status(&mut socket, 404).await;
    } else if path.ends_with("/BidiAppend") {
        if wire::integer(&body, 3).unwrap() == Some(0) {
            calls.initial.lock().await.push(child(&body, 4).to_vec());
        }
        h1_status(&mut socket, 200).await;
    } else {
        assert_eq!(path, "/cursor/agent.v1.AgentService/RunSSE");
        calls.runs.fetch_add(1, Ordering::SeqCst);
        if run_status == 200 {
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/connect+proto\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
            send_chunk(&mut socket, &wire::frame(&end().0)).await;
            send_chunk(&mut socket, CONNECT_END).await;
            socket.write_all(b"0\r\n\r\n").await.unwrap();
        } else {
            h1_status(&mut socket, run_status).await;
        }
    }
    let _ = socket.shutdown().await;
}

async fn h1_status(socket: &mut Socket, status: u16) {
    socket
        .write_all(
            format!("HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
}

fn text(value: &str) -> Proto {
    Proto::new().message(1, Proto::new().message(1, Proto::new().string(1, value)))
}

async fn open_headers(mut incoming: Incoming) -> (h2::SendStream<Bytes>, RequestFrames) {
    let mut frames = RequestFrames::new(incoming.request.into_body());
    let opening = frames.next().await.unwrap();
    assert!(wire::nested(&opening, 1).unwrap().is_some());
    let send = incoming
        .respond
        .send_response(http::Response::new(()), false)
        .unwrap();
    (send, frames)
}

fn assert_attempt(
    events: &mut EventReceiver,
    completed: bool,
) -> event_bus::CursorTransportObservation {
    let mut started = Vec::new();
    let mut terminal = Vec::new();
    let mut usage = 0;
    for event in events.drain_pending_snapshot() {
        match event.kind {
            EventKind::Provider(ProviderEvent::RequestStarted { request_id, .. }) => {
                started.push(request_id)
            }
            EventKind::Provider(ProviderEvent::RequestCompleted {
                request_id,
                cursor_transport,
                ..
            }) => {
                assert!(completed);
                terminal.push((request_id, cursor_transport.unwrap()));
            }
            EventKind::Provider(ProviderEvent::RequestFailed {
                request_id,
                cursor_transport,
                ..
            }) => {
                assert!(!completed);
                terminal.push((request_id, cursor_transport.unwrap()));
            }
            EventKind::Usage(_) => usage += 1,
            _ => {}
        }
    }
    let [started] = started.try_into().unwrap();
    let [(finished, observation)] = terminal.try_into().unwrap();
    assert_eq!(started, finished);
    assert_eq!(usage, usize::from(completed));
    observation
}

#[tokio::test]
async fn h2_run_drains_duplex_frames_before_waiting_for_trailers() {
    let calls = Arc::new(H1Calls::default());
    let (text_seen, wait_text) = oneshot::channel();
    let (request_end, wait_end) = oneshot::channel();
    let (release_trailers, wait_trailers) = oneshot::channel();
    let gates = Arc::new(Mutex::new(Some((wait_text, request_end, wait_trailers))));
    let server = LoopbackTls::start(
        false,
        false,
        {
            let calls = calls.clone();
            move |socket| h1(socket, calls.clone(), 200)
        },
        move |incoming| {
            let gates = gates.clone();
            async move {
                let (wait_text, request_end, wait_trailers) = gates.lock().await.take().unwrap();
                let (mut send, mut frames) = open_headers(incoming).await;
                let blob = vec![b'b'; 96 * 1024];
                let put = Proto::new().message(
                    4,
                    Proto::new()
                        .integer(1, 1)
                        .message(3, Proto::new().bytes(1, b"kv").bytes(2, &blob)),
                );
                send_data(&mut send, &wire::frame(&put.0)).await;
                let get = Proto::new().message(
                    4,
                    Proto::new()
                        .integer(1, 2)
                        .message(2, Proto::new().bytes(1, b"kv")),
                );
                let mut payload = wire::frame(&get.0);
                payload.extend(wire::frame(&text("progress").0));
                // Split the first frame's prefix and coalesce its remainder with text.
                send_data(&mut send, &payload[..3]).await;
                send_data(&mut send, &payload[3..]).await;
                wait_text.await.unwrap();
                let mut ending = wire::frame(&end().0);
                ending.extend_from_slice(CONNECT_END);
                send_data(&mut send, &ending).await;
                let put = frames.next().await.unwrap();
                assert_eq!(wire::integer(child(&put, 3), 1).unwrap(), Some(1));
                assert!(wire::nested(child(&put, 3), 3).unwrap().is_some());
                let got = frames.next().await.unwrap();
                assert_eq!(wire::integer(child(&got, 3), 1).unwrap(), Some(2));
                assert_eq!(child(child(child(&got, 3), 2), 1), blob);
                assert!(frames.next().await.is_none(), "client sent END_STREAM");
                request_end.send(()).unwrap();
                wait_trailers.await.unwrap();
                let mut trailers = HeaderMap::new();
                trailers.insert("grpc-status", "0".parse().unwrap());
                send.send_trailers(trailers).unwrap();
                Close::Flush
            }
        },
    )
    .await;
    let bus = Arc::new(EventBus::new(32));
    let mut events = bus.subscribe();
    let mut premature = bus.subscribe();
    let client = server.client(Some(bus), None);
    let mut chat = request();
    chat.messages[1].content = vec![ContentBlock::Text {
        text: "large opening ".repeat(1024),
    }];
    let ((), ()) = tokio::join!(
        async {
            let mut stream = client.stream(&ProviderAuth::new(""), &chat).await.unwrap();
            assert!(
                matches!(stream.next().await.unwrap().unwrap(), StreamEvent::TextDelta { text } if text == "progress")
            );
            text_seen.send(()).unwrap();
            assert!(matches!(
                stream.next().await.unwrap().unwrap(),
                StreamEvent::Completed { .. }
            ));
            assert!(stream.next().await.is_none());
        },
        async {
            wait_end.await.unwrap();
            assert!(
                !premature
                    .drain_pending_snapshot()
                    .iter()
                    .any(|event| matches!(
                        event.kind,
                        EventKind::Provider(ProviderEvent::RequestCompleted { .. })
                            | EventKind::Usage(_)
                    ))
            );
            release_trailers.send(()).unwrap();
        }
    );
    let observation = assert_attempt(&mut events, true);
    assert_eq!(observation.transport_path, CursorTransportPath::H2Run);
    assert_eq!(observation.http_version, Some(CursorHttpVersion::Http2));
    assert_eq!(observation.connection_reused, Some(false));
    assert_eq!(observation.append_count, 0);
    assert_eq!(observation.append_rtt_max_ms, None);
    assert!(observation.first_body_byte_ms.is_some());
    assert_eq!(server.counts(), (1, 1));
    assert_eq!(calls.runs.load(Ordering::SeqCst), 0);
    assert!(calls.initial.lock().await.is_empty());
}

#[tokio::test]
async fn h1_only_alpn_and_tls_handshake_cut_fall_back_once_then_remember() {
    for (h1_only, cut) in [(true, false), (false, true)] {
        let calls = Arc::new(H1Calls::default());
        let server = LoopbackTls::start(
            h1_only,
            cut,
            {
                let calls = calls.clone();
                move |socket| h1(socket, calls.clone(), 200)
            },
            |_| async { panic!("no H2 POST after negotiation failed") },
        )
        .await;
        let bus = Arc::new(EventBus::new(32));
        let mut events = bus.subscribe();
        for reason in [
            CursorRunSseReason::Unsupported,
            CursorRunSseReason::Cooldown,
        ] {
            // A new client, not just another conversation on the same client.
            server
                .client(Some(bus.clone()), None)
                .send(&ProviderAuth::new(""), &request())
                .await
                .unwrap();
            let observation = assert_attempt(&mut events, true);
            assert_eq!(observation.http_version, Some(CursorHttpVersion::Http11));
            assert_eq!(observation.transport_path, CursorTransportPath::RunSse);
            assert_eq!(observation.run_sse_reason, Some(reason));
        }
        assert_eq!(server.counts(), (1, 0));
        assert_eq!(calls.runs.load(Ordering::SeqCst), 2);
        assert_eq!(calls.initial.lock().await.len(), 2);
    }
}

#[tokio::test]
async fn h2_explicit_refusal_falls_back_once_even_if_h1_fails() {
    for status in [StatusCode::METHOD_NOT_ALLOWED, StatusCode::NOT_IMPLEMENTED] {
        let calls = Arc::new(H1Calls::default());
        let server = LoopbackTls::start(
            false,
            false,
            {
                let calls = calls.clone();
                move |socket| h1(socket, calls.clone(), 503)
            },
            move |mut incoming| async move {
                incoming.headers(status, true);
                Close::Flush
            },
        )
        .await;
        let bus = Arc::new(EventBus::new(32));
        let mut events = bus.subscribe();
        for reason in [
            CursorRunSseReason::Unsupported,
            CursorRunSseReason::Cooldown,
        ] {
            let error = server
                .client(Some(bus.clone()), None)
                .send(&ProviderAuth::new(""), &request())
                .await
                .unwrap_err();
            assert_eq!(error.status(), Some(503));
            assert_eq!(
                assert_attempt(&mut events, false).run_sse_reason,
                Some(reason)
            );
        }
        assert_eq!(server.counts(), (1, 1));
        assert_eq!(calls.runs.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn h2_disconnect_after_post_and_reset_after_delta_only_affect_next_run() {
    for after_delta in [false, true] {
        let calls = Arc::new(H1Calls::default());
        let (seen, seen_rx) = oneshot::channel();
        let gate = Arc::new(Mutex::new(Some(seen_rx)));
        let server = LoopbackTls::start(
            false,
            false,
            {
                let calls = calls.clone();
                move |socket| h1(socket, calls.clone(), 200)
            },
            move |incoming| {
                let gate = gate.clone();
                async move {
                    if !after_delta {
                        let mut request = RequestFrames::new(incoming.request.into_body());
                        assert!(request.next().await.is_some());
                        return Close::Cut;
                    }
                    let (mut send, _frames) = open_headers(incoming).await;
                    send_data(&mut send, &wire::frame(&text("before reset").0)).await;
                    gate.lock().await.take().unwrap().await.unwrap();
                    send.send_reset(h2::Reason::INTERNAL_ERROR);
                    Close::Flush
                }
            },
        )
        .await;
        let client = server.client(None, None);
        let auth = ProviderAuth::new("");
        let req = request();
        let error = if after_delta {
            let mut stream = client.stream(&auth, &req).await.unwrap();
            assert!(
                matches!(stream.next().await.unwrap().unwrap(), StreamEvent::TextDelta { text } if text == "before reset")
            );
            seen.send(()).unwrap();
            stream.next().await.unwrap().unwrap_err()
        } else {
            client.send(&auth, &req).await.unwrap_err()
        };
        assert!(matches!(error, ProviderError::Transport { .. }));
        assert_eq!(calls.runs.load(Ordering::SeqCst), 0);
        assert!(calls.initial.lock().await.is_empty());
        client.send(&auth, &req).await.unwrap();
        assert_eq!(server.counts(), (1, 1));
        assert_eq!(calls.runs.load(Ordering::SeqCst), 1);
    }
}

#[derive(Clone, Copy)]
enum ResetResponseEnd {
    Trailers(&'static str),
    LastData,
    EmptyData,
    NoHttpEnd,
    NoConnectEnd,
}

async fn reset_peer(
    calls: Arc<H1Calls>,
    response_end: ResetResponseEnd,
    reason: h2::Reason,
) -> LoopbackTls {
    LoopbackTls::buffered_h2(
        move |socket| h1(socket, calls.clone(), 200),
        move |incoming| async move {
            let (mut send, frames) = open_headers(incoming).await;
            let mut ending = wire::frame(&end().0);
            if !matches!(response_end, ResetResponseEnd::NoConnectEnd) {
                ending.extend_from_slice(CONNECT_END);
            }
            if matches!(response_end, ResetResponseEnd::LastData) {
                send.send_data(Bytes::from(ending), true).unwrap();
            } else {
                send_data(&mut send, &ending).await;
                match response_end {
                    ResetResponseEnd::Trailers(status) => {
                        let mut trailers = HeaderMap::new();
                        trailers.insert("grpc-status", status.parse().unwrap());
                        send.send_trailers(trailers).unwrap();
                    }
                    ResetResponseEnd::EmptyData => send.send_data(Bytes::new(), true).unwrap(),
                    _ => {}
                }
            }
            assert!(!frames.recv.is_end_stream(), "request is still open");
            Close::FlushThenReset(send, reason)
        },
    )
    .await
}

#[tokio::test]
async fn h2_no_error_reset_after_successful_trailers_keeps_h2_available() {
    assert_completed_reset(ResetResponseEnd::Trailers("0")).await;
}

#[tokio::test]
async fn h2_no_error_reset_after_last_data_with_end_stream_keeps_h2_available() {
    assert_completed_reset(ResetResponseEnd::LastData).await;
}

#[tokio::test]
async fn h2_no_error_reset_after_empty_data_with_end_stream_keeps_h2_available() {
    assert_completed_reset(ResetResponseEnd::EmptyData).await;
}

#[tokio::test]
async fn h2_no_error_reset_after_connect_end_without_http_end_keeps_h2_available() {
    assert_completed_reset(ResetResponseEnd::NoHttpEnd).await;
}

async fn assert_completed_reset(response_end: ResetResponseEnd) {
    let calls = Arc::new(H1Calls::default());
    let server = reset_peer(calls.clone(), response_end, h2::Reason::NO_ERROR).await;
    let bus = Arc::new(EventBus::new(32));
    let mut events = bus.subscribe();
    let client = server.client(Some(bus), None);
    for _ in 0..2 {
        client
            .send(&ProviderAuth::new(""), &request())
            .await
            .unwrap();
        assert_eq!(
            assert_attempt(&mut events, true).transport_path,
            CursorTransportPath::H2Run
        );
    }
    assert_eq!(server.counts(), (2, 2));
    assert_eq!(calls.runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn h2_no_error_reset_before_connect_end_fails_and_cools_down() {
    assert_failed_reset(ResetResponseEnd::NoConnectEnd, h2::Reason::NO_ERROR).await;
}

#[tokio::test]
async fn h2_internal_error_reset_after_connect_end_fails_and_cools_down() {
    assert_failed_reset(ResetResponseEnd::NoHttpEnd, h2::Reason::INTERNAL_ERROR).await;
}

async fn assert_failed_reset(response_end: ResetResponseEnd, reason: h2::Reason) {
    let calls = Arc::new(H1Calls::default());
    let server = reset_peer(calls.clone(), response_end, reason).await;
    let bus = Arc::new(EventBus::new(32));
    let mut events = bus.subscribe();
    let client = server.client(Some(bus), None);
    let auth = ProviderAuth::new("");
    let request = request();
    assert!(matches!(
        client.send(&auth, &request).await,
        Err(ProviderError::Transport { .. })
    ));
    assert_eq!(
        assert_attempt(&mut events, false).transport_path,
        CursorTransportPath::H2Run
    );
    assert_eq!(calls.runs.load(Ordering::SeqCst), 0, "no same-Run resend");
    client.send(&auth, &request).await.unwrap();
    assert_eq!(
        assert_attempt(&mut events, true).run_sse_reason,
        Some(CursorRunSseReason::Cooldown)
    );
    assert_eq!(server.counts(), (1, 1));
    assert_eq!(calls.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn h2_no_error_reset_does_not_mask_error_trailers_or_latch() {
    let calls = Arc::new(H1Calls::default());
    let server = reset_peer(
        calls.clone(),
        ResetResponseEnd::Trailers("13"),
        h2::Reason::NO_ERROR,
    )
    .await;
    let bus = Arc::new(EventBus::new(32));
    let mut events = bus.subscribe();
    let client = server.client(Some(bus), None);
    for _ in 0..2 {
        assert!(matches!(
            client.send(&ProviderAuth::new(""), &request()).await,
            Err(ProviderError::InvalidSse { .. })
        ));
        assert_eq!(
            assert_attempt(&mut events, false).transport_path,
            CursorTransportPath::H2Run
        );
    }
    assert_eq!(server.counts(), (2, 2));
    assert_eq!(calls.runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn dropping_h2_start_or_stream_closes_peer_without_latching_or_locking_the_conversation() {
    for after_headers in [false, true] {
        let calls = Arc::new(H1Calls::default());
        let (started, wait_started) = oneshot::channel();
        let (closed, wait_closed) = oneshot::channel();
        let signals = Arc::new(Mutex::new(Some((started, closed))));
        let server = LoopbackTls::start(
            false,
            false,
            {
                let calls = calls.clone();
                move |socket| h1(socket, calls.clone(), 200)
            },
            move |mut incoming| {
                let signals = signals.clone();
                async move {
                    let signals = signals.lock().await.take();
                    if let Some((started, closed)) = signals {
                        let mut frames = RequestFrames::new(incoming.request.into_body());
                        assert!(frames.next().await.is_some());
                        let _send = if after_headers {
                            let mut send = incoming
                                .respond
                                .send_response(http::Response::new(()), false)
                                .unwrap();
                            send_data(&mut send, &wire::frame(&text("before drop").0)).await;
                            Some(send)
                        } else {
                            None
                        };
                        started.send(()).unwrap();
                        loop {
                            match frames.recv.data().await {
                                Some(Ok(bytes)) => frames
                                    .recv
                                    .flow_control()
                                    .release_capacity(bytes.len())
                                    .unwrap(),
                                Some(Err(error)) => {
                                    assert!(
                                        error.is_io() || error.reason() == Some(h2::Reason::CANCEL)
                                    );
                                    break;
                                }
                                None => panic!(
                                    "cancellation must not look like a normal request END_STREAM"
                                ),
                            }
                        }
                        closed.send(()).unwrap();
                    } else {
                        let mut io = incoming.split();
                        assert!(io.recv.next().await.is_some());
                        let mut ending = wire::frame(&end().0);
                        ending.extend_from_slice(CONNECT_END);
                        send_data(&mut io.send, &ending).await;
                        assert!(io.recv.next().await.is_none());
                        io.send.send_data(Bytes::new(), true).unwrap();
                    }
                    Close::Flush
                }
            },
        )
        .await;
        let client = server.client(None, None);
        let auth = ProviderAuth::new("");
        let req = request();
        if after_headers {
            let mut stream = client.stream(&auth, &req).await.unwrap();
            wait_started.await.unwrap();
            assert!(matches!(
                stream.next().await.unwrap().unwrap(),
                StreamEvent::TextDelta { .. }
            ));
            drop(stream);
        } else {
            let start = std::pin::pin!(client.stream(&auth, &req));
            tokio::select! {
                _ = start => panic!("request is still waiting for response headers"),
                started = wait_started => started.unwrap(),
            }
        }
        wait_closed.await.unwrap();
        client.send(&auth, &req).await.unwrap();
        assert_eq!(server.counts(), (2, 2));
        assert_eq!(calls.runs.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn other_statuses_and_certificate_errors_do_not_fall_back_or_latch() {
    for status in [401, 403, 404, 429, 503] {
        let calls = Arc::new(H1Calls::default());
        let server = LoopbackTls::start(
            false,
            false,
            {
                let calls = calls.clone();
                move |socket| h1(socket, calls.clone(), 200)
            },
            move |mut incoming| async move {
                incoming.headers(StatusCode::from_u16(status).unwrap(), true);
                Close::Flush
            },
        )
        .await;
        let mut client = server.client(None, None);
        let auth = ProviderAuth::new("");
        let req = request();
        let trust = client.h2_tls.replace(transport::http2::tls_config(
            tokio_rustls::rustls::RootCertStore::empty(),
        ));
        assert!(
            matches!(client.send(&auth, &req).await, Err(ProviderError::Transport { message }) if message.contains("certificate"))
        );
        client.h2_tls = trust;
        for _ in 0..2 {
            assert_eq!(
                client.send(&auth, &req).await.unwrap_err().status(),
                Some(status)
            );
        }
        assert_eq!(server.counts(), (3, 2));
        assert_eq!(calls.runs.load(Ordering::SeqCst), 0);
        assert!(calls.initial.lock().await.is_empty());
    }
}

#[tokio::test]
async fn h2_trailers_connect_errors_and_bad_frames_never_report_success_or_latch() {
    let calls = Arc::new(H1Calls::default());
    let round = Arc::new(AtomicUsize::new(0));
    let server = LoopbackTls::start(
        false,
        false,
        {
            let calls = calls.clone();
            move |socket| h1(socket, calls.clone(), 200)
        },
        move |incoming| {
            let round = round.fetch_add(1, Ordering::SeqCst);
            async move {
                let (mut send, mut frames) = open_headers(incoming).await;
                match round {
                    0 => {
                        let mut data = wire::frame(&end().0);
                        data.extend_from_slice(CONNECT_END);
                        send_data(&mut send, &data).await;
                        assert!(frames.next().await.is_none());
                        let mut trailers = HeaderMap::new();
                        trailers.insert("grpc-status", "13".parse().unwrap());
                        send.send_trailers(trailers).unwrap();
                    }
                    1 => {
                        let mut data = wire::frame(
                            br#"{"error":{"code":"permission_denied","message":"rejected"}}"#,
                        );
                        data[0] = 2;
                        send_data(&mut send, &data).await;
                    }
                    2 => send_data(&mut send, &[1, 0, 0, 0, 0]).await,
                    _ => panic!("no extra POST"),
                }
                Close::Flush
            }
        },
    )
    .await;
    let bus = Arc::new(EventBus::new(32));
    let mut events = bus.subscribe();
    let client = server.client(Some(bus), None);
    let auth = ProviderAuth::new("");
    let req = request();
    for status in [None, Some(403), None] {
        assert_eq!(client.send(&auth, &req).await.unwrap_err().status(), status);
        assert_eq!(
            assert_attempt(&mut events, false).transport_path,
            CursorTransportPath::H2Run
        );
    }
    assert_eq!(server.counts(), (3, 3));
    assert_eq!(calls.runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn https_proxy_uses_run_sse_without_dialing_h2() {
    let calls = Arc::new(H1Calls::default());
    let server = LoopbackTls::start(
        false,
        false,
        {
            let calls = calls.clone();
            move |socket| h1(socket, calls.clone(), 200)
        },
        |_| async { panic!("proxy-selected endpoint must not use H2") },
    )
    .await;
    let dst: reqwest::Url = server.url.parse().unwrap();
    let authority = format!("{}:{}", dst.host_str().unwrap(), dst.port().unwrap());
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let tunnels = Arc::new(AtomicUsize::new(0));
    let accepted = tunnels.clone();
    let mut task = JoinSet::new();
    task.spawn(async move {
        let mut sockets = JoinSet::new();
        loop {
            tokio::select! {
                socket = proxy.accept() => {
                    let (mut tcp, _) = socket.unwrap();
                    let authority = authority.clone();
                    let accepted = accepted.clone();
                    sockets.spawn(async move {
                        let mut header = Vec::new();
                        while !header.ends_with(b"\r\n\r\n") {
                            header.push(tcp.read_u8().await.unwrap());
                            assert!(header.len() < 8192);
                        }
                        assert!(header.starts_with(format!("CONNECT {authority} HTTP/1.1\r\n").as_bytes()));
                        accepted.fetch_add(1, Ordering::SeqCst);
                        let mut peer = TcpStream::connect(authority).await.unwrap();
                        tcp.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await.unwrap();
                        let _ = tokio::io::copy_bidirectional(&mut tcp, &mut peer).await;
                    });
                },
                exit = sockets.join_next(), if !sockets.is_empty() => exit.unwrap().unwrap(),
            }
        }
    });
    let bus = Arc::new(EventBus::new(32));
    let mut events = bus.subscribe();
    server
        .client(Some(bus), Some(&proxy_url))
        .send(&ProviderAuth::new(""), &request())
        .await
        .unwrap();
    assert_eq!(
        assert_attempt(&mut events, true).run_sse_reason,
        Some(CursorRunSseReason::Proxy)
    );
    assert_eq!(calls.runs.load(Ordering::SeqCst), 1);
    assert_eq!(server.counts(), (0, 0));
    assert!(tunnels.load(Ordering::SeqCst) > 0);
}
