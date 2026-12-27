//! The exec session against a server played by hand: how a request is answered, what proves
//! an exit, and what the task does with its two directions.
//!
//! Time passes only on a paused clock, and only after the event that the test waits for.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cloud::{
    CloudError, CloudProvider, EnvironmentId, ExecOutcome, ExecSpec, ProbeEvent, SessionKind,
    WsConnect, WsStream,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::support::fly_fake::scripted::{Rig, Writes, rig};
use crate::support::fly_fake::{
    Request, TOKEN, accept_of, binary, close, credentials, exit, frame, http_answer, provider,
    stream_message, switching,
};

const KILL: &[u8] = br#"{"type":"signal","signal":"KILL"}"#;
const NORMAL: [u8; 2] = [0x03, 0xe8];

fn main_event(wanted: ProbeEvent) -> impl Fn(ProbeEvent) -> bool {
    move |event| event == wanted
}

async fn until(rig: &mut Rig, wanted: ProbeEvent) {
    rig.until(SessionKind::Main, main_event(wanted)).await;
}

fn switching_with(request: &Request, headers: &str) -> Vec<u8> {
    let headers = headers.replace("{accept}", &accept_of(request));
    format!("HTTP/1.1 101 Switching Protocols\r\n{headers}\r\n").into_bytes()
}

#[tokio::test]
async fn every_answer_to_the_request_is_classified() {
    const UPGRADE: &str = "Upgrade: websocket\r\n";
    const CONNECTION: &str = "Connection: Upgrade\r\n";
    const ACCEPT: &str = "Sec-WebSocket-Accept: {accept}\r\n";
    let unknown = "OutcomeUnknown { op: Exec }";
    let refused = |status: u16| format!("Provider {{ op: Exec, status: Some({status}) }}");
    let not_found = r#"{"error":{"code":"not_found"}}"#;
    let large = format!(
        r#"{{"pad":"{}","code":"not_found"}}"#,
        "x".repeat(64 * 1024)
    );

    type Answer = Box<dyn Fn(&Request) -> Vec<u8>>;
    let upgrade =
        |headers: String| -> Answer { Box::new(move |request| switching_with(request, &headers)) };
    let status = |status: u16, headers: &'static str, body: String| -> Answer {
        Box::new(move |_| http_answer(status, headers, &body))
    };
    let cases: Vec<(&str, Answer, String)> = vec![
        (
            "no upgrade header",
            upgrade([CONNECTION, ACCEPT].concat()),
            unknown.to_owned(),
        ),
        (
            "no connection header",
            upgrade([UPGRADE, ACCEPT].concat()),
            unknown.to_owned(),
        ),
        (
            "wrong accept",
            upgrade([UPGRADE, CONNECTION, "Sec-WebSocket-Accept: bm90IGl0\r\n"].concat()),
            unknown.to_owned(),
        ),
        (
            "extension",
            upgrade(
                [
                    UPGRADE,
                    CONNECTION,
                    ACCEPT,
                    "Sec-WebSocket-Extensions: permessage-deflate\r\n",
                ]
                .concat(),
            ),
            unknown.to_owned(),
        ),
        (
            "protocol",
            upgrade([UPGRADE, CONNECTION, ACCEPT, "Sec-WebSocket-Protocol: x\r\n"].concat()),
            unknown.to_owned(),
        ),
        (
            "401",
            status(401, "", "{}".to_owned()),
            "Unauthorized { op: Exec }".to_owned(),
        ),
        (
            "403",
            status(403, "", "{}".to_owned()),
            "Unauthorized { op: Exec }".to_owned(),
        ),
        (
            "404 not_found",
            status(404, "", not_found.to_owned()),
            "NotFound { op: Exec }".to_owned(),
        ),
        ("404 other", status(404, "", "{}".to_owned()), refused(404)),
        ("404 too large", status(404, "", large), refused(404)),
        (
            "429",
            status(429, "Retry-After: 5\r\n", "{}".to_owned()),
            "RateLimited { op: Exec, retry_after: Some(5s) }".to_owned(),
        ),
        ("400", status(400, "", "{}".to_owned()), refused(400)),
        ("426", status(426, "", "{}".to_owned()), refused(426)),
        ("409", status(409, "", "{}".to_owned()), refused(409)),
        ("200", status(200, "", "{}".to_owned()), unknown.to_owned()),
        (
            "302",
            status(302, "Location: /x\r\n", String::new()),
            unknown.to_owned(),
        ),
        ("500", status(500, "", "{}".to_owned()), unknown.to_owned()),
        ("503", status(503, "", "{}".to_owned()), unknown.to_owned()),
        (
            "closed before the head",
            Box::new(|_| Vec::new()),
            unknown.to_owned(),
        ),
    ];
    for (name, answer, expected) in cases {
        let mut rig = rig(true);
        let exec = rig.start(ExecSpec::new(["true"]).unwrap());
        let mut session = rig.sessions.recv().await.unwrap();
        let bytes = answer(&session.request);
        session.send(&bytes).await;
        drop(session);
        let error = exec.await.unwrap().unwrap_err();
        assert_eq!(format!("{error:?}"), expected, "{name}");
        // One for the check and one for the command: nothing is sent again.
        assert_eq!(rig.connects(), 2, "{name}");
    }
}

