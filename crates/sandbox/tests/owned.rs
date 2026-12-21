#![cfg(target_os = "linux")]
use sandbox::{
    ChildKind, SpawnLedger,
    owned::{OwnedChild, OwnedCommand, OwnedSession},
};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::process::ExitStatusExt,
    process::Stdio,
};
fn command(script: &str) -> OwnedCommand {
    let mut c = OwnedCommand::new("/bin/sh");
    c.args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}
fn line(reader: &mut impl BufRead) -> String {
    let mut s = String::new();
    assert!(reader.read_line(&mut s).unwrap() > 0);
    s.trim().to_owned()
}
fn death(pid: u32) {
    use std::os::fd::AsRawFd;
    let fd = process_guard::pidfd_open(pid as i32).unwrap();
    process_guard::wire::poll(
        &mut [process_guard::wire::fd(fd.as_raw_fd(), libc::POLLIN)],
        None,
    )
    .unwrap();
}
#[test]
fn session_stdio_status_errno_and_target_environment() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = command(
        r#"read value; printf '%s:%s:%s' "$value" "$ONLY" "$PWD"; printf err >&2; exit 37"#,
    );
    c.env_clear().env("ONLY", "target").current_dir(dir.path());
    let result = OwnedSession::spawn(&mut c)
        .unwrap()
        .output(Some(b"hello\n"))
        .unwrap();
    assert_eq!(result.status.code(), Some(37));
    assert_eq!(
        result.stdout,
        format!("hello:target:{}", dir.path().display()).as_bytes()
    );
    assert_eq!(result.stderr, b"err");
    for script in [
        "exit 0",
        "exit 37",
        "kill -TERM $$",
        "kill -KILL $$",
        "ulimit -c 0; kill -ABRT $$",
    ] {
        let expected = std::process::Command::new("/bin/sh")
            .args(["-c", script])
            .status()
            .unwrap();
        let mut child = OwnedSession::spawn(&mut command(script)).unwrap();
        assert_eq!(child.wait().unwrap().into_raw(), expected.into_raw());
        assert_eq!(child.wait().unwrap().into_raw(), expected.into_raw());
    }
    for path in [dir.path().join("missing"), dir.path().join("noexec")] {
        if path.ends_with("noexec") {
            std::fs::write(&path, b"x").unwrap();
        }
        let expected = std::process::Command::new(&path)
            .spawn()
            .unwrap_err()
            .raw_os_error();
        let actual = OwnedSession::spawn(&mut OwnedCommand::new(&path))
            .unwrap_err()
            .raw_os_error();
        assert_eq!(actual, expected);
    }
}
#[test]
fn sync_try_wait_creator_thread_and_drop_are_owned() {
    let mut session = std::thread::spawn(|| {
        OwnedSession::spawn(&mut command("echo READY; read gate; echo DONE; exit 37")).unwrap()
    })
    .join()
    .unwrap();
    let mut stdout = BufReader::new(session.take_stdout().unwrap());
    assert_eq!(line(&mut stdout), "READY");
    assert!(session.try_wait().unwrap().is_none());
    session.take_stdin().unwrap().write_all(b"GO\n").unwrap();
    assert_eq!(line(&mut stdout), "DONE");
    assert_eq!(session.wait().unwrap().code(), Some(37));
    assert_eq!(session.try_wait().unwrap().unwrap().code(), Some(37));
    let mut session = OwnedSession::spawn(&mut command("echo READY; read gate")).unwrap();
    let pid = session.id().unwrap();
    let mut stdout = BufReader::new(session.take_stdout().unwrap());
    assert_eq!(line(&mut stdout), "READY");
    drop(session);
    assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
}
#[tokio::test]
async fn async_cancelled_wait_and_exited_preserve_two_stages() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let mut child = OwnedChild::spawn(&mut command("echo READY; read gate; exit 37")).unwrap();
    let mut stdout = tokio::io::BufReader::new(child.take_stdout().unwrap()).lines();
    assert_eq!(stdout.next_line().await.unwrap().unwrap(), "READY");
    // Poll exactly once; the future must send sticky Wait before yielding.
    {
        let mut wait = Box::pin(child.wait());
        std::future::poll_fn(|cx| {
            assert!(wait.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }
    child
        .take_stdin()
        .unwrap()
        .write_all(b"GO\n")
        .await
        .unwrap();
    assert_eq!(child.wait().await.unwrap().code(), Some(37));
    assert_eq!(child.wait().await.unwrap().code(), Some(37));
    let mut child = OwnedChild::spawn(&mut command("exit 23")).unwrap();
    let pid = child.id().unwrap();
    child.exited().await.unwrap();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    assert!(stat.rsplit_once(") ").unwrap().1.starts_with("Z "));
    assert_eq!(child.wait().await.unwrap().code(), Some(23));
}
#[tokio::test]
async fn ledger_drop_reaper_confirms_target_not_helper_status() {
    use tokio::io::AsyncBufReadExt;
    let ledger = SpawnLedger::new();
    let mut child = ledger
        .admit()
        .unwrap()
        .spawn_owned(
            ChildKind::Eval,
            Some("typed"),
            &mut command("echo READY; read gate"),
        )
        .unwrap();
    let mut out = tokio::io::BufReader::new(child.take_stdout().unwrap()).lines();
    assert_eq!(out.next_line().await.unwrap().unwrap(), "READY");
    assert_eq!(ledger.child_stats().registered, 1);
    let id = ledger.children()[0].id;
    drop(child);
    ledger.reap_child(id).await.unwrap();
    assert_eq!(ledger.child_stats().reaped, 1);
    assert_eq!(ledger.child_stats().unconfirmed, 0);
}
#[tokio::test]
async fn all_kinds_and_unmanaged_have_guard_control() {
    use tokio::io::AsyncBufReadExt;
    for kind in [
        ChildKind::McpStdio,
        ChildKind::SandboxSession,
        ChildKind::PullRequestSource,
        ChildKind::ShellJob,
        ChildKind::Eval,
        ChildKind::Probe,
        ChildKind::Renderer,
        ChildKind::Other,
    ] {
        let ledger = SpawnLedger::new();
        let mut child = ledger
            .admit()
            .unwrap()
            .spawn_owned(kind, None, &mut command("echo READY; read gate"))
            .unwrap();
        let mut out = tokio::io::BufReader::new(child.take_stdout().unwrap()).lines();
        assert_eq!(out.next_line().await.unwrap().unwrap(), "READY");
        assert_eq!(ledger.children()[0].kind, kind);
        ledger.stop_all_children();
        assert_eq!(child.wait().await.unwrap().signal(), Some(libc::SIGKILL));
        ledger.reap_all_children().await.unwrap();
    }
    let mut child = OwnedChild::spawn(&mut command("echo READY; read gate")).unwrap();
    let mut out = tokio::io::BufReader::new(child.take_stdout().unwrap()).lines();
    assert_eq!(out.next_line().await.unwrap().unwrap(), "READY");
    assert_eq!(
        child.kill_and_wait().await.unwrap().signal(),
        Some(libc::SIGKILL)
    );
}
#[tokio::test]
async fn normal_stop_is_term_and_guard_loss_is_unconfirmed() {
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    use tokio::io::AsyncBufReadExt;
    let ledger = SpawnLedger::new();
    let mut child = ledger
        .admit()
        .unwrap()
        .spawn_owned(ChildKind::Eval, None, &mut command("echo READY; read gate"))
        .unwrap();
    let mut out = tokio::io::BufReader::new(child.take_stdout().unwrap()).lines();
    assert_eq!(out.next_line().await.unwrap().unwrap(), "READY");
    ledger.terminate_child(ledger.children()[0].id).unwrap();
    assert_eq!(child.wait().await.unwrap().signal(), Some(libc::SIGTERM));
    // Guard attacks are outside the guarantee: loss must not become cleanup success.
    let mut child = ledger
        .admit()
        .unwrap()
        .spawn_owned(
            ChildKind::Other,
            None,
            &mut command("echo READY; read gate"),
        )
        .unwrap();
    let mut out = tokio::io::BufReader::new(child.take_stdout().unwrap()).lines();
    assert_eq!(out.next_line().await.unwrap().unwrap(), "READY");
    let pid = child.id().unwrap();
    // Keep the read gate closed until the root's death event, independently of
    // the owner below. GuardLost can arrive before the guard's exit delivers
    // PDEATHSIG; dropping the owner must not let stdin EOF win that race.
    let stdin = child.take_stdin().unwrap();
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let guard = status
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();
    assert_eq!(unsafe { libc::kill(guard, libc::SIGKILL) }, 0);
    assert!(
        child
            .wait()
            .await
            .unwrap_err()
            .to_string()
            .contains("GuardLost")
    );
    let id = ledger.children()[0].id;
    drop(child);
    assert!(ledger.reap_child(id).await.is_err());
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (2, 1, 1)
    );
    // Root PDEATHSIG is part of the low-level contract. pidfd is a death event,
    // not a timing assertion; PID 1 reaping is explicitly outside the guarantee.
    death(pid);
    drop(stdin);
    let mut status = 0;
    assert_eq!(
        unsafe { libc::waitpid(pid as i32, &mut status, 0) },
        pid as i32
    );
    assert!(libc::WIFSIGNALED(status));
    assert_eq!(libc::WTERMSIG(status), libc::SIGKILL);
}

#[tokio::test]
async fn root_exit_before_guard_loss_is_still_unconfirmed() {
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let ledger = SpawnLedger::new();
    let mut child = ledger
        .admit()
        .unwrap()
        .spawn_owned(ChildKind::Other, None, &mut command("read gate"))
        .unwrap();
    let pid = child.id().unwrap();
    let guard = guard_of(pid);
    let id = ledger.children()[0].id;

    // The opposite ordering: EOF releases the root, and RootExited confirms
    // its exit before guard loss. No Wait has requested a FinalStatus yet.
    drop(child.take_stdin().unwrap());
    child.exited().await.unwrap();
    assert_eq!(unsafe { libc::kill(guard, libc::SIGKILL) }, 0);
    death(guard as u32);
    assert!(
        child
            .wait()
            .await
            .unwrap_err()
            .to_string()
            .contains("GuardLost")
    );
    drop(child);
    assert!(ledger.reap_child(id).await.is_err());
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (1, 0, 1)
    );

    // Losing the guard cannot change an already-exited root into SIGKILL,
    // nor may its known exit status count as confirmed group cleanup.
    let mut status = 0;
    assert_eq!(
        unsafe { libc::waitpid(pid as i32, &mut status, 0) },
        pid as i32
    );
    assert!(libc::WIFEXITED(status));
    assert_eq!(libc::WEXITSTATUS(status), 1);
}

