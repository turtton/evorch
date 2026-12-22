use std::{
    io::{BufRead as _, BufReader},
    os::fd::IntoRawFd as _,
    os::unix::net::UnixStream,
    path::Path,
    process::Stdio,
    sync::atomic::AtomicI32,
};

use super::*;
use crate::owned::{OwnedChild, OwnedCommand, OwnedSession};

/// Blocks until every process in `pids` has exited, on kqueue process events.
/// A pid that is already gone (or a zombie) counts as exited.
fn wait_until_gone(pids: &[i32]) {
    // SAFETY: a new queue this test owns; events go into stack buffers.
    unsafe {
        let queue = libc::kqueue();
        assert!(queue >= 0, "{}", io::Error::last_os_error());
        let mut watched = 0;
        for &pid in pids {
            let change = libc::kevent {
                ident: pid as usize,
                filter: libc::EVFILT_PROC,
                flags: libc::EV_ADD | libc::EV_ONESHOT,
                fflags: libc::NOTE_EXIT,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            if libc::kevent(queue, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) == 0 {
                watched += 1;
            } else {
                assert_eq!(errno(), libc::ESRCH, "watching {pid}");
            }
        }
        while watched > 0 {
            let mut fired: libc::kevent = std::mem::zeroed();
            match libc::kevent(queue, std::ptr::null(), 0, &mut fired, 1, std::ptr::null()) {
                1 => watched -= 1,
                _ => assert_eq!(errno(), libc::EINTR),
            }
        }
        libc::close(queue);
    }
}

fn alive(pid: i32) -> bool {
    // SAFETY: a null signal only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn shell(script: &str) -> OwnedCommand {
    let mut command = OwnedCommand::new("/bin/sh");
    command
        .args(["-c", script, "sh"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    command
}

/// Starts `command` through the launcher (with `fault`), without a handshake.
fn start(mut command: OwnedCommand, fault: Fault) -> (std::process::Child, Pending) {
    let (mut raw, pending) = prepare_with(&mut command, fault).unwrap();
    (raw.spawn().unwrap(), pending)
}

fn no_stop() -> Arc<AtomicBool> {
    Arc::default()
}

/// An acknowledged launch of `script`, with nothing registered.
fn acknowledged(script: &str) -> (std::process::Child, Control) {
    let (child, pending) = start(shell(script), Fault::None);
    let (control, ()) = pending.handshake(child.id(), no_stop(), || Ok(())).unwrap();
    (child, control)
}

fn first_line(child: &mut std::process::Child) -> String {
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    line.trim().to_owned()
}

fn owned_shell(script: &str) -> OwnedCommand {
    let mut command = OwnedCommand::new("/bin/sh");
    command
        .args(["-c", script, "sh"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

// Given: a target that exits with a code, and one killed by a signal / When: each runs through the
// launcher of a pipe session / Then: the owner receives the target's own status, not the
// launcher's.
#[test]
fn the_target_status_is_forwarded_to_the_owner() {
    let status = OwnedSession::spawn(&mut owned_shell("exit 7"))
        .unwrap()
        .output(None)
        .unwrap()
        .status;
    assert_eq!(status.code(), Some(7));
    let status = OwnedSession::spawn(&mut owned_shell("kill -USR1 $$"))
        .unwrap()
        .output(None)
        .unwrap()
        .status;
    assert_eq!(status.signal(), Some(libc::SIGUSR1));
}

// Given: a Tokio child whose target exits with a code / When: the owner awaits its exit and then
// its status / Then: both resolve on the launcher's report and the status is the target's.
#[tokio::test]
async fn a_tokio_child_resolves_on_the_forwarded_status() {
    let mut child = OwnedChild::spawn(&mut owned_shell("exit 9")).unwrap();
    child.exited().await.unwrap();
    assert_eq!(child.wait().await.unwrap().code(), Some(9));
}

// Given: an owner holding a file opened without close-on-exec and one end of a connected socket
// pair / When: a target lists which of those descriptor numbers it can use / Then: neither reaches
// it, while its standard input (the positive control) does.
#[test]
fn inheritable_descriptors_do_not_reach_the_target() {
    let temp = tempfile::tempdir().unwrap();
    let file = std::fs::File::create(temp.path().join("f"))
        .unwrap()
        .into_raw_fd();
    let (socket, _peer) = UnixStream::pair().unwrap();
    let socket = socket.into_raw_fd();
    for fd in [file, socket] {
        // SAFETY: clears close-on-exec on descriptors this test owns.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }, 0);
    }
    let script = r#"for fd; do if (exec 9<&"$fd") 2>/dev/null; then echo "$fd"; fi; done"#;
    let mut command = owned_shell(script);
    command.args(["0", &file.to_string(), &socket.to_string()]);
    let output = OwnedSession::spawn(&mut command)
        .unwrap()
        .output(None)
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "0\n");
    // SAFETY: closes the descriptors this test opened.
    unsafe {
        libc::close(file);
        libc::close(socket);
    }
}

// Given: a running target / When: the owner terminates the group / Then: the target ends on the
// signal and the launcher, which ignores it, stays to report that.
#[test]
fn a_group_terminate_reaches_the_target_and_the_launcher_reports_it() {
    let mut session = OwnedSession::spawn(&mut owned_shell("echo ready; exec cat")).unwrap();
    let mut ready = String::new();
    BufReader::new(session.take_stdout().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready, "ready\n");
    session.group().terminate().unwrap();
    assert_eq!(session.wait().unwrap().signal(), Some(libc::SIGTERM));
}

// Given: a target with a descendant in its group / When: the owner cancels the run / Then: the
// descendant is gone, while an unrelated process started by the same owner keeps running.
#[test]
fn cancelling_stops_the_group_and_nothing_else() {
    let mut unrelated = Command::new("/usr/bin/tail")
        .args(["-f", "/dev/null"])
        .spawn()
        .unwrap();
    let mut session =
        OwnedSession::spawn(&mut owned_shell("tail -f /dev/null & echo $!; wait")).unwrap();
    let mut line = String::new();
    BufReader::new(session.take_stdout().unwrap())
        .read_line(&mut line)
        .unwrap();
    let descendant: i32 = line.trim().parse().unwrap();
    assert!(alive(descendant));
    assert_eq!(
        session.kill_and_wait().unwrap().signal(),
        Some(libc::SIGKILL)
    );
    wait_until_gone(&[descendant]);
    assert!(unrelated.try_wait().unwrap().is_none());
    unrelated.kill().unwrap();
    unrelated.wait().unwrap();
}

/// A target that would leave `marker` behind if it ever ran.
fn marking(marker: &Path) -> OwnedCommand {
    let mut command = shell(r#"echo ran > "$1""#);
    command.arg(marker);
    command
}

// Given: a launcher that fails before its ready report / When: the owner waits for the report /
// Then: the launch fails, the launcher exits and the target never runs.
#[test]
fn a_launcher_failure_before_ready_runs_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("ran");
    let (mut child, pending) = start(marking(&marker), Fault::ExitBeforeReady);
    let failed = pending
        .handshake(child.id(), no_stop(), || Ok(()))
        .unwrap_err();
    assert!(failed.registered.is_none());
    let error = failed.error;
    assert!(error.to_string().contains("before it was ready"), "{error}");
    assert_eq!(child.wait().unwrap().code(), Some(LAUNCHER_FAILED));
    assert!(!marker.exists());
}

// Given: a launcher that reported ready / When: registration fails, so the owner drops its end
// without acknowledging (the same as an owner that dies in step 2) / Then: the launcher exits on
// end-of-file and the target never runs.
#[test]
fn a_registration_failure_runs_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("ran");
    let (mut child, pending) = start(marking(&marker), Fault::None);
    let failed = pending
        .handshake(child.id(), no_stop(), || -> io::Result<()> {
            Err(io::Error::other("registration refused"))
        })
        .unwrap_err();
    assert_eq!(failed.error.to_string(), "registration refused");
    assert_eq!(child.wait().unwrap().code(), Some(LAUNCHER_FAILED));
    assert!(!marker.exists());
}

// Given: a launcher that reported ready and was registered / When: the commit gate refuses
// before it runs the acknowledgement (a cancel or a deadline) / Then: the refusal is the launch
// error, the registration is handed back as confirmable, and the target never runs.
#[test]
fn a_refused_commit_gate_runs_nothing_and_is_confirmable() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("ran");
    let (mut child, pending) = start(marking(&marker), Fault::None);
    let failed = pending
        .handshake_gated(child.id(), no_stop(), || Ok("registered"), &|_commit| {
            Err(io::ErrorKind::Interrupted.into())
        })
        .unwrap_err();
    assert_eq!(failed.error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(failed.registered, Some("registered"));
    assert!(failed.confirmable);
    assert_eq!(child.wait().unwrap().code(), Some(LAUNCHER_FAILED));
    assert!(!marker.exists());
}

// Given: a launcher that reported ready / When: the commit gate runs the acknowledgement and then
// fails / Then: the target may have been executed, so the failure is not confirmable.
#[test]
fn a_gate_that_fails_after_its_commit_is_unconfirmed() {
    let (mut child, pending) = start(shell("exit 0"), Fault::None);
    let failed = pending
        .handshake_gated(child.id(), no_stop(), || Ok(()), &|commit| {
            commit()?;
            Err(io::Error::other("after the commit"))
        })
        .unwrap_err();
    assert!(!failed.confirmable);
    // SAFETY: stops the group this test started.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    child.wait().unwrap();
}

// Given: an acknowledged launch whose target and a descendant are running / When: the owner's end
// of the control channel closes (the owner died) / Then: the launcher kills the rest of its group
// and exits on its own only once nothing else is in it (ADR 0053 D4): when it is reaped, the
// descendant is already gone.
#[test]
fn owner_loss_while_the_target_runs_kills_the_group() {
    let (mut child, control) = acknowledged("tail -f /dev/null & echo $!; wait");
    let descendant: i32 = first_line(&mut child).parse().unwrap();
    assert!(control.poll().is_none());
    drop(control);
    assert_eq!(child.wait().unwrap().code(), Some(LAUNCHER_FAILED));
    assert!(!running(descendant), "the descendant outlived the launcher");
}

// Given: an acknowledged launch whose target and descendant ignore SIGTERM, recorded for a restart
//        check / When: the owner's end closes / Then: until the launcher exits a restart check
//        finds it running, and once it has exited and is reaped the group is judged gone with no
//        member left, although nothing but the launcher signalled it.
#[test]
fn owner_loss_leaves_a_group_that_a_restart_check_confirms_gone() {
    use crate::group::{Recorded, judge_now, record_now};
    let (mut child, control) = acknowledged(
        "trap '' TERM; sh -c 'trap \"\" TERM; while :; do sleep 1; done' & echo $!; wait",
    );
    let descendant: i32 = first_line(&mut child).parse().unwrap();
    let record = record_now(child.id()).unwrap();
    assert_eq!(judge_now(record), Recorded::LeaderRunning);
    drop(control);
    assert_eq!(child.wait().unwrap().code(), Some(LAUNCHER_FAILED));
    assert!(!running(descendant), "the descendant outlived the launcher");
    assert_eq!(judge_now(record), Recorded::Gone);
}

// Given: an acknowledged launch whose target exited and left a descendant in the group / When: the
// owner received the status and then its end closes before it killed the group (owner death
// between steps 5 and 6) / Then: the launcher, still holding the group, kills what is left and
// exits once it is alone.
#[test]
fn owner_loss_after_the_status_kills_what_is_left() {
    let (mut child, control) = acknowledged("tail -f /dev/null & echo $!; exit 3");
    let descendant: i32 = first_line(&mut child).parse().unwrap();
    let Outcome::Exited(status) = control.wait_blocking() else {
        panic!("no status");
    };
    assert_eq!(status.code(), Some(3));
    assert!(
        child.try_wait().unwrap().is_none(),
        "the launcher must stay"
    );
    assert!(alive(descendant));
    drop(control);
    assert_eq!(child.wait().unwrap().code(), Some(LAUNCHER_FAILED));
    assert!(!running(descendant), "the descendant outlived the launcher");
}

// Given: an acknowledged launch / When: the launcher is killed while the target runs / Then: the
// owner learns that the launch was lost, without a status.
#[test]
fn a_lost_launcher_gives_no_status() {
    let (mut child, control) = acknowledged("echo ready; exec tail -f /dev/null");
    assert_eq!(first_line(&mut child), "ready");
    // SAFETY: kills this test's own child, the launcher, and its group.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    assert_eq!(
        control.wait_blocking(),
        Outcome::Lost {
            stop_requested: false
        }
    );
    child.wait().unwrap();
}

// Given: a target program that does not exist / When: it is launched / Then: the launch itself
// fails with the error of executing it, as a direct spawn would.
#[test]
fn a_target_that_cannot_be_executed_fails_the_launch() {
    let mut command = OwnedCommand::new("/nonexistent/program");
    let error = OwnedSession::spawn(&mut command).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
}

// Given: a running launch whose stdout the owner reads / When: the target exits / Then: the reader
// gets end-of-file before the owner reaps anything, because the launcher holds no standard stream.
#[test]
fn the_launcher_keeps_no_standard_stream_open() {
    use std::io::Read as _;
    let mut session = OwnedSession::spawn(&mut owned_shell("echo out")).unwrap();
    let mut stdout = String::new();
    session
        .take_stdout()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert_eq!(stdout, "out\n");
    assert!(session.wait().unwrap().success());
}

// Given: a registered launch whose target runs / When: only the launcher is killed, by nobody who
// asked the group to stop / Then: the owner still stops the target and reaps the launcher, but the
// wait fails and the ledger keeps the stop unconfirmed, as for a lost guard on Linux.
#[test]
fn a_launcher_lost_without_a_stop_request_is_unconfirmed() {
    let ledger = crate::SpawnLedger::new();
    let mut session = OwnedSession::spawn_owned(
        Some(&ledger),
        crate::ChildKind::Other,
        None,
        &mut owned_shell("echo $$; exec tail -f /dev/null"),
    )
    .unwrap();
    let mut line = String::new();
    BufReader::new(session.take_stdout().unwrap())
        .read_line(&mut line)
        .unwrap();
    let target: i32 = line.trim().parse().unwrap();
    // SAFETY: kills the launcher alone, this test's own grandchild's parent.
    unsafe { libc::kill(session.id().unwrap() as i32, libc::SIGKILL) };
    let error = session.wait().unwrap_err();
    assert!(error.to_string().contains("unconfirmed"), "{error}");
    wait_until_gone(&[target]);
    let stats = ledger.child_stats();
    assert_eq!((stats.registered, stats.unconfirmed), (1, 1), "{stats:?}");
}

// Given: an owner with a `pthread_atfork` child handler that records any fork made by a process
// that is not this owner's direct child / When: a target runs through the launcher / Then: nothing
// is recorded: the launcher is an executed image that spawns the target without forking, so no
// handler of the owner's image runs in the launch path below the owner's own fork.
#[test]
fn the_launch_path_runs_no_atfork_handler_below_the_owner_fork() {
    static OWNER: AtomicI32 = AtomicI32::new(0);
    static MARKER: OnceLock<std::ffi::CString> = OnceLock::new();
    extern "C" fn record() {
        // SAFETY: async-signal-safe calls in a forked child on a static path.
        unsafe {
            let Some(marker) = MARKER.get() else { return };
            if libc::getppid() != OWNER.load(Ordering::Relaxed) {
                let fd = libc::open(
                    marker.as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND,
                    0o600,
                );
                libc::write(fd, b"x".as_ptr().cast(), 1);
                libc::close(fd);
            }
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("forked");
    use std::os::unix::ffi::OsStrExt as _;
    MARKER
        .set(std::ffi::CString::new(marker.as_os_str().as_bytes()).unwrap())
        .unwrap();
    // SAFETY: reads this process's id.
    OWNER.store(unsafe { libc::getpid() }, Ordering::Relaxed);
    // SAFETY: registers a handler that only makes async-signal-safe calls.
    assert_eq!(unsafe { libc::pthread_atfork(None, None, Some(record)) }, 0);
    let output = OwnedSession::spawn(&mut owned_shell("exit 4"))
        .unwrap()
        .output(None)
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    assert!(
        !marker.exists(),
        "a fork below the owner's ran its handlers"
    );
}

// Given: a launch registered in a ledger, through a pipe session and through a Tokio child /
// When: its program does not exist, so the launcher reports the exec error / Then: the launch
// fails with that error, and the ledger confirms the reap of the launcher instead of leaving the
// launch unconfirmed.
#[tokio::test]
async fn an_exec_failure_is_reaped_and_confirmed_in_the_ledger() {
    let ledger = crate::SpawnLedger::new();
    let error = OwnedSession::spawn_owned(
        Some(&ledger),
        crate::ChildKind::Other,
        None,
        &mut OwnedCommand::new("/nonexistent/program"),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
    let mut children = ledger.watch_children();
    let error = ledger
        .admit()
        .unwrap()
        .spawn_owned(
            crate::ChildKind::Other,
            None,
            &mut OwnedCommand::new("/nonexistent/program"),
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
    children
        .wait_for(|activity| activity.live == 0)
        .await
        .unwrap();
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (2, 2, 0),
        "{stats:?}"
    );
}

// Given: a registered Tokio child whose launcher is killed alone / When: the owner first observes
// the exit and only then stops and waits for the child (as the MCP transport does) / Then: the
// loss stays unconfirmed: the later stop request does not turn it into a confirmed stop.
#[tokio::test]
async fn a_loss_observed_before_a_stop_stays_unconfirmed() {
    let ledger = crate::SpawnLedger::new();
    let mut command = shell("echo $$; exec tail -f /dev/null");
    let mut child = ledger
        .admit()
        .unwrap()
        .spawn_owned(crate::ChildKind::Other, None, &mut command)
        .unwrap();
    let mut line = String::new();
    tokio::io::AsyncBufReadExt::read_line(
        &mut tokio::io::BufReader::new(child.take_stdout().unwrap()),
        &mut line,
    )
    .await
    .unwrap();
    let target: i32 = line.trim().parse().unwrap();
    // SAFETY: kills the launcher alone, this test's own child.
    unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGKILL) };
    child.exited().await.unwrap();
    let error = child.kill_and_wait().await.unwrap_err();
    assert!(error.to_string().contains("unconfirmed"), "{error}");
    wait_until_gone(&[target]);
    let stats = ledger.child_stats();
    assert_eq!((stats.registered, stats.unconfirmed), (1, 1), "{stats:?}");
}

// Given: a finished pipe session and a finished Tokio child / When: the owner waits again / Then:
// each repeated wait returns the target's status, not the launcher's.
#[tokio::test]
async fn a_repeated_wait_returns_the_forwarded_status() {
    let mut session = OwnedSession::spawn(&mut owned_shell("exit 5")).unwrap();
    assert_eq!(session.wait().unwrap().code(), Some(5));
    assert_eq!(session.wait().unwrap().code(), Some(5));
    assert_eq!(session.try_wait().unwrap().unwrap().code(), Some(5));
    let mut child = OwnedChild::spawn(&mut owned_shell("exit 6")).unwrap();
    assert_eq!(child.wait().await.unwrap().code(), Some(6));
    assert_eq!(child.wait().await.unwrap().code(), Some(6));
}

// Given: a control channel on which only part of a status message arrives before the launcher's
// end closes / When: the owner polls and waits / Then: the launch is lost; the partial message is
// neither taken for a status nor waited on forever.
#[test]
fn a_truncated_status_is_a_loss() {
    let (owner, mut launcher) = UnixStream::pair().unwrap();
    owner.set_nonblocking(true).unwrap();
    let watched = Target::watch(std::process::id() as i32).unwrap();
    let control = Control::new(owner, no_stop(), Arc::new(watched));
    launcher.write_all(&[STATUS, 0]).unwrap();
    assert_eq!(control.poll(), None);
    drop(launcher);
    assert_eq!(
        control.wait_blocking(),
        Outcome::Lost {
            stop_requested: false
        }
    );
}

fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

// Given: a private installation directory / When: launches run through it, after its copy was
// tampered with, made writable by others, replaced by a link to a copy elsewhere, and after the
// directory itself was made writable by others / Then: a second launch reuses the same file; a
// changed or relocated copy is never executed but replaced by a fresh one; a shared directory
// fails the launch.
#[test]
fn the_cached_launcher_is_verified_on_every_launch() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    // Below the user cache directory, as in production: a shared temporary
    // directory such as /private/tmp is refused as an ancestor.
    let temp = tempfile::tempdir_in(user_cache_directory().unwrap()).unwrap();
    let installation = Installation::new(temp.path().join("launcher"));
    let marker = temp.path().join("tampered-ran");
    let launch = |installation: &Installation| {
        let (mut raw, pending) =
            prepare_in(installation, &mut shell("echo launched"), Fault::None).unwrap();
        let mut child = raw.spawn().unwrap();
        let (control, ()) = pending.handshake(child.id(), no_stop(), || Ok(())).unwrap();
        assert_eq!(first_line(&mut child), "launched");
        assert!(matches!(control.wait_blocking(), Outcome::Exited(status) if status.success()));
        drop(control);
        child.wait().unwrap();
    };
    let mode = |path: &Path| {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
    };
    let inode = |path: &Path| std::fs::symlink_metadata(path).unwrap().ino();

    launch(&installation);
    let path = installation.executable().unwrap();
    let first = inode(&path);
    launch(&installation);
    assert_eq!(installation.executable().unwrap(), path);
    assert_eq!(inode(&path), first, "a verified copy is reused");
    assert_eq!(mode(&path) & 0o777, 0o500);
    assert_eq!(mode(path.parent().unwrap()) & 0o777, 0o700);

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        &path,
        format!("#!/bin/sh\necho ran > '{}'\n", marker.display()),
    )
    .unwrap();
    launch(&installation);
    assert!(!marker.exists(), "a tampered launcher was executed");
    assert_eq!(std::fs::read(&path).unwrap(), IMAGE);

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o520)).unwrap();
    launch(&installation);
    assert_eq!(
        mode(&path) & 0o777,
        0o500,
        "a copy others can write is replaced"
    );

    let elsewhere = temp.path().join("elsewhere");
    std::fs::write(&elsewhere, IMAGE).unwrap();
    std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o500)).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
    launch(&installation);
    assert!(
        std::fs::symlink_metadata(&path).unwrap().is_file(),
        "a relocated launcher is replaced by a regular file"
    );

    std::fs::set_permissions(
        path.parent().unwrap(),
        std::fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    let error = prepare_in(&installation, &mut shell("true"), Fault::None).unwrap_err();
    assert!(error.to_string().contains("only its owner"), "{error}");
}