#[tokio::test]
async fn a_server_that_answers_nothing_leaves_the_outcome_unknown() {
    let mut rig = rig(true);
    let exec = rig.start(ExecSpec::new(["true"]).unwrap());
    let session = rig.sessions.recv().await.unwrap();
    tokio::time::pause();
    let started = Instant::now();
    let error = exec.await.unwrap().unwrap_err();
    assert!(
        matches!(error, CloudError::OutcomeUnknown { .. }),
        "{error:?}"
    );
    assert!(started.elapsed() >= Duration::from_secs(59));
    drop(session);
}

/// A connection that fails or never completes.
struct NoConnection {
    hang: bool,
    called: Notify,
}

#[async_trait]
impl WsConnect for NoConnection {
    async fn connect(&self) -> io::Result<Box<dyn WsStream>> {
        self.called.notify_one();
        if self.hang {
            std::future::pending::<()>().await;
        }
        Err(io::ErrorKind::ConnectionRefused.into())
    }
}

#[tokio::test]
async fn a_connection_that_is_not_made_is_unreachable() {
    for hang in [false, true] {
        let connector = Arc::new(NoConnection {
            hang,
            called: Notify::new(),
        });
        let (credentials, _store) = credentials(TOKEN);
        let provider = provider(
            credentials,
            "http://127.0.0.1:9",
            Arc::clone(&connector) as Arc<dyn WsConnect>,
            "/base".into(),
            None,
        );
        let exec = tokio::spawn(async move {
            let spec = ExecSpec::new(["true"]).unwrap();
            provider.exec(&EnvironmentId::new("box"), &spec).await
        });
        connector.called.notified().await;
        if hang {
            tokio::time::pause();
        }
        let error = exec.await.unwrap().unwrap_err();
        assert!(
            matches!(error, CloudError::Unreachable { .. }),
            "{hang}: {error:?}"
        );
    }
}