#[tokio::test]
async fn retired_control_clone_preserves_cached_final() {
    let mut child = OwnedChild::spawn(&mut command("exit 37")).unwrap();
    let group = child.group().clone();
    assert_eq!(child.wait().await.unwrap().code(), Some(37));
    group.terminate().unwrap();
    group.kill().unwrap();
    assert_eq!(child.wait().await.unwrap().code(), Some(37));
    assert!(group.id().is_none());
}
#[test]
fn wrapped_typed_command_and_non_utf8_target_environment() {
    use sandbox::Sandbox;
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let wrapped = sandbox::DirectSandbox::new_unchecked()
        .wrap(sandbox::CommandSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "printf '%s' \"$RAW\"".into()],
            cwd: None,
            extra_env: vec![],
        })
        .unwrap();
    let mut command = wrapped.to_owned_command();
    command
        .env("RAW", OsString::from_vec(vec![b'x', 255]))
        .stdout(Stdio::piped());
    let out = OwnedSession::spawn(&mut command)
        .unwrap()
        .output(None)
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, vec![b'x', 255]);
}

#[tokio::test]
async fn final_drained_by_control_clone_still_confirms_ledger_on_drop() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let ledger = SpawnLedger::new();
    let mut child = ledger
        .admit()
        .unwrap()
        .spawn_owned(
            ChildKind::Other,
            None,
            &mut command("echo READY; read gate; exit 37"),
        )
        .unwrap();
    let id = ledger.children()[0].id;
    let pid = child.id().unwrap();
    let guard = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    let mut lines = tokio::io::BufReader::new(child.take_stdout().unwrap()).lines();
    assert_eq!(lines.next_line().await.unwrap().unwrap(), "READY");
    let group = child.group().clone();
    {
        let mut waiting = Box::pin(child.wait());
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(waiting.as_mut().poll(cx)))
                .await
                .is_pending()
        );
    }
    child
        .take_stdin()
        .unwrap()
        .write_all(b"GO\n")
        .await
        .unwrap();
    death(guard); // helper exit event guarantees its FinalStatus is queued.
    group.terminate().unwrap();
    assert!(group.id().is_none());
    drop(child);
    assert!(ledger.reap_child(id).await.is_ok());
}

