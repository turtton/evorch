//! The launcher's lifetime transitions for PTY launches (ADR 0052, step 6),
//! next to the pipe cases in the parent module.

use super::*;
use crate::owned::OwnedPtyCommand;

fn size(rows: u16, cols: u16) -> portable_pty::PtySize {
    portable_pty::PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn pty_shell(script: &str) -> OwnedPtyCommand {
    let mut command = OwnedPtyCommand::new("/bin/sh");
    command.args(["-c", script, "sh"]);
    command
}

/// The lines a PTY job writes, read from its master until end-of-file.
struct Lines(BufReader<Box<dyn io::Read + Send>>);

impl Lines {
    fn new(master: &crate::owned::OwnedPtyMaster) -> Self {
        Self(BufReader::new(master.try_clone_reader().unwrap()))
    }

    /// The next line, without the terminal's carriage return.
    fn next(&mut self) -> String {
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        line.trim_end_matches(['\r', '\n']).to_owned()
    }

    /// Everything until the terminal closes (EIO once no slave is open and the
    /// session that holds it as its controlling terminal has ended).
    fn rest(mut self) -> String {
        let mut rest = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            match self.0.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => rest.extend_from_slice(&buffer[..read]),
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) => panic!("{error}"),
            }
        }
        String::from_utf8_lossy(&rest).replace('\r', "")
    }
}

/// A PTY launch of `script` with `fault`, without a handshake: the launcher,
/// its pending handshake and the terminal's master.
fn start_pty(
    script: &str,
    fault: Fault,
) -> (
    std::process::Child,
    Pending,
    Box<dyn portable_pty::MasterPty + Send>,
) {
    let pair = portable_pty::native_pty_system()
        .openpty(size(24, 80))
        .unwrap();
    let terminal = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(pair.master.tty_name().unwrap())
        .unwrap();
    let (mut raw, pending) =
        prepare_pty_with(pty_shell(script).target(), &terminal, fault).unwrap();
    let child = raw.spawn().unwrap();
    drop((raw, terminal, pair.slave));
    (child, pending, pair.master)
}

fn first_pty_line(master: &dyn portable_pty::MasterPty) -> String {
    let mut line = String::new();
    BufReader::new(master.try_clone_reader().unwrap())
        .read_line(&mut line)
        .unwrap();
    line.trim_end_matches(['\r', '\n']).to_owned()
}

use std::os::unix::fs::OpenOptionsExt as _;

// Given: a PTY job / When: it checks its standard streams, its controlling terminal and its
// descriptors, then exits with a code / Then: its streams are a terminal that is also its
// controlling terminal (`/dev/tty` opens), no inheritable descriptor of the owner reaches it, its
// code is forwarded, and the ledger confirms the reap.
#[test]
fn a_pty_job_owns_its_terminal_and_its_status_is_forwarded() {
    let temp = tempfile::tempdir().unwrap();
    let file = std::fs::File::create(temp.path().join("f"))
        .unwrap()
        .into_raw_fd();
    // SAFETY: clears close-on-exec on a descriptor this test owns.
    assert_eq!(unsafe { libc::fcntl(file, libc::F_SETFD, 0) }, 0);
    let ledger = crate::SpawnLedger::new();
    let script = format!(
        r#"test -t 0 && test -t 1 && echo terminal
        echo controlling > /dev/tty
        if (exec 9<&{file}) 2>/dev/null; then echo inherited; fi
        exit 3"#
    );
    let (mut child, master) = ledger
        .admit()
        .unwrap()
        .spawn_owned_pty(
            crate::ChildKind::ShellJob,
            None,
            &pty_shell(&script),
            size(24, 80),
        )
        .unwrap();
    // Read alongside the wait, as the shell tool does: the terminal closes when
    // the launcher, which leads the session, is reaped after the status.
    let lines = Lines::new(&master);
    let reader = std::thread::spawn(move || lines.rest());
    assert_eq!(child.wait().unwrap().code(), Some(3));
    assert_eq!(reader.join().unwrap(), "terminal\ncontrolling\n");
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (1, 1, 0),
        "{stats:?}"
    );
    // SAFETY: closes the descriptor this test opened.
    unsafe { libc::close(file) };
}

// Given: a PTY job that reports its size and waits for a line / When: the owner resizes the terminal
// and writes the line / Then: the job sees the new size.
#[test]
fn a_resize_reaches_the_pty_job() {
    let ledger = crate::SpawnLedger::new();
    let (mut child, master) = ledger
        .admit()
        .unwrap()
        .spawn_owned_pty(
            crate::ChildKind::ShellJob,
            None,
            &pty_shell("stty size; read line; stty size"),
            size(24, 80),
        )
        .unwrap();
    let mut lines = Lines::new(&master);
    assert_eq!(lines.next(), "24 80");
    master.resize(size(40, 100)).unwrap();
    master.take_writer().unwrap().write_all(b"go\n").unwrap();
    let reader = std::thread::spawn(move || lines.rest());
    assert!(child.wait().unwrap().success());
    let rest = reader.join().unwrap();
    assert!(rest.ends_with("40 100\n"), "{rest:?}");
}

// Given: a PTY job killed by a signal / When: the owner waits / Then: the target's signal is
// forwarded, not the launcher's status.
#[test]
fn a_pty_job_signal_is_forwarded() {
    let ledger = crate::SpawnLedger::new();
    let (mut child, _master) = ledger
        .admit()
        .unwrap()
        .spawn_owned_pty(
            crate::ChildKind::ShellJob,
            None,
            &pty_shell("kill -USR1 $$"),
            size(24, 80),
        )
        .unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGUSR1));
}