#[tokio::test]
async fn the_first_message_has_to_be_the_session_info() {
    let info = |json: &str| frame(1, json.as_bytes());
    let long = "x".repeat(129);
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("binary first", stream_message(1, b"x")),
        (
            "another type",
            info(r#"{"type":"exit","session_id":"a","tty":false}"#),
        ),
        (
            "id not a string",
            info(r#"{"type":"session_info","session_id":1,"tty":false}"#),
        ),
        (
            "empty id",
            info(r#"{"type":"session_info","session_id":"","tty":false}"#),
        ),
        (
            "long id",
            info(&format!(
                r#"{{"type":"session_info","session_id":"{long}","tty":false}}"#
            )),
        ),
        (
            "tty",
            info(r#"{"type":"session_info","session_id":"a","tty":true}"#),
        ),
        (
            "no tty",
            info(r#"{"type":"session_info","session_id":"a"}"#),
        ),
        (
            "over 4 KiB",
            info(&format!(
                r#"{{"type":"session_info","session_id":"a","tty":false,"pad":"{}"}}"#,
                "x".repeat(4096)
            )),
        ),
        ("not JSON", info("session_info")),
        ("close", close(1000, b"")),
        ("nothing", Vec::new()),
    ];
    for (name, first) in cases {
        let mut rig = rig(true);
        let exec = rig.start(ExecSpec::new(["true"]).unwrap());
        let mut session = rig.sessions.recv().await.unwrap();
        let mut bytes = switching(&session.request);
        bytes.extend(first);
        session.send(&bytes).await;
        drop(session);
        let error = exec.await.unwrap().unwrap_err();
        assert!(
            matches!(error, CloudError::OutcomeUnknown { .. }),
            "{name}: {error:?}"
        );
        assert_eq!(rig.connects(), 2, "{name}");
    }
}

#[tokio::test]
async fn an_id_that_is_not_a_name_is_refused_before_any_connection() {
    let rig = rig(true);
    for id in ["a/b", "..", "x?y", "", "Upper"] {
        let spec = ExecSpec::new(["true"]).unwrap();
        let error = rig
            .provider
            .exec(&EnvironmentId::new(id), &spec)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                CloudError::InvalidInput {
                    what: "environment id"
                }
            ),
            "{id}: {error:?}"
        );
    }
    assert_eq!(rig.connects(), 0);
}

#[tokio::test]
async fn a_command_that_carries_the_token_or_is_too_long_is_not_sent() {
    let rig = rig(true);
    let specs = [
        ExecSpec::new(["echo", TOKEN]).unwrap(),
        ExecSpec::new(["true"])
            .unwrap()
            .env("GIVEN", format!("x{TOKEN}y"))
            .unwrap(),
        ExecSpec::new(["true".to_owned(), "a".repeat(8 * 1024)]).unwrap(),
    ];
    for spec in specs {
        let error = rig
            .provider
            .exec(&EnvironmentId::new("box"), &spec)
            .await
            .unwrap_err();
        assert!(
            matches!(error, CloudError::InvalidInput { what: "command" }),
            "{error:?}"
        );
    }
    assert_eq!(rig.connects(), 0);
}

/// How an exec ends when the server sends `bytes` after `session_info`, and then closes the
/// connection if `hang_up`; with what reached stdout and whether an exit was accepted.
async fn ending(bytes: Vec<u8>, hang_up: bool) -> (ExecOutcome, Vec<u8>, bool) {
    let mut rig = rig(true);
    let (mut stream, mut session) = rig.open().await;
    let server = tokio::spawn(async move {
        session.send(&bytes).await;
        if !hang_up {
            session.frames().await;
        }
    });
    let mut output = Vec::new();
    stream.stdout.read_to_end(&mut output).await.unwrap();
    let outcome = stream.control.wait().await.unwrap();
    drop(stream);
    server.await.unwrap();
    let mut accepted = false;
    while let Ok(probe) = rig.probe.try_recv() {
        accepted |= probe.session == SessionKind::Main
            && matches!(probe.event, ProbeEvent::ExitAccepted(_));
    }
    (outcome, output, accepted)
}

fn then(mut first: Vec<u8>, second: impl AsRef<[u8]>) -> Vec<u8> {
    first.extend_from_slice(second.as_ref());
    first
}

#[tokio::test]
async fn an_exit_without_a_normal_close_is_not_proven() {
    let exited = || binary(&[3, 7]);
    let cases: Vec<(&str, Vec<u8>, bool)> = vec![
        ("end of stream", exited(), true),
        ("going away", then(exited(), close(1001, b"")), false),
        ("close alone", close(1000, b"exit 0"), false),
        ("token expired", close(1008, b"token expired"), false),
        ("error", close(1011, b"failed"), false),
        ("restarting", close(1012, b"sprite_restarting"), false),
        ("try again", close(1013, b""), false),
        ("short exit", then(binary(&[3]), close(1000, b"")), false),
        (
            "long exit",
            then(binary(&[3, 0, 0]), close(1000, b"")),
            false,
        ),
        (
            "two exits",
            then(then(exited(), exited()), close(1000, b"")),
            false,
        ),
        (
            "stdout after the exit",
            then(then(exited(), stream_message(1, b"x")), close(1000, b"")),
            false,
        ),
        (
            "stderr after the exit",
            then(then(exited(), stream_message(2, b"x")), close(1000, b"")),
            false,
        ),
        (
            "stdin from a server",
            then(stream_message(0, b"x"), exit(0)),
            false,
        ),
        (
            "end of input from a server",
            then(binary(&[4]), exit(0)),
            false,
        ),
        (
            "unknown stream",
            then(stream_message(5, b"x"), exit(0)),
            false,
        ),
        ("empty message", then(binary(&[]), exit(0)), false),
        ("late text", then(frame(1, b"{}"), exit(0)), false),
    ];
    for (name, bytes, hang_up) in cases {
        let (outcome, _, _) = ending(bytes, hang_up).await;
        assert_eq!(outcome, ExecOutcome::TransportEnded, "{name}");
    }
}

#[tokio::test]
async fn a_broken_frame_ends_the_session_without_proof() {
    let mut ping = vec![0x89, 0x7e, 0x00, 0x7e];
    ping.extend([b'p'; 126]);
    let violations: Vec<(&str, Vec<u8>)> = vec![
        ("masked close", vec![0x88, 0x82, 0, 0, 0, 0, 0x03, 0xe8]),
        ("unfinished close", vec![0x08, 0x02, 0x03, 0xe8]),
        ("one byte close", vec![0x88, 0x01, 0x03]),
        ("reason not UTF-8", vec![0x88, 0x04, 0x03, 0xe8, 0xff, 0xfe]),
        ("reserved bit", vec![0xc8, 0x02, 0x03, 0xe8]),
        ("unknown opcode", vec![0x83, 0x00]),
        ("long ping", ping),
        ("unfinished ping", vec![0x09, 0x00]),
        ("long form", vec![0x82, 0x7e, 0x00, 0x02, 0x03, 0x07]),
        ("masked data", vec![0x82, 0x82, 0, 0, 0, 0, 0x01, 0x41]),
        ("continuation of nothing", vec![0x80, 0x01, 0x41]),
    ];
    for (name, violation) in violations {
        // After the exit: the close that would prove it never counts.
        let bytes = then(then(binary(&[3, 7]), &violation), close(1000, b""));
        let (outcome, _, accepted) = ending(bytes, true).await;
        assert_eq!(outcome, ExecOutcome::TransportEnded, "{name} after");
        assert!(accepted, "{name}");
        // Before it: the exit is never taken.
        let (outcome, _, accepted) = ending(then(violation, exit(7)), true).await;
        assert_eq!(outcome, ExecOutcome::TransportEnded, "{name} before");
        assert!(!accepted, "{name}");
    }
    let empty_close = then(binary(&[3, 7]), [0x88, 0x00]);
    assert_eq!(
        ending(empty_close, true).await.0,
        ExecOutcome::TransportEnded
    );
    let unfinished = then(vec![0x02, 0x01, 0x03], close(1000, b""));
    assert_eq!(
        ending(unfinished, true).await.0,
        ExecOutcome::TransportEnded
    );
    let during_a_message = then(then(binary(&[3, 7]), [0x02, 0x01, 0x01]), close(1000, b""));
    assert_eq!(
        ending(during_a_message, true).await.0,
        ExecOutcome::TransportEnded
    );
}

#[tokio::test]
async fn the_proof_of_an_exit_allows_fragments_pings_and_what_follows_the_close() {
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "a fragmented exit",
            then(vec![0x02, 0x01, 0x03, 0x80, 0x01, 0x07], close(1000, b"")),
        ),
        (
            "a ping before the close",
            then(
                then(binary(&[3, 7]), frame(9, b"p")),
                close(1000, b"exit 7"),
            ),
        ),
        ("garbage after the close", then(exit(7), [0xff, 0xff, 0x00])),
        (
            "stderr before the exit",
            then(stream_message(2, b"warn"), exit(7)),
        ),
    ];
    for (name, bytes) in cases {
        let (outcome, output, _) = ending(bytes, false).await;
        assert_eq!(outcome, ExecOutcome::Exited(7), "{name}");
        assert!(output.is_empty(), "{name}");
    }
}