fn sandboxed(script: &str) -> sandbox::CommandSpec {
    sandbox::CommandSpec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        extra_env: vec![("SANDBOXED_ONLY".into(), "yes".into())],
    }
}
#[test]
fn spawn_sandboxed_pipes_all_streams_registers_a_session_and_confirms_the_reap() {
    let ledger = SpawnLedger::new();
    let session = OwnedSession::spawn_sandboxed(
        Some(&ledger),
        &sandbox::DirectSandbox::new_unchecked(),
        sandboxed(
            r#"read value; printf '%s:%s' "$value" "$SANDBOXED_ONLY"; printf err >&2; exit 5"#,
        ),
    )
    .unwrap();
    let children = ledger.children();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].kind, ChildKind::SandboxSession);
    let result = session.output(Some(b"in\n")).unwrap();
    assert_eq!(result.status.code(), Some(5));
    assert_eq!(result.stdout, b"in:yes");
    assert_eq!(result.stderr, b"err");
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (1, 1, 0)
    );
}
#[test]
fn spawn_sandboxed_starts_nothing_when_wrapping_is_denied_or_the_fence_is_closed() {
    struct Denied;
    impl sandbox::Sandbox for Denied {
        fn wrap(
            &self,
            _: sandbox::CommandSpec,
        ) -> Result<sandbox::WrappedCommand, sandbox::SandboxError> {
            Err(sandbox::SandboxError::InvalidSpec {
                detail: "denied".into(),
            })
        }
    }
    let ledger = SpawnLedger::new();
    let denied = OwnedSession::spawn_sandboxed(Some(&ledger), &Denied, sandboxed("true"));
    assert!(matches!(
        denied,
        Err(sandbox::SessionError::Sandbox(
            sandbox::SandboxError::InvalidSpec { .. }
        ))
    ));
    ledger.close_fence();
    let fenced = OwnedSession::spawn_sandboxed(
        Some(&ledger),
        &sandbox::DirectSandbox::new_unchecked(),
        sandboxed("true"),
    );
    assert!(matches!(fenced, Err(sandbox::SessionError::Io(_))));
    assert_eq!(ledger.child_stats().registered, 0);
}
#[test]
fn spawn_sandboxed_reports_a_missing_program_as_not_found_and_drop_stops_the_group() {
    let missing = OwnedSession::spawn_sandboxed(
        None,
        &sandbox::DirectSandbox::new_unchecked(),
        sandbox::CommandSpec {
            program: "/nonexistent/session-command".into(),
            args: vec![],
            cwd: None,
            extra_env: vec![],
        },
    );
    assert!(matches!(
        missing,
        Err(sandbox::SessionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound
    ));
    let mut session = OwnedSession::spawn_sandboxed(
        None,
        &sandbox::DirectSandbox::new_unchecked(),
        sandboxed("sleep 600 & echo $!; wait"),
    )
    .unwrap();
    let helper = line(&mut BufReader::new(session.take_stdout().unwrap()));
    let pid: u32 = helper.parse().unwrap();
    let watch = process_guard::pidfd_open(pid as i32).unwrap();
    drop(session);
    {
        use std::os::fd::AsRawFd;
        process_guard::wire::poll(
            &mut [process_guard::wire::fd(watch.as_raw_fd(), libc::POLLIN)],
            None,
        )
        .unwrap();
    }
}

fn survives_its_creator_thread(sandbox: &dyn sandbox::Sandbox, spec: sandbox::CommandSpec) {
    let ledger = SpawnLedger::new();
    let mut session = std::thread::scope(|scope| {
        scope
            .spawn(|| OwnedSession::spawn_sandboxed(Some(&ledger), sandbox, spec).unwrap())
            .join()
            .unwrap()
    });
    let mut stdout = BufReader::new(session.take_stdout().unwrap());
    assert_eq!(line(&mut stdout), "READY");
    assert!(session.try_wait().unwrap().is_none());
    session.take_stdin().unwrap().write_all(b"GO\n").unwrap();
    assert_eq!(session.wait().unwrap().code(), Some(0));
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (1, 1, 0)
    );
}
#[test]
fn a_direct_session_survives_the_retirement_of_the_thread_that_created_it() {
    survives_its_creator_thread(
        &sandbox::DirectSandbox::new_unchecked(),
        sandboxed("echo READY; read gate; exit 0"),
    );
}
#[ignore = "bwrap 実行環境が必要"]
#[test]
fn a_bwrap_session_survives_the_retirement_of_the_thread_that_created_it() {
    let workspace = tempfile::tempdir_in(std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).unwrap();
    let sandbox =
        sandbox::BwrapSandbox::detect(sandbox::SandboxConfig::new(workspace.path().to_path_buf()))
            .expect("bwrap required");
    survives_its_creator_thread(&sandbox, sandboxed("echo READY; read gate; exit 0"));
}