// Given: a launcher path / When: a boundary's writable regions are checked against it / Then: a
// region holding the launcher or one of its ancestors is refused, under any letter case, and an
// unrelated region is not.
#[test]
fn a_boundary_that_could_write_the_launcher_is_refused() {
    let launcher = Path::new("/Users/someone/Library/Caches/evorch-sandbox-launcher/launcher-x");
    for root in [
        "/Users/someone",
        "/Users/someone/Library/Caches/evorch-sandbox-launcher",
        "/users/SOMEONE/library",
    ] {
        let error = outside(launcher, [Path::new(root)]).unwrap_err();
        assert!(error.to_string().contains("writable region"), "{error}");
    }
    outside(
        launcher,
        [Path::new("/Users/someone/work"), Path::new("/private/tmp")],
    )
    .unwrap();
}

/// Whether `pid` is a process that has not exited: gone and zombie processes
/// are not running.
fn running(pid: i32) -> bool {
    const ZOMBIE: u32 = 5;
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: a zeroed `proc_bsdinfo` is a valid output buffer of `size` bytes.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let read = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size);
        read == size && info.pbi_status != ZOMBIE
    }
}

fn reported_pid(stdout: impl io::Read) -> i32 {
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    line.trim().parse().unwrap()
}

// Given: a running target, the launcher's child / When: its owner stops the group, from a pipe
// session and from a Tokio child, many times over / Then: the target has exited when the stop
// returns, although the group kill takes the launcher at the same moment.
#[tokio::test]
async fn a_stopped_group_leaves_its_target_exited() {
    for _ in 0..20 {
        let mut session = OwnedSession::spawn(&mut shell("echo $$; exec sleep 600")).unwrap();
        let pid = reported_pid(session.take_stdout().unwrap());
        session.kill_and_wait().unwrap();
        assert!(!running(pid), "the target {pid} still runs");

        let mut child = OwnedChild::spawn(&mut shell("echo $$; exec sleep 600")).unwrap();
        let mut line = String::new();
        tokio::io::AsyncBufReadExt::read_line(
            &mut tokio::io::BufReader::new(child.take_stdout().unwrap()),
            &mut line,
        )
        .await
        .unwrap();
        let pid: i32 = line.trim().parse().unwrap();
        child.kill_and_wait().await.unwrap();
        assert!(!running(pid), "the target {pid} still runs");
    }
}