#[tokio::test]
async fn frames_and_messages_hold_at_most_a_mebibyte() {
    let mut header = vec![0x82, 127];
    header.extend_from_slice(&(1024 * 1024 + 1_u64).to_be_bytes());
    assert_eq!(
        ending(header, false).await.0,
        ExecOutcome::TransportEnded,
        "one frame"
    );

    let fragments = |size: usize| {
        let mut first = vec![1];
        first.resize(size, b'a');
        let mut bytes = frame(2, &first);
        // Not final.
        bytes[0] = 0x02;
        let mut second = frame(0, &vec![b'b'; size]);
        second[0] = 0x80;
        then(then(bytes, second), exit(0))
    };
    let (outcome, output, _) = ending(fragments(600 * 1024), false).await;
    assert_eq!(outcome, ExecOutcome::TransportEnded, "two fragments");
    assert!(output.is_empty());
    let (outcome, output, _) = ending(fragments(400 * 1024), false).await;
    assert_eq!(outcome, ExecOutcome::Exited(0));
    assert_eq!(output.len(), 800 * 1024 - 1);
}

#[tokio::test]
async fn a_reported_exit_waits_only_so_long_for_its_close() {
    let mut rig = rig(true);
    let (mut stream, mut session) = rig.open().await;
    session.send(&binary(&[3, 0])).await;
    until(&mut rig, ProbeEvent::ExitAccepted(0)).await;
    tokio::time::pause();
    let started = Instant::now();
    assert_eq!(
        stream.control.wait().await.unwrap(),
        ExecOutcome::TransportEnded
    );
    assert!(started.elapsed() < Duration::from_secs(30));
    drop(session);
}