#[test]
fn a_nul_in_any_argument_name_or_path_is_rejected_and_nothing_starts() {
    let ledger = SpawnLedger::new();
    let mut cases: Vec<OwnedCommand> = Vec::new();
    for case in 0..4 {
        let mut c = command("exit 0");
        match case {
            0 => drop(c.arg("a\0b")),
            1 => drop(c.env("K", "v\0")),
            2 => drop(c.env_remove("K\0")),
            _ => drop(c.current_dir("/tmp\0x")),
        }
        cases.push(c);
    }
    cases.push(OwnedCommand::new("/bin/s\0h"));
    for mut c in cases {
        let error = OwnedSession::spawn_owned(Some(&ledger), ChildKind::Other, None, &mut c)
            .expect_err("a NUL must not start the command with a placeholder");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
    assert_eq!(ledger.child_stats().registered, 0);
}

#[tokio::test(flavor = "current_thread")]
async fn spawn_blocking_registers_in_the_ledger_and_reports_launch_failures() {
    let ledger = SpawnLedger::new();
    let mut child = OwnedChild::spawn_blocking(
        Some(ledger.clone()),
        ChildKind::Other,
        Some("blocking".to_owned()),
        command("exit 5"),
    )
    .await
    .unwrap();
    assert_eq!(child.wait().await.unwrap().code(), Some(5));
    drop(child);
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (1, 1, 0)
    );

    let missing = OwnedChild::spawn_blocking(
        Some(ledger.clone()),
        ChildKind::Other,
        None,
        OwnedCommand::new("/nonexistent/program"),
    )
    .await
    .expect_err("a missing program is a launch error");
    assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);

    ledger.close_fence();
    OwnedChild::spawn_blocking(
        Some(ledger.clone()),
        ChildKind::Other,
        None,
        command("exit 0"),
    )
    .await
    .expect_err("a closed fence starts nothing");
    assert_eq!(ledger.child_stats().registered, 1);
}

