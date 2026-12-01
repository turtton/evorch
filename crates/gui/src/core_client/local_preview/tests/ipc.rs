use super::*;
use renderer_ipc::{
    Ack, FrameMeta, Outcome, PROTOCOL_VERSION, Reply, Request, RequestFrame, ResponseFrame,
    codec::{
        ACK_LIMITS, CONTROL_LIMITS, CodecError, FRAME_LIMITS, Kind, read_message, write_message,
    },
};
use std::{os::unix::net::UnixStream, sync::mpsc::channel};

pub(super) fn peer(serve: impl FnOnce(UnixStream, UnixStream) + Send + 'static) -> Launcher {
    let serve = Mutex::new(Some(serve));
    Launcher::Peer(Box::new(move |control, frames| {
        let serve = serve.lock().unwrap().take().expect("one test generation");
        thread::spawn(move || serve(control, frames))
    }))
}

pub(super) fn request(control: &UnixStream) -> Option<RequestFrame> {
    match read_message(control, CONTROL_LIMITS, Vec::new(), Duration::MAX) {
        Ok(message) => {
            assert_eq!(message.kind, Kind::Request);
            Some(serde_json::from_slice(&message.meta).unwrap())
        }
        Err(CodecError::Closed) => None,
        Err(error) => panic!("{error}"),
    }
}

fn respond(control: &UnixStream, req: RequestFrame, reply: Reply) {
    send_outcome(control, req, Outcome::Ok { reply });
}

fn send_outcome(control: &UnixStream, req: RequestFrame, outcome: Outcome) {
    let response = ResponseFrame {
        generation: req.generation,
        id: req.id,
        outcome,
    };
    write_message(
        control,
        Kind::Response,
        &serde_json::to_vec(&response).unwrap(),
        &[],
        CONTROL_LIMITS,
    )
    .unwrap();
}

#[test]
fn failed_resize_does_not_overtake_another_tabs_streaming_disable() {
    let (held, entered) = channel();
    let (release, released) = channel();
    let (observed, order_checked) = channel();
    let dir = tempfile::tempdir().unwrap();
    let (owner, events) = local_owner(
        dir.path(),
        peer(move |control, frames| {
            let hello = request(&control).unwrap();
            let generation = hello.generation;
            answer_hello(&control, hello);
            let streaming = answer_open(&control);
            let resizing = answer_open(&control);
            let enable = request(&control).unwrap();
            assert!(
                matches!(enable.request, Request::SetStreaming { tab, enabled: true } if tab == streaming)
            );
            respond(&control, enable, Reply::Done);
            publish(&frames, generation, streaming, 1);
            let resize = request(&control).unwrap();
            assert!(matches!(resize.request, Request::Resize { tab, .. } if tab == resizing));
            held.send(()).unwrap();
            released.recv().unwrap();
            send_outcome(
                &control,
                resize,
                Outcome::Err {
                    error: renderer_ipc::RemoteError::invalid("test resize failure"),
                },
            );
            let disable = request(&control).unwrap();
            assert!(
                matches!(disable.request, Request::SetStreaming { tab, enabled: false } if tab == streaming)
            );
            respond(&control, disable, Reply::Done);
            let close = request(&control).unwrap();
            assert!(
                matches!(close.request, Request::CloseSession { session } if session == SessionId(resizing.0))
            );
            observed.send(()).unwrap();
            assert!(request(&control).is_none());
        }),
    );
    let streaming = owner.open(SCOPE, page(b"streaming")).unwrap();
    ready(&streaming, &events);
    let resizing = owner.open(SCOPE, page(b"resizing")).unwrap();
    ready(&resizing, &events);
    streaming.set_visible(true);
    next(&events, || streaming.take_frame());
    resizing.resize(Viewport {
        width: 200,
        height: 100,
    });
    entered.recv().unwrap();
    streaming.set_visible(false);
    release.send(()).unwrap();
    order_checked.recv().unwrap();
    assert!(matches!(
        resizing.status(),
        Status::Ended(Error::Ipc(ClientError::Remote(error))) if error.message == "test resize failure"
    ));
    owner.shutdown().join().unwrap();
}

pub(super) fn answer_hello(control: &UnixStream, hello: RequestFrame) {
    respond(
        control,
        hello,
        Reply::Hello {
            protocol: PROTOCOL_VERSION,
            helper: "test".into(),
        },
    );
}

pub(super) fn answer_open(control: &UnixStream) -> TabId {
    let req = request(control).unwrap();
    let Request::OpenArtifact(open) = &req.request else {
        panic!("expected Open, got {:?}", req.request)
    };
    let (tab, viewport) = (open.tab, open.viewport);
    respond(control, req, Reply::Opened { tab, viewport });
    tab
}