#[tokio::test]
async fn the_end_of_stdin_is_sent_once_and_the_session_goes_on() {
    for shut_down in [false, true] {
        let mut rig = rig(true);
        let (mut stream, mut session) = rig.open().await;
        let kept = if shut_down {
            stream.stdin.shutdown().await.unwrap();
            Some(stream.stdin)
        } else {
            drop(stream.stdin);
            None
        };
        assert_eq!(session.frame().await.unwrap(), (2, vec![4]));
        session.send(&frame(9, b"still there")).await;
        assert_eq!(
            session.frame().await.unwrap(),
            (10, b"still there".to_vec())
        );
        session.send(&then(stream_message(1, b"x"), exit(0))).await;
        let mut output = Vec::new();
        stream.stdout.read_to_end(&mut output).await.unwrap();
        assert_eq!(output, b"x");
        assert_eq!(stream.control.wait().await.unwrap(), ExecOutcome::Exited(0));
        // The close reply and nothing else: no second end of input and no second pong.
        assert_eq!(session.frames().await, [(8, NORMAL.to_vec())]);
        drop(kept);
    }
}

#[tokio::test]
async fn a_cancel_reaches_a_task_blocked_in_both_directions() {
    const CHUNK: usize = 16 * 1024;
    for by_drop in [false, true] {
        let mut rig = rig(true);
        let (mut stream, mut session) = rig.open().await;
        // The socket takes nothing: the writer cannot pass the frame it starts.
        session.writes.set(Writes::Held);
        stream.stdin.write_all(b"input").await.unwrap();
        session.writes.until_refused().await;
        // Nobody reads stdout: it takes four chunks and no more.
        for _ in 0..6 {
            session.send(&stream_message(1, &[b'x'; CHUNK])).await;
        }
        rig.until(SessionKind::Main, |event| {
            event == ProbeEvent::StdoutWritten(4 * CHUNK as u64)
        })
        .await;
        let refused = session.writes.refused();
        let held = if by_drop {
            drop(stream);
            None
        } else {
            stream.control.kill().unwrap();
            Some(stream)
        };
        until(&mut rig, ProbeEvent::Decided(ExecOutcome::Killed)).await;
        until(&mut rig, ProbeEvent::TaskEnded).await;
        // A kill after an unfinished frame is not attempted.
        assert_eq!(session.writes.refused(), refused, "{by_drop}");
        if let Some(mut stream) = held {
            assert_eq!(stream.control.wait().await.unwrap(), ExecOutcome::Killed);
        }
    }
}