// Given: a PTY launcher that fails before its ready report, and one whose registration fails /
// When: the owner waits for the handshake / Then: the launch fails and the target never runs.
#[test]
fn a_pty_launch_that_fails_before_running_runs_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("ran");
    let script = format!("echo ran > '{}'", marker.display());

    let (mut child, pending, _master) = start_pty(&script, Fault::ExitBeforeReady);
    let failed = pending
        .handshake(child.id(), no_stop(), || Ok(()))
        .unwrap_err();
    assert!(failed.registered.is_none());
    assert_eq!(child.wait().unwrap().code(), Some(LAUNCHER_FAILED));

    let (mut child, pending, _master) = start_pty(&script, Fault::None);
    let failed = pending
        .handshake(child.id(), no_stop(), || -> io::Result<()> {
            Err(io::Error::other("registration refused"))
        })
        .unwrap_err();
    assert_eq!(failed.error.to_string(), "registration refused");
    assert_eq!(child.wait().unwrap().code(), Some(LAUNCHER_FAILED));
    assert!(!marker.exists());
}

// Given: an acknowledged PTY launch whose target and a descendant run / When: the owner's end of the
// control channel closes (the owner died), while the target runs or after its status / Then: the
// launcher kills the rest of its group and exits once it is alone in it.
#[test]
fn owner_loss_kills_a_pty_group_before_and_after_the_status() {
    let (mut child, pending, master) = start_pty("tail -f /dev/null & echo $!; wait", Fault::None);
    let (control, ()) = pending.handshake(child.id(), no_stop(), || Ok(())).unwrap();
    let descendant: i32 = first_pty_line(&*master).parse().unwrap();
    assert!(control.poll().is_none());
    drop(control);
    assert_eq!(child.wait().unwrap().code(), Some(LAUNCHER_FAILED));
    assert!(!running(descendant), "the descendant outlived the launcher");

    let (mut child, pending, master) =
        start_pty("tail -f /dev/null & echo $!; exit 4", Fault::None);
    let (control, ()) = pending.handshake(child.id(), no_stop(), || Ok(())).unwrap();
    let descendant: i32 = first_pty_line(&*master).parse().unwrap();
    let Outcome::Exited(status) = control.wait_blocking() else {
        panic!("no status");
    };
    assert_eq!(status.code(), Some(4));
    assert!(
        child.try_wait().unwrap().is_none(),
        "the launcher must stay"
    );
    assert!(alive(descendant));
    drop(control);
    assert_eq!(child.wait().unwrap().code(), Some(LAUNCHER_FAILED));
    assert!(!running(descendant), "the descendant outlived the launcher");
}

// Given: a registered PTY job whose launcher is killed alone / When: the owner waits / Then: the
// wait fails and the ledger leaves the stop unconfirmed, as for a pipe launch.
#[test]
fn a_lost_pty_launcher_is_unconfirmed() {
    let ledger = crate::SpawnLedger::new();
    let (mut child, master) = ledger
        .admit()
        .unwrap()
        .spawn_owned_pty(
            crate::ChildKind::ShellJob,
            None,
            &pty_shell("echo ready; exec tail -f /dev/null"),
            size(24, 80),
        )
        .unwrap();
    assert_eq!(Lines::new(&master).next(), "ready");
    let launcher = child.id().unwrap() as i32;
    // SAFETY: kills this test's own child, the launcher, alone.
    unsafe { libc::kill(launcher, libc::SIGKILL) };
    let error = child.wait().unwrap_err();
    assert!(error.to_string().contains("unconfirmed"), "{error}");
    let stats = ledger.child_stats();
    assert_eq!((stats.registered, stats.unconfirmed), (1, 1), "{stats:?}");
}

// Given: a PTY job whose program does not exist / When: it is launched / Then: the launch fails
// with the exec error, and the reap of the launcher is confirmed.
#[test]
fn a_pty_exec_failure_fails_the_launch_and_is_confirmed() {
    let ledger = crate::SpawnLedger::new();
    let Err(error) = ledger.admit().unwrap().spawn_owned_pty(
        crate::ChildKind::ShellJob,
        None,
        &OwnedPtyCommand::new("/nonexistent/program"),
        size(24, 80),
    ) else {
        panic!("a missing program was launched");
    };
    assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (1, 1, 0),
        "{stats:?}"
    );
}

// Given: a PTY job with a descendant, and an unrelated process of the same owner / When: the owner
// cancels the job, and drops another one / Then: the job's group is gone, the reaps are confirmed,
// and the unrelated process keeps running.
#[test]
fn cancelling_or_dropping_a_pty_job_stops_its_group_and_nothing_else() {
    let mut unrelated = Command::new("/usr/bin/tail")
        .args(["-f", "/dev/null"])
        .spawn()
        .unwrap();
    let ledger = crate::SpawnLedger::new();
    let spawn = || {
        ledger
            .admit()
            .unwrap()
            .spawn_owned_pty(
                crate::ChildKind::ShellJob,
                None,
                &pty_shell("tail -f /dev/null & echo $!; wait"),
                size(24, 80),
            )
            .unwrap()
    };
    let (mut child, master) = spawn();
    let descendant: i32 = Lines::new(&master).next().parse().unwrap();
    assert_eq!(child.kill_and_wait().unwrap().signal(), Some(libc::SIGKILL));
    wait_until_gone(&[descendant]);

    let (child, master) = spawn();
    let descendant: i32 = Lines::new(&master).next().parse().unwrap();
    drop(child);
    wait_until_gone(&[descendant]);

    let stats = ledger.child_stats();
    assert_eq!(
        (stats.registered, stats.reaped, stats.unconfirmed),
        (2, 2, 0),
        "{stats:?}"
    );
    assert!(unrelated.try_wait().unwrap().is_none());
    unrelated.kill().unwrap();
    unrelated.wait().unwrap();
}