// Given: a group that was force-killed (control half-closed) / When: a late
// TERM follows, as a supervisor's grace expiry sends after a ledger stop /
// Then: it is a no-op, not a lost transport, and the ledger still confirms.
#[tokio::test]
async fn a_term_after_a_kill_is_not_a_lost_transport() {
    let ledger = SpawnLedger::new();
    let mut child = OwnedChild::spawn_blocking(
        Some(ledger.clone()),
        ChildKind::Other,
        None,
        command("sleep 60"),
    )
    .await
    .unwrap();
    child.group().kill().unwrap();
    child.group().terminate().unwrap();
    child.group().kill().unwrap();
    let status = child.wait().await.unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    drop(child);
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (1, 1, 0)
    );
}

/// The guard helper of an owned target: the target's parent.
fn guard_of(pid: u32) -> i32 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// `/proc` state letter of `pid`.
fn state_of(pid: i32) -> char {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    stat.rsplit_once(") ").unwrap().1.chars().next().unwrap()
}

// Given: a registered target whose guard has not yet acted on a KILL request /
// When: the guard is then really lost (SIGKILL) and a TERM arrives late /
// Then: the late TERM does not turn the loss into a clean stop: wait fails, the
// ledger entry stays unconfirmed, and the target still dies with its guard.
#[tokio::test]
async fn a_guard_lost_after_a_kill_stays_unconfirmed_when_a_term_arrives_late() {
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let ledger = SpawnLedger::new();
    let mut child = OwnedChild::spawn_blocking(
        Some(ledger.clone()),
        ChildKind::Other,
        None,
        command("sleep 60"),
    )
    .await
    .unwrap();
    let pid = child.id().unwrap();
    let id = ledger.children()[0].id;
    let guard = guard_of(pid);
    // Hold the guard so the KILL request is written but never executed. The
    // state letter is the guard's own report that it has stopped.
    assert_eq!(unsafe { libc::kill(guard, libc::SIGSTOP) }, 0);
    while state_of(guard) != 'T' {
        std::thread::yield_now();
    }
    child.group().kill().unwrap();
    assert_eq!(unsafe { libc::kill(guard, libc::SIGKILL) }, 0);

    // The late TERM is a no-op (a KILL is already requested); it must not mask
    // the loss the wait reports.
    child.group().terminate().unwrap();
    assert!(
        child.wait().await.is_err(),
        "a lost guard is never a finished wait"
    );
    drop(child);
    assert!(ledger.reap_child(id).await.is_err());
    let stats = ledger.child_stats();
    assert_eq!((stats.reaped, stats.unconfirmed), (0, 1));

    // The target's root PDEATHSIG still ended it; its parent is now this
    // subreaper, so the reap is ours.
    let mut status = 0;
    assert_eq!(
        unsafe { libc::waitpid(pid as i32, &mut status, 0) },
        pid as i32
    );
    assert_eq!(libc::WTERMSIG(status), libc::SIGKILL);
}

