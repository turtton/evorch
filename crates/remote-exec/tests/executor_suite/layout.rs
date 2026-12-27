//! T1 (the layout constants) and T2 (framing and the handshake).

use std::io::{BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use cloud::RelPath;
use remote_exec::layout as paths;
use remote_exec::protocol::{
    CoreFrame, ExecFrame, FatalReason, FrameError, FrameReader, MAX_FRAME, RefusedReason,
    WireResult, decode, encode, is_call_id, read_line,
};
use serde_json::json;

use crate::support::{Client, Env, bundle, id};

#[test]
fn t01_the_layout_is_relative_and_its_entries_do_not_overlap() {
    let directories = [
        paths::SEED_DIR,
        paths::BIN_DIR,
        paths::LEDGER_DIR,
        paths::TMP_DIR,
        paths::OUTPUT_DIR,
        paths::LOG_DIR,
    ];
    let files = [
        paths::ACTIVATION_FILE,
        paths::ACTIVATION_LOG,
        paths::EXECUTOR_LOG,
    ];
    for path in directories
        .iter()
        .chain(&files)
        .chain([&paths::STATE_DIR, &paths::CHECKOUT_DIR])
    {
        RelPath::new(*path).unwrap();
    }
    for (index, directory) in directories.iter().enumerate() {
        assert!(Path::new(directory).starts_with(paths::STATE_DIR));
        for other in &directories[index + 1..] {
            assert!(
                !Path::new(directory).starts_with(other),
                "{directory} {other}"
            );
            assert!(
                !Path::new(other).starts_with(directory),
                "{directory} {other}"
            );
        }
    }
    assert!(!Path::new(paths::CHECKOUT_DIR).starts_with(paths::STATE_DIR));
    assert_eq!(paths::bundle_dir("abc"), ".evorch/bin/abc");
    assert_eq!(
        paths::finish_record_from_checkout("abc"),
        "../.evorch/ledger/abc.result"
    );
}

#[test]
fn t02_lines_are_bounded_and_an_unterminated_line_is_never_a_frame() {
    let mut within = vec![b'a'; 99];
    within.push(b'\n');
    let read = read_line(&mut BufReader::with_capacity(7, within.as_slice()), 100)
        .unwrap()
        .unwrap();
    assert_eq!(read.len(), 99);
    assert!(read.capacity() <= 100, "{}", read.capacity());

    let mut over = vec![b'a'; 100];
    over.push(b'\n');
    assert!(matches!(
        read_line(&mut BufReader::with_capacity(7, over.as_slice()), 100),
        Err(FrameError::TooLong)
    ));
    assert!(matches!(
        read_line(&mut BufReader::new(&b"{\"t\":"[..]), 100),
        Err(FrameError::Unterminated)
    ));
    assert!(
        read_line(&mut BufReader::new(&b""[..]), 100)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn t02_the_async_reader_applies_the_same_rules() {
    let mut reader = FrameReader::new(&b"one\ntwo"[..]);
    assert_eq!(reader.line().await.unwrap().unwrap(), b"one");
    assert!(matches!(reader.line().await, Err(FrameError::Unterminated)));
}

#[test]
fn t02_unknown_frames_and_wrong_types_are_violations() {
    for line in [
        r#"{"t":"reboot"}"#,
        r#"{"t":"query","req":"1","id":"x"}"#,
        r#"[1]"#,
    ] {
        assert!(matches!(
            decode::<CoreFrame>(line.as_bytes()),
            Err(FrameError::Invalid(_))
        ));
    }
    assert!(is_call_id(&id()));
    for bad in [
        "../x",
        "a/b",
        "00000000-0000-1000-8000-000000000000",
        "AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA",
    ] {
        assert!(!is_call_id(bad), "{bad}");
    }
}

#[test]
fn t02_a_frame_is_measured_after_serialisation() {
    // Each quote takes two bytes of JSON.
    let result = WireResult::error("\"".repeat(MAX_FRAME / 2));
    let frame = ExecFrame::State {
        req: 1,
        id: id(),
        state: remote_exec::protocol::State::Finished { result },
    };
    assert!(matches!(encode(&frame), Err(FrameError::TooLong)));
    let line = encode(&ExecFrame::Fatal {
        reason: FatalReason::Io,
    })
    .unwrap();
    assert!(line.ends_with(b"\n"));
}

/// Runs the installed executor without the launcher, with `input` on stdin, to its end.
fn executor(env: &Env, input: &[u8]) -> Vec<ExecFrame> {
    let dir = env.bundle_dir(bundle());
    let mut child = Command::new(dir.join("evorch-tool-executor"))
        .args(["--root", env.root().to_str().unwrap()])
        .args(["--bid", bundle().bid(), "--activation", "absent:0"])
        .env("EVORCH_PROCESS_GUARD_BUNDLE", dir.join("guard-bundle.json"))
        .current_dir(env.checkout())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let mut output = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    child.wait().unwrap();
    output
        .lines()
        .map(|line| decode(line.as_bytes()).unwrap())
        .collect()
}

async fn installed() -> Env {
    let env = Env::new().await;
    env.preinstall(bundle(), &crate::support::guard().manifest);
    std::fs::create_dir_all(env.state_dir().join("log")).unwrap();
    env
}

#[tokio::test]
async fn t02_a_version_mismatch_is_refused_without_taking_the_fence() {
    let env = installed().await;
    let hello = CoreFrame::Hello {
        protocol: "evorch-tool-exec".into(),
        min: 2,
        max: 3,
    };
    let frames = executor(&env, &encode(&hello).unwrap());
    assert!(
        matches!(
            frames.as_slice(),
            [ExecFrame::Refused {
                reason: RefusedReason::Version,
                supported: [1, 1],
                ..
            }]
        ),
        "{frames:?}"
    );
    assert!(!env.ledger_dir().join("fence").exists());
}

#[tokio::test]
async fn t02_an_unterminated_call_is_not_executed() {
    let env = installed().await;
    let call = id();
    let mut input = encode(&CoreFrame::hello()).unwrap();
    let mut frame = encode(&CoreFrame::Call {
        id: call.clone(),
        tool: "shell".into(),
        args: json!({"command": "touch ran"}),
        run_id: "run".into(),
        call_id: "call".into(),
        parent_call_id: None,
    })
    .unwrap();
    frame.pop();
    input.extend(frame);
    let frames = executor(&env, &input);
    assert!(
        matches!(
            frames.as_slice(),
            [
                ExecFrame::Welcome(_),
                ExecFrame::Fatal {
                    reason: FatalReason::Protocol
                }
            ]
        ),
        "{frames:?}"
    );
    assert!(!env.ledger_dir().join(format!("{call}.start")).exists());
    assert!(!env.checkout().join("ran").exists());
}

#[tokio::test]
async fn t02_an_unknown_frame_ends_the_connection() {
    let env = Env::new().await;
    let client: Client = env.client().await;
    let (mut stdin, mut frames, mut control) = client.conn.into_parts();
    tokio::io::AsyncWriteExt::write_all(&mut stdin, b"{\"t\":\"reboot\"}\n")
        .await
        .unwrap();
    let line = frames.line().await.unwrap().unwrap();
    assert_eq!(
        decode::<ExecFrame>(&line).unwrap(),
        ExecFrame::Fatal {
            reason: FatalReason::Protocol
        }
    );
    assert!(frames.line().await.unwrap().is_none());
    control.wait().await.unwrap();
}

/// The executor stops reading while its answers are queued, so a burst far over its
/// queue is slowed down and still answered.
#[tokio::test]
async fn t02_a_burst_over_the_queue_bound_is_answered_in_full() {
    const SENT: u64 = 5_000;
    let env = Env::new().await;
    let client: Client = env.client().await;
    let (mut stdin, mut frames, mut control) = client.conn.into_parts();
    let call = id();
    let write = async {
        for req in 0..SENT {
            let cancel = CoreFrame::Cancel {
                req,
                id: call.clone(),
            };
            tokio::io::AsyncWriteExt::write_all(&mut stdin, &encode(&cancel).unwrap())
                .await
                .unwrap();
        }
        drop(stdin);
    };
    let read = async {
        let mut answers = 0;
        while let Some(line) = frames.line().await.unwrap() {
            let frame = decode::<ExecFrame>(&line).unwrap();
            assert!(matches!(frame, ExecFrame::CancelAck { .. }), "{frame:?}");
            answers += 1;
        }
        answers
    };
    let ((), answers) = tokio::join!(write, read);
    assert_eq!(answers, SENT);
    control.wait().await.unwrap();
}

#[tokio::test]
async fn t02_without_a_hello_the_executor_exits_while_stdin_stays_open() {
    let env = installed().await;
    // The fault build shortens the deadline; any other build waits the 30 s.
    #[cfg(feature = "fault-injection")]
    env.faults(&json!({"hello_ms": 50}));
    let dir = env.bundle_dir(bundle());
    let mut child = Command::new(dir.join("evorch-tool-executor"))
        .args(["--root", env.root().to_str().unwrap()])
        .args(["--bid", bundle().bid(), "--activation", "absent:0"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take().unwrap();
    assert!(child.wait().unwrap().success());
    drop(stdin);
    assert!(!env.ledger_dir().exists());
}