fn publish(frames: &UnixStream, generation: RendererGeneration, tab: TabId, seq: u64) {
    let meta = FrameMeta {
        generation,
        tab,
        seq,
        width: 1,
        height: 1,
    };
    write_message(
        frames,
        Kind::Frame,
        &serde_json::to_vec(&meta).unwrap(),
        &[0, 0, 0, 255],
        FRAME_LIMITS,
    )
    .unwrap();
    let ack = read_message(frames, ACK_LIMITS, Vec::new(), Duration::MAX).unwrap();
    assert_eq!(ack.kind, Kind::Ack);
    assert_eq!(serde_json::from_slice::<Ack>(&ack.meta).unwrap().seq, seq);
}

#[test]
fn gui_shutdown_starts_before_hello_or_capture_can_reply() {
    for hello_held in [true, false] {
        let (held, entered) = channel();
        let (eof, stopped) = channel();
        let (release, released) = channel();
        let dir = tempfile::tempdir().unwrap();
        let (owner, events) = local_owner(
            dir.path(),
            peer(move |control, _frames| {
                let hello = request(&control).unwrap();
                assert!(matches!(hello.request, Request::Hello { .. }));
                if !hello_held {
                    answer_hello(&control, hello);
                    let tab = answer_open(&control);
                    assert!(
                        matches!(request(&control).unwrap().request, Request::Capture { tab: id, .. } if id == tab)
                    );
                }
                held.send(()).unwrap();
                // Withhold the reply. The peer must see EOF before the test
                // allows it to finish, not as a side effect of normal retirement.
                assert!(request(&control).is_none());
                eof.send(()).unwrap();
                released.recv().unwrap();
            }),
        );
        let tab = owner.open(SCOPE, page(b"preview")).unwrap();
        if !hello_held {
            ready(&tab, &events);
            assert!(tab.request(Action::Capture {
                timeout_ms: renderer_ipc::MAX_TIMEOUT_MS
            }));
        }
        entered.recv().unwrap();
        let join = owner.shutdown();
        stopped.recv().unwrap();
        assert!(matches!(tab.status(), Status::Ended(Error::Cancelled)));
        release.send(()).unwrap();
        join.join().unwrap();
    }
}

#[test]
fn hide_and_close_drop_frames_during_capture_and_prioritize_stopping_the_stream() {
    for close in [false, true] {
        let (held, entered) = channel();
        let (emit, emit_frame) = channel();
        let (sent, frame_acked) = channel();
        let (release, released) = channel();
        let (observed, first_after_capture) = channel();
        let dir = tempfile::tempdir().unwrap();
        let (owner, events) = local_owner(
            dir.path(),
            peer(move |control, frames| {
                let hello = request(&control).unwrap();
                let generation = hello.generation;
                answer_hello(&control, hello);
                let tab = answer_open(&control);
                let enable = request(&control).unwrap();
                assert!(
                    matches!(enable.request, Request::SetStreaming { tab: id, enabled: true } if id == tab)
                );
                respond(&control, enable, Reply::Done);
                publish(&frames, generation, tab, 1);
                let capture = request(&control).unwrap();
                assert!(matches!(capture.request, Request::Capture { tab: id, .. } if id == tab));
                held.send(()).unwrap();
                emit_frame.recv().unwrap();
                publish(&frames, generation, tab, 2);
                sent.send(()).unwrap();
                released.recv().unwrap();
                respond(&control, capture, Reply::Png);
                let stop = request(&control).unwrap();
                assert!(
                    matches!(stop.request, Request::SetStreaming { tab: id, enabled: false } if id == tab),
                    "first request after Capture: {:?}",
                    stop.request
                );
                respond(&control, stop, Reply::Done);
                // Read the follow-up completely before the test can cut the socket.
                let follow = request(&control).unwrap();
                assert!(
                    if close {
                        matches!(follow.request, Request::CloseSession { .. })
                    } else {
                        matches!(follow.request, Request::Resize { tab: id, .. } if id == tab)
                    },
                    "{:?}",
                    follow.request
                );
                observed.send(()).unwrap();
                assert!(request(&control).is_none());
            }),
        );
        let tab = owner.open(SCOPE, page(b"preview")).unwrap();
        ready(&tab, &events);
        tab.set_visible(true);
        let output = Arc::clone(&tab.output);
        next(&events, || {
            output.lock().unwrap().frame.as_ref().map(|frame| frame.seq)
        });
        assert!(tab.request(Action::Capture {
            timeout_ms: renderer_ipc::MAX_TIMEOUT_MS
        }));
        entered.recv().unwrap();
        // Queue a normal request before invalidating display, not after
        // Capture completes. It must not overtake the stop on the wire.
        let pending = if close {
            let pending = owner.open(SCOPE, page(b"another tab")).unwrap();
            drop(tab);
            pending
        } else {
            tab.resize(Viewport {
                width: 200,
                height: 100,
            });
            tab.set_visible(false);
            tab
        };
        emit.send(()).unwrap();
        frame_acked.recv().unwrap();
        assert!(output.lock().unwrap().frame.is_none());
        release.send(()).unwrap();
        first_after_capture.recv().unwrap();
        assert!(output.lock().unwrap().frame.is_none());
        owner.shutdown().join().unwrap();
        drop(pending);
    }
}