#[tokio::test]
async fn a_failed_write_leaves_the_session_to_be_ended_or_cancelled() {
    for ending in ["cancel", "exit", "silence"] {
        let mut rig = rig(true);
        let (mut stream, mut session) = rig.open().await;
        session.writes.set(Writes::Fail);
        stream.stdin.write_all(b"input").await.unwrap();
        until(&mut rig, ProbeEvent::WriterFailed).await;
        let expected = match ending {
            "cancel" => {
                stream.control.kill().unwrap();
                ExecOutcome::Killed
            }
            "exit" => {
                session.send(&exit(0)).await;
                ExecOutcome::Exited(0)
            }
            _ => {
                tokio::time::pause();
                ExecOutcome::TransportEnded
            }
        };
        let started = Instant::now();
        assert_eq!(stream.control.wait().await.unwrap(), expected, "{ending}");
        assert!(started.elapsed() < Duration::from_secs(30), "{ending}");
        until(&mut rig, ProbeEvent::TaskEnded).await;
    }
}

#[tokio::test]
async fn the_outcome_does_not_wait_for_the_close_reply() {
    let mut rig = rig(true);
    let (mut stream, mut session) = rig.open().await;
    session.writes.set(Writes::Held);
    stream.stdin.write_all(b"input").await.unwrap();
    session.writes.until_refused().await;
    session.send(&exit(7)).await;
    // The gate is still closed.
    assert_eq!(stream.control.wait().await.unwrap(), ExecOutcome::Exited(7));
    tokio::time::pause();
    let started = Instant::now();
    until(&mut rig, ProbeEvent::TaskEnded).await;
    // The reply is given two seconds, which the timer rounds up to the next millisecond.
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn an_idle_kill_sends_the_signal_and_then_the_close() {
    let mut rig = rig(true);
    let (mut stream, mut session) = rig.open().await;
    until(&mut rig, ProbeEvent::AwaitingSocket).await;
    stream.control.kill().unwrap();
    assert_eq!(stream.control.wait().await.unwrap(), ExecOutcome::Killed);
    assert_eq!(
        session.frames().await,
        [(1, KILL.to_vec()), (8, NORMAL.to_vec())]
    );
}

#[tokio::test]
async fn a_quiet_session_is_pinged_and_then_given_up() {
    let mut rig = rig(true);
    let (mut stream, mut session) = rig.open().await;
    until(&mut rig, ProbeEvent::AwaitingSocket).await;
    tokio::time::pause();
    let started = Instant::now();
    assert_eq!(session.frame().await.unwrap(), (9, Vec::new()));
    assert!(started.elapsed() >= Duration::from_secs(29));
    assert_eq!(
        stream.control.wait().await.unwrap(),
        ExecOutcome::TransportEnded
    );
    assert!(started.elapsed() >= Duration::from_secs(89));
}

#[tokio::test]
async fn only_the_latest_ping_is_answered_after_a_blocked_write() {
    let mut rig = rig(true);
    let (mut stream, mut session) = rig.open().await;
    session.writes.set(Writes::Held);
    stream.stdin.write_all(b"x").await.unwrap();
    session.writes.until_refused().await;
    for payload in [b"1", b"2", b"3"] {
        session.send(&frame(9, payload)).await;
    }
    // Waiting once before the first ping and once after each.
    for _ in 0..4 {
        until(&mut rig, ProbeEvent::AwaitingSocket).await;
    }
    session.writes.set(Writes::Pass);
    assert_eq!(session.frame().await.unwrap(), (2, vec![0, b'x']));
    assert_eq!(session.frame().await.unwrap(), (10, b"3".to_vec()));
    session.send(&exit(0)).await;
    assert_eq!(stream.control.wait().await.unwrap(), ExecOutcome::Exited(0));
    assert_eq!(session.frames().await, [(8, NORMAL.to_vec())]);
}
