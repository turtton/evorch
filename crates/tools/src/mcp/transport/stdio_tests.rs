//! Order the reader, cancellation and write completion explicitly. The
//! server may see a whole request while the client is still flushing.
use super::*;
use std::pin::pin;

fn initialize(
    issued: bool,
) -> (
    Session,
    oneshot::Receiver<Result<McpResponseEnvelope, McpErrorKind>>,
) {
    let (reply, response) = oneshot::channel();
    let pending = Pending {
        context: CancelRequest {
            id: RpcId::Number(1),
            era: ProtocolEra::Legacy,
            transport: TransportKind::Stdio,
            phase: RequestPhase::Initialize,
            issued,
            in_flight: true,
        },
        call: false,
        reply,
        frames: Vec::new(),
        bytes: 0,
        count: 0,
    };
    let session = Session {
        writer: Mutex::new(None),
        call: Mutex::new(()),
        cancellation: Mutex::new(()),
        pending: SyncMutex::new(Some(pending)),
        legacy: AtomicBool::new(true),
        stop: CancelContext::default(),
        done: watch::channel(None).1,
        write_timeout: Duration::from_secs(1),
        owner_cancel: CancelContext::default(),
    };
    (session, response)
}

#[tokio::test]
async fn cancelled_initialize_waits_for_the_reply_despite_a_stopped_writer() {
    let (session, response) = initialize(true);
    let (claimed, flushed) = session.begin_cancel(None).await;
    flushed.unwrap();
    assert!(session.stop.is_cancelled());
    let claimed = claimed.unwrap();
    let mut finish = pin!(session.finish_request(Err(McpErrorKind::Transport), response));
    assert!(futures_util::poll!(&mut finish).is_pending());
    claimed.reply.send(Err(McpErrorKind::Cancelled)).unwrap();
    assert_eq!(finish.await.unwrap_err(), McpErrorKind::Cancelled);
}

#[tokio::test]
async fn no_claim_or_an_abandoned_claim_keeps_the_write_error() {
    for abandoned in [false, true] {
        let (session, response) = initialize(true);
        if abandoned {
            session.pending().take();
        }
        let result = session.finish_request(Err(McpErrorKind::Timeout), response);
        assert!(matches!(
            futures_util::poll!(pin!(result)),
            std::task::Poll::Ready(Err(McpErrorKind::Timeout))
        ));
    }
    let (session, response) = initialize(true);
    session.fail(McpErrorKind::Transport);
    assert_eq!(
        session
            .finish_request(Err(McpErrorKind::Timeout), response)
            .await
            .unwrap_err(),
        McpErrorKind::Transport
    );
}

#[tokio::test]
async fn only_an_issued_request_can_receive_a_response_and_failed_flush_prevents_reuse() {
    let (session, response) = initialize(false);
    let line = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n";
    read_stdout(&line[..], &session).await.unwrap();
    session
        .pending()
        .as_mut()
        .expect("early reply was ignored")
        .context
        .issued = true;
    read_stdout(&line[..], &session).await.unwrap();
    let result = session
        .finish_request(Err(McpErrorKind::Transport), response)
        .await
        .unwrap();
    assert_eq!(result.frames().len(), 1);
    assert!(session.stop.is_cancelled());
}

#[tokio::test]
async fn framing_errors_win_over_a_stopped_writer_on_either_side_of_exit() {
    use McpErrorKind::{LimitExceeded, Protocol, Transport};
    for (bytes, kind) in [
        (b"not-json\n".to_vec(), Protocol),
        (b"partial".to_vec(), Protocol),
        (vec![b'x'; MAX_FRAME_BYTES + 1], LimitExceeded),
    ] {
        for exit_first in [false, true] {
            for call in [false, true] {
                let (session, response) = initialize(true);
                session.pending().as_mut().unwrap().call = call;
                let mut finish = pin!(session.finish_request(Err(Transport), response));
                if exit_first {
                    session.stop.cancel();
                    assert!(futures_util::poll!(&mut finish).is_pending());
                }
                assert_eq!(read_stdout(&bytes[..], &session).await, Err(kind));
                assert!(session.pending().is_none());
                session.fail(Transport);
                assert_eq!(finish.await.unwrap_err(), kind);
                assert!(session.stop.is_cancelled());
            }
        }
    }
}

#[tokio::test]
async fn broken_input_drains_a_final_response_or_reports_an_unresolved_call() {
    use McpErrorKind::{OutcomeUnknown, Transport};
    let line = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n";
    for bytes in [&line[..], &[]] {
        let (session, response) = initialize(true);
        session.pending().as_mut().unwrap().call = true;
        let mut finish = pin!(session.finish_request(Err(Transport), response));
        assert!(futures_util::poll!(&mut finish).is_pending());
        assert!(session.stop.is_cancelled());
        read_stdout(bytes, &session).await.unwrap();
        session.fail(Transport);
        if bytes.is_empty() {
            assert_eq!(finish.await.unwrap_err(), OutcomeUnknown);
        } else {
            assert_eq!(finish.await.unwrap().frames().len(), 1);
        }
    }
}

#[tokio::test]
async fn a_framing_error_cannot_take_the_cancellation_reply() {
    let (session, response) = initialize(true);
    let pending = session.begin_cancel(None).await.0.unwrap();
    assert_eq!(
        read_stdout(&b"broken\n"[..], &session).await,
        Err(McpErrorKind::Protocol)
    );
    let mut finish = pin!(session.finish_request(Err(McpErrorKind::Transport), response));
    assert!(futures_util::poll!(&mut finish).is_pending());
    pending.reply.send(Err(McpErrorKind::Cancelled)).unwrap();
    assert_eq!(finish.await.unwrap_err(), McpErrorKind::Cancelled);
}

#[tokio::test]
async fn unissued_write_error_does_not_wait_for_a_reader() {
    let (session, response) = initialize(false);
    let result = session.finish_request(Err(McpErrorKind::Transport), response);
    assert!(matches!(
        futures_util::poll!(pin!(result)),
        std::task::Poll::Ready(Err(McpErrorKind::Transport))
    ));
    assert!(session.pending().is_none());
}