// Given: a command that echoes its input, then leaves a helper holding its
// stdout open as it exits / When: its output is collected / Then: the reads end,
// which they can only once the helper holding the pipes is gone, and the ledger
// saw the leader reaped.
#[test]
fn output_collects_the_streams_and_stops_a_helper_that_holds_the_pipes() {
    let ledger = SpawnLedger::new();
    let mut command = command("cat; echo err >&2; sh -c 'kill -STOP $$' &");
    let session = OwnedSession::spawn_in(
        &ledger.admit().unwrap(),
        ChildKind::Other,
        Some("output-test"),
        &mut command,
    )
    .unwrap();
    assert_eq!(ledger.children().len(), 1);

    let output = session.output(Some(b"hello")).unwrap();

    assert!(output.status.success());
    assert_eq!(output.stdout, b"hello");
    assert_eq!(output.stderr, b"err\n");
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (1, 1, 0)
    );
}

// Given: a session whose leader exits at once and leaves a same-group helper /
// When: only try_wait observes the exit / Then: reaping the leader also stops the
// helper, and the ledger entry is confirmed (the raw session's cleanup, kept).
#[test]
fn try_wait_stops_a_leftover_helper_when_it_reaps_the_leader() {
    use std::os::fd::AsRawFd;
    let ledger = SpawnLedger::new();
    let mut session = OwnedSession::spawn_in(
        &ledger.admit().unwrap(),
        ChildKind::Other,
        Some("try-wait-test"),
        &mut command("sleep 3600 & echo $!; exit 0"),
    )
    .unwrap();
    let mut stdout = BufReader::new(session.take_stdout().unwrap());
    let helper: i32 = line(&mut stdout).parse().unwrap();

    while session.try_wait().unwrap().is_none() {
        std::thread::yield_now();
    }

    // The helper is gone once its pidfd reports death (or it is already reaped).
    if let Ok(fd) = process_guard::pidfd_open(helper) {
        process_guard::wire::poll(
            &mut [process_guard::wire::fd(fd.as_raw_fd(), libc::POLLIN)],
            None,
        )
        .unwrap();
    }
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (1, 1, 0)
    );
}

#[tokio::test]
async fn cancelled_and_expired_pipe_sessions_never_commit_or_register() {
    use sandbox::{CommandSpec, DirectSandbox, Sandbox, exec::ProcessSpec};
    let temp = tempfile::tempdir().unwrap();
    let started = temp.path().join("started");
    let ledger = SpawnLedger::new();
    let plan = || {
        DirectSandbox::new_unchecked()
            .prepare_process(ProcessSpec::LanguageServer(CommandSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "echo started >started".into()],
                cwd: Some(temp.path().to_owned()),
                extra_env: vec![],
            }))
            .unwrap()
    };
    let (stop, cancel) = tokio::sync::watch::channel(true);
    let now = tokio::time::Instant::now();
    let later = now + std::time::Duration::from_secs(60);
    let cancelled = plan()
        .spawn_until(Some(ledger.clone()), &cancel, later)
        .await;
    assert!(matches!(cancelled, Err(e) if e.kind() == std::io::ErrorKind::Interrupted));
    stop.send_replace(false);
    let expired = plan().spawn_until(Some(ledger.clone()), &cancel, now).await;
    assert!(matches!(expired, Err(e) if e.kind() == std::io::ErrorKind::TimedOut));
    drop(stop);
    let abandoned = plan().spawn_until(None, &cancel, later).await;
    assert!(matches!(abandoned, Err(e) if e.kind() == std::io::ErrorKind::Interrupted));
    assert_eq!(ledger.child_stats().registered, 0);
    assert!(!started.exists());
}
