#![cfg(all(target_os = "linux", feature = "handoff-test-support"))]
use core_launcher::{
    CoreBinary,
    handoff::{HandoffTarget, ProbeLimits},
};
use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};
fn fixture() -> PathBuf {
    std::env::var_os("CARGO_BIN_EXE_core-handoff-fixture")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let test = std::env::current_exe().unwrap();
            test.parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("core-handoff-fixture")
        })
}
fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}
fn wrapper(dir: &Path, extra: &str, pause: bool) -> PathBuf {
    let path = dir.join("wrapper");
    // makeWrapper-equivalent: add PATH, then exec the final ELF.
    let wait = if pause {
        "if [ \"$1\" != --describe-handoff ]; then printf 'wrapper\\n'; IFS= read -r token; fi\n"
    } else {
        ""
    };
    let bash = std::process::Command::new("bash")
        .args(["-c", "printf '%s' \"$BASH\""])
        .output()
        .unwrap();
    assert!(bash.status.success());
    let bash = String::from_utf8(bash.stdout).unwrap();
    fs::write(
        &path,
        format!(
            "#!{bash}\nexport PATH=/fixture/bin:\"$PATH\"\n{wait}exec -a \"$0\" {} {extra} \"$@\"\n",
            quote(&fixture())
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

// Prevent paused time's automatic advancement while a real OS child works.
// This is event-driven, not a completion timeout; nextest owns hang detection.
struct ClockHold {
    tx: Option<std::sync::mpsc::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}
impl ClockHold {
    async fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let (ready, wait) = tokio::sync::oneshot::channel();
        let task = tokio::task::spawn_blocking(move || {
            ready.send(()).unwrap();
            let _ = rx.recv();
        });
        wait.await.unwrap();
        Self { tx: Some(tx), task }
    }
    async fn finish(mut self) {
        self.tx.take().unwrap().send(()).unwrap();
        self.task.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn probes_same_wrapper_and_rejects_invalid_limits_output_build_and_symlink() {
    let clock = ClockHold::new().await;
    let dir = tempfile::tempdir().unwrap();
    let path = wrapper(dir.path(), "", false);
    let target = HandoffTarget::probe(&path, ProbeLimits::default())
        .await
        .unwrap();
    let d = target.description();
    assert_eq!(d.tool_catalog, "fixture-catalog-v1");
    assert_eq!(d.elf_path, fixture());
    d.require(1, 1, 1, 62, 1, &format!("linux-{}", std::env::consts::ARCH))
        .unwrap();
    for behavior in ["invalid", "large", "wrong-build"] {
        let p = wrapper(dir.path(), &format!("--probe-behavior {behavior}"), false);
        assert!(
            HandoffTarget::probe(&p, ProbeLimits::default())
                .await
                .is_err()
        );
    }
    let p = wrapper(dir.path(), "--probe-behavior old", false);
    let old = HandoffTarget::probe(&p, ProbeLimits::default())
        .await
        .unwrap();
    assert!(
        old.description()
            .require(1, 1, 1, 62, 1, &old.description().platform)
            .is_err()
    );
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&p, &link).unwrap();
    assert!(CoreBinary::explicit(&link).is_err());
    assert!(
        HandoffTarget::probe(&link, ProbeLimits::default())
            .await
            .is_err()
    );
    for limits in [
        ProbeLimits {
            timeout: Duration::ZERO,
            output_bytes: 1,
        },
        ProbeLimits {
            timeout: Duration::from_secs(61),
            output_bytes: 1,
        },
        ProbeLimits {
            timeout: Duration::from_secs(1),
            output_bytes: 0,
        },
        ProbeLimits {
            timeout: Duration::from_secs(1),
            output_bytes: 65537,
        },
    ] {
        assert_eq!(
            HandoffTarget::probe(&p, limits).await.err().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    assert!(target.revalidate().is_err()); // entrypoint overwritten after probe
    clock.finish().await;
}

async fn probe_script_with_paused_host_clock(script: &str, timeout: Duration) -> io::Error {
    let clock = ClockHold::new().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("probe");
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let result = HandoffTarget::probe(
        &path,
        ProbeLimits {
            timeout,
            output_bytes: 4096,
        },
    )
    .await;
    clock.finish().await;
    result.err().expect("probe unexpectedly succeeded")
}

#[tokio::test(start_paused = true)]
async fn supervisor_deadline_is_reported_as_timeout() {
    // The supervisor's whole-millisecond budget is zero, so its deadline is
    // already due. The host clock stays paused; the probe cannot exit on its
    // own and we wait for the actual supervisor to finish.
    let error = probe_script_with_paused_host_clock("kill -STOP $$", Duration::from_nanos(1)).await;
    assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
}

#[tokio::test(start_paused = true)]
async fn probe_exit_124_is_not_reported_as_timeout() {
    let error = probe_script_with_paused_host_clock("exit 124", Duration::from_secs(60)).await;
    assert_eq!(error.kind(), io::ErrorKind::Other, "{error}");
}

enum ProbeEnd {
    Timeout,
    Cancel,
    LeaderExit,
    Drop,
}
async fn probe_cleanup(behavior: &str, end: ProbeEnd) {
    let clock = ClockHold::new().await;
    let dir = test_socket_dir::SocketDir::new();
    let socket = dir.path().join("n");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let dist = tempfile::tempdir().unwrap();
    let path = wrapper(
        dist.path(),
        &format!("--probe-behavior {behavior} --notify {}", quote(&socket)),
        false,
    );
    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        HandoffTarget::probe_cancellable(
            &path,
            ProbeLimits {
                timeout: Duration::from_secs(5),
                output_bytes: 4096,
            },
            async {
                let _ = rx.await;
            },
        )
        .await
    });
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut pids = String::new();
    stream.read_to_string(&mut pids).await.unwrap();
    let expected = match end {
        ProbeEnd::Timeout => {
            tokio::time::advance(Duration::from_secs(5)).await;
            Some(io::ErrorKind::TimedOut)
        }
        ProbeEnd::Cancel => {
            tx.send(()).unwrap();
            Some(io::ErrorKind::Interrupted)
        }
        ProbeEnd::LeaderExit => Some(io::ErrorKind::UnexpectedEof),
        ProbeEnd::Drop => {
            task.abort();
            None
        }
    };
    if let Some(expected) = expected {
        assert_eq!(task.await.unwrap().err().unwrap().kind(), expected);
    } else {
        // Joining cancellation observes the future's Drop cleanup, including
        // the supervisor waiter join, before inspecting any descendant PID.
        assert!(task.await.err().unwrap().is_cancelled());
    }
    for pid in pids.split_whitespace() {
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "unreaped descendant {pid}"
        );
    }
    clock.finish().await;
}
#[tokio::test(start_paused = true)]
async fn timeout_reaps_group_and_grandchildren() {
    probe_cleanup("hang", ProbeEnd::Timeout).await;
}
#[tokio::test(start_paused = true)]
async fn cancellation_reaps_escaped_session_and_its_child() {
    probe_cleanup("escape", ProbeEnd::Cancel).await;
}
#[tokio::test(start_paused = true)]
async fn timeout_reaps_escaped_session_and_its_child() {
    probe_cleanup("escape", ProbeEnd::Timeout).await;
}

#[tokio::test(start_paused = true)]
async fn leader_exit_reaps_escaped_session_and_its_child() {
    probe_cleanup("escape-exit", ProbeEnd::LeaderExit).await;
}

#[tokio::test(start_paused = true)]
async fn dropping_probe_future_reaps_supervisor_and_escaped_descendants() {
    probe_cleanup("escape", ProbeEnd::Drop).await;
}

#[tokio::test]
async fn parent_death_stops_supervisor_and_reaps_escaped_descendants() {
    let dir = test_socket_dir::SocketDir::new();
    let socket = dir.path().join("n");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let dist = tempfile::tempdir().unwrap();
    let path = wrapper(
        dist.path(),
        &format!("--probe-behavior escape --notify {}", quote(&socket)),
        false,
    );
    let mut child = Command::new(fixture())
        .arg("--probe-parent")
        .arg("--target")
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut pids = String::new();
    stream.read_to_string(&mut pids).await.unwrap();
    let supervisor = pids.split_whitespace().next().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{supervisor}\n").as_bytes())
        .await
        .unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        "parent-death-cleaned"
    );
    for pid in pids.split_whitespace() {
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "unreaped descendant {pid}"
        );
    }
}