// Given: a target that left its process group (`setsid`) / When: its owner stops the group /
// Then: the target is stopped as well, because the owner watches the target itself.
#[test]
fn a_target_that_left_the_group_is_stopped_with_it() {
    let mut command = OwnedCommand::new("/usr/bin/perl");
    command
        .args([
            "-e",
            "use POSIX; POSIX::setsid() or die; $| = 1; print \"$$\\n\"; sleep 600",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut session = OwnedSession::spawn(&mut command).unwrap();
    let pid = reported_pid(session.take_stdout().unwrap());
    session.kill_and_wait().unwrap();
    assert!(!running(pid), "the target {pid} still runs");
}

/// Launches `/usr/bin/true` with `fault` through both adapters, registered in a fresh ledger;
/// returns the ledger's (registered, reaped, unconfirmed) once nothing is live and both launchers
/// are reaped.
async fn ledger_after_failed_launches(fault: Fault) -> (u64, u64, u64) {
    let ledger = crate::SpawnLedger::new();
    let mut children = ledger.watch_children();
    let admission = ledger.admit().unwrap();
    let command = || OwnedCommand::new("/usr/bin/true");
    let error = crate::session::StdioSession::spawn_command_in(
        &admission,
        crate::ChildKind::Other,
        None,
        prepare_with(&mut command(), fault).unwrap(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("execution report"), "{error}");
    let error = admission
        .spawn_group(
            crate::ChildKind::Other,
            None,
            prepare_with(&mut command(), fault).unwrap(),
        )
        .unwrap_err();
    assert!(error.to_string().contains("execution report"), "{error}");
    drop(admission);
    children
        .wait_for(|activity| activity.live == 0)
        .await
        .unwrap();
    until_no_child_is_left().await;
    let stats = ledger.child_stats();
    (stats.registered, stats.reaped, stats.unconfirmed)
}

/// Yields to the runtime, whose process driver reaps the children that failed launches dropped,
/// until this test process has no child left, running or a zombie. A child still left after
/// `TURNS` turns of the runtime, or a `waitid` failure other than having no child, fails the test
/// with what was found instead of hanging.
async fn until_no_child_is_left() {
    const TURNS: usize = 1_000_000;
    let mut left = None;
    for _ in 0..TURNS {
        // SAFETY: `waitid` writes only into `info`; `WNOWAIT` leaves any exited child unreaped.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let found = unsafe {
            libc::waitid(
                libc::P_ALL,
                0,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if found == -1 {
            let error = io::Error::last_os_error();
            assert_eq!(
                error.raw_os_error(),
                Some(libc::ECHILD),
                "waitid failed: {error}"
            );
            return;
        }
        // A zero pid: no child has exited yet.
        left = Some(info.si_pid);
        tokio::task::yield_now().await;
    }
    match left {
        Some(0) => panic!("a child is still running after {TURNS} turns"),
        pid => panic!("child {pid:?} exited but was not reaped after {TURNS} turns"),
    }
}

// Given: a launcher that exits after the acknowledgement without an execution report / When: the
// launch fails and the owner reaps it, in the pipe session and in the Tokio child / Then: both
// entries stay unconfirmed: without the launcher's own report the target may have run.
#[tokio::test]
async fn a_missing_exec_report_stays_unconfirmed_after_the_reap() {
    assert_eq!(
        ledger_after_failed_launches(Fault::ExitAfterAck).await,
        (2, 0, 2)
    );
}

// Given: a launcher that sends only part of its execution report / When: the launch fails and the
// owner reaps it, in both adapters / Then: both entries stay unconfirmed, unlike an explicit exec
// error, which the reap confirms.
#[tokio::test]
async fn a_truncated_exec_report_stays_unconfirmed_after_the_reap() {
    assert_eq!(
        ledger_after_failed_launches(Fault::TruncateExecReport).await,
        (2, 0, 2)
    );
}

mod ports;
mod pty;
