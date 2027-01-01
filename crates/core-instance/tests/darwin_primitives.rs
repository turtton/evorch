//! Real macOS tests of the exec-boundary primitives (ADR 0054 step 1, "Tests": exec boundary,
//! build identity, signals and watchdog, physical-adopt deadline).
//!
//! Each scenario must start in a single-threaded process, which a libtest test never is. The
//! test therefore runs this test binary again with `EVORCH_DARWIN_ROLE` set; a Mach-O
//! constructor (`__mod_init_func`) runs the role before libtest's `main` exists and `_exit`s with
//! its result. An exec successor re-enters the same constructor. The test waits for the child's
//! end of file and exit status (no sleeps or timeouts; nextest bounds a hang).
#![cfg(target_os = "macos")]

use core_instance::platform::darwin::{deadline, exec, image, lock, process, signals, ticket};
use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Barrier},
};

const ROLE: &str = "EVORCH_DARWIN_ROLE";

#[used]
#[unsafe(link_section = "__DATA,__mod_init_func")]
static ROLE_ENTRY: extern "C" fn() = role_entry;

extern "C" fn role_entry() {
    let Some(role) = std::env::var_os(ROLE) else {
        return;
    };
    let result = std::panic::catch_unwind(|| run_role(&role.to_string_lossy()));
    let code = match result {
        Ok(Ok(())) => 0,
        Ok(Err(message)) => {
            eprintln!("role {}: {message}", role.to_string_lossy());
            1
        }
        Err(_) => 101,
    };
    // SAFETY: ends the role process without running libtest or any destructor.
    unsafe { libc::_exit(code) }
}

type RoleResult = Result<(), String>;

fn ensure(condition: bool, message: impl Into<String>) -> RoleResult {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn io<T>(result: std::io::Result<T>, what: &str) -> Result<T, String> {
    result.map_err(|error| format!("{what}: {error}"))
}

fn run_role(role: &str) -> RoleResult {
    match role {
        "predecessor" => predecessor(),
        "successor" => successor(),
        "image" => pinned_image(),
        "watchdog-first" => watchdog_first(),
        "reader-once" => reader_once(),
        "reader-flood" => reader_flood(),
        "observer-held" => observer_held(),
        "deadline" => deadline_expires(),
        "deadline-disarm" => deadline_disarm(),
        "deadline-late-alarm" => deadline_late_alarm(),
        "deadline-blocked-spawn" => deadline_blocked_spawn(),
        "inherited-ignore" => inherited_ignore(),
        other => Err(format!("unknown role {other}")),
    }
}

fn env_fd(name: &str) -> Result<RawFd, String> {
    std::env::var(name)
        .map_err(|_| format!("{name} is missing"))?
        .parse()
        .map_err(|_| format!("{name} is not a descriptor"))
}

fn fd_flags(fd: RawFd) -> libc::c_int {
    // SAFETY: only reads the descriptor flags.
    unsafe { libc::fcntl(fd, libc::F_GETFD) }
}

fn send_self(signal: libc::c_int) -> RoleResult {
    // SAFETY: sends a signal this process blocks to itself.
    ensure(unsafe { libc::kill(libc::getpid(), signal) } == 0, "kill")
}

fn pending_here(signal: libc::c_int) -> bool {
    // SAFETY: reads the calling thread's pending set.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe { libc::sigpending(&mut set) };
    unsafe { libc::sigismember(&set, signal) == 1 }
}

/// Blocks until the observer's kqueue has an event to count.
fn wait_readable(fd: RawFd) -> RoleResult {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: polls one valid descriptor; -1 waits for the event (nextest bounds a hang).
        match unsafe { libc::poll(&mut poll, 1, -1) } {
            1 => return Ok(()),
            -1 if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted => {}
            other => return Err(format!("poll returned {other}")),
        }
    }
}

// ---------------------------------------------------------------- exec boundary

fn successor_env(extra: &[(&str, String)]) -> Vec<OsString> {
    let mut env: Vec<OsString> = std::env::vars_os()
        .filter(|(key, _)| {
            key != ROLE
                && !extra
                    .iter()
                    .any(|(name, _)| OsStr::new(name) == key.as_os_str())
        })
        .map(|(key, value)| {
            let mut entry = key;
            entry.push("=");
            entry.push(value);
            entry
        })
        .collect();
    env.push(format!("{ROLE}=successor").into());
    env.extend(
        extra
            .iter()
            .map(|(k, v)| OsString::from(format!("{k}={v}"))),
    );
    env
}

fn predecessor() -> RoleResult {
    io(signals::block_at_entry(), "block at entry")?;
    let lock_path = PathBuf::from(std::env::var_os("EVORCH_LOCK_PATH").ok_or("no lock path")?);
    let lifetime = io(
        OpenOptions::new().read(true).write(true).open(&lock_path),
        "open lock",
    )?;
    io(lock::hold_exclusive(&lifetime), "lock")?;

    // A stray descriptor without FD_CLOEXEC and a pipe made without atomic CLOEXEC.
    let stray = io(File::open("/dev/null"), "open stray")?.into_raw_fd();
    // SAFETY: clears FD_CLOEXEC on the stray descriptor this role owns.
    ensure(
        unsafe { libc::fcntl(stray, libc::F_SETFD, 0) } == 0,
        "clear stray",
    )?;
    let mut plain = [-1; 2];
    // SAFETY: a plain pipe, deliberately without CLOEXEC.
    ensure(unsafe { libc::pipe(plain.as_mut_ptr()) } == 0, "plain pipe")?;

    ensure(
        ticket::write(&vec![b'x'; ticket::TICKET_LIMIT + 1]).is_err(),
        "a ticket above the limit was written",
    )?;
    let ticket_fd = io(ticket::write(&vec![b'x'; ticket::TICKET_LIMIT]), "ticket")?;
    let inherit = [lifetime.as_raw_fd(), ticket_fd.as_raw_fd()];
    let mask = signals::inbox_mask();
    let defaults = signals::inbox_mask();

    // An open standard stream with FD_CLOEXEC is still inherited: SETEXEC needs the flag clear.
    // SAFETY: sets the flag on this role's own standard input.
    ensure(
        unsafe { libc::fcntl(0, libc::F_SETFD, libc::FD_CLOEXEC) } == 0,
        "mark stdin close-on-exec",
    )?;

    // A failed SETEXEC (missing target) restores the flags, and the signal reader starts again.
    let reader = io(signals::SignalReader::start(), "reader")?;
    io(reader.stop(), "stop reader")?;
    let missing = lock_path.with_file_name("missing-successor");
    let error = exec::set_exec(
        &missing,
        &[missing.clone().into()],
        &[],
        &inherit,
        &mask,
        &defaults,
    );
    ensure(
        error.kind() == ErrorKind::NotFound,
        format!("missing target: {error}"),
    )?;
    for fd in [0].into_iter().chain(inherit) {
        ensure(
            fd_flags(fd) & libc::FD_CLOEXEC != 0,
            format!("FD_CLOEXEC of {fd} was not restored"),
        )?;
    }
    let reader = io(signals::SignalReader::start(), "restart reader")?;
    io(reader.stop(), "stop reader again")?;

    // A shutdown signal sent while blocked before the exec.
    send_self(libc::SIGTERM)?;

    let program = io(std::env::current_exe(), "current exe")?;
    // SAFETY: getpid has no preconditions.
    let pid = unsafe { libc::getpid() };
    let env = successor_env(&[
        ("EVORCH_LOCK_FD", inherit[0].to_string()),
        ("EVORCH_TICKET_FD", inherit[1].to_string()),
        (
            "EVORCH_STRAY_FDS",
            format!("{stray},{},{}", plain[0], plain[1]),
        ),
        ("EVORCH_PREDECESSOR_PID", pid.to_string()),
        (
            "EVORCH_PREDECESSOR_START",
            io(process::start_time(pid as u32), "start time")?
                .ok_or("no start time")?
                .to_string(),
        ),
    ]);
    let error = exec::set_exec(
        &program,
        &[program.clone().into()],
        &env,
        &inherit,
        &mask,
        &defaults,
    );
    Err(format!("exec failed: {error}"))
}

fn successor() -> RoleResult {
    ensure(
        io(process::thread_count(), "threads")? == 1,
        "more than one thread at entry",
    )?;
    for signal in [libc::SIGINT, libc::SIGTERM, signals::STOP_SIGNAL] {
        ensure(
            io(signals::is_blocked(signal), "mask")?,
            format!("signal {signal} is not blocked after the exec"),
        )?;
    }
    let pid: libc::pid_t = std::env::var("EVORCH_PREDECESSOR_PID")
        .map_err(|_| "no pid")?
        .parse()
        .map_err(|_| "bad pid")?;
    // SAFETY: getpid has no preconditions.
    ensure(unsafe { libc::getpid() } == pid, "the exec changed the pid")?;
    let start = std::env::var("EVORCH_PREDECESSOR_START").map_err(|_| "no start time")?;
    ensure(
        io(process::start_time(pid as u32), "start time")?.map(|t| t.to_string()) == Some(start),
        "the exec changed the start time",
    )?;

    let lock_fd = env_fd("EVORCH_LOCK_FD")?;
    let ticket_fd = env_fd("EVORCH_TICKET_FD")?;
    let listed: BTreeSet<RawFd> = io(process::descriptors(), "descriptors")?
        .into_iter()
        .map(|(fd, _)| fd)
        .collect();
    let expected: BTreeSet<RawFd> = [0, 1, 2, lock_fd, ticket_fd].into();
    ensure(
        listed == expected,
        format!(
            "inherited {listed:?}, expected {expected:?} (stray {})",
            std::env::var("EVORCH_STRAY_FDS").unwrap_or_default()
        ),
    )?;
    io(signals::block_at_entry(), "block at entry")?;
    let mut observer = io(signals::SignalObserver::at_entry(), "observer")?;

    // SAFETY: the two descriptors were passed by the predecessor and are owned here.
    let lifetime = unsafe { File::from_raw_fd(lock_fd) };
    let ticket_fd = unsafe { OwnedFd::from_raw_fd(ticket_fd) };
    // Another description is refused before the inherited one locks again, so the lock was
    // held across the exec, not taken afresh by the relock.
    let lock_path = std::env::var_os("EVORCH_LOCK_PATH").ok_or("no lock path")?;
    let other = io(File::open(&lock_path), "open lock again")?;
    let refused = lock::hold_exclusive(&other).expect_err("a second description took the lock");
    ensure(
        refused.kind() == ErrorKind::WouldBlock,
        format!("second description: {refused}"),
    )?;
    io(
        lock::hold_exclusive(&lifetime),
        "the inherited description holds the lock",
    )?;

    let read = io(ticket::read(ticket_fd), "read ticket")?;
    ensure(read == vec![b'x'; ticket::TICKET_LIMIT], "ticket content")?;

    // The SIGTERM pending across the exec is taken exactly once by the successor's inbox.
    let mut reader = io(signals::SignalReader::start(), "reader")?;
    ensure(
        io(reader.recv(), "recv")? == Some(libc::SIGTERM),
        "no SIGTERM after the exec",
    )?;
    let (latched, consumed) = io(reader.stop(), "stop")?;
    ensure(latched.is_empty(), format!("latched {latched:?}"))?;
    ensure(consumed.of(libc::SIGTERM) == 1, "SIGTERM consumed once")?;
    let left = io(observer.unconsumed(&consumed), "final check")?;
    ensure(
        left.is_empty(),
        format!("unconsumed after the inbox: {left:?}"),
    )?;
    println!("successor ok");
    Ok(())
}

fn role_command(role: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .env(ROLE, role)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn run(mut command: Command) -> (Option<i32>, String, String) {
    // Waits for end of file on both pipes and for the exit status.
    let output = command.output().expect("spawn the role process");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn assert_role(command: Command) -> String {
    let (code, stdout, stderr) = run(command);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    stdout
}

#[test]
fn the_exec_boundary_passes_exactly_the_lock_and_the_ticket_and_a_pending_sigterm() {
    let dir = tempfile::tempdir().unwrap();
    let lock_path = dir.path().join("lifetime.lock");
    fs::write(&lock_path, b"").unwrap();
    let mut command = role_command("predecessor");
    command.env("EVORCH_LOCK_PATH", &lock_path);
    let stdout = assert_role(command);
    assert_eq!(stdout, "successor ok\n");
}

// ---------------------------------------------------------------- build identity

fn pinned_image() -> RoleResult {
    let pinned = io(image::PinnedImage::at_entry(), "pin")?;
    let path = pinned.path().to_path_buf();
    let identity = pinned.identity().to_owned();
    io(
        pinned.revalidate(&path),
        "revalidate before the replacement",
    )?;

    let replacement = path.with_extension("replacement");
    io(
        fs::write(&replacement, b"#!/bin/sh\nexit 0\n"),
        "write replacement",
    )?;
    io(fs::rename(&replacement, &path), "replace")?;

    ensure(
        pinned.identity() == identity,
        "the recorded identity changed",
    )?;
    ensure(
        io(pinned.rehash(), "rehash")? == identity,
        "the pinned descriptor no longer hashes the running image",
    )?;
    ensure(
        pinned.revalidate(&path).is_err(),
        "revalidate accepted the replaced path",
    )?;
    ensure(
        image::target_identity(&path).is_err(),
        "a script was accepted as a target",
    )?;
    Ok(())
}

#[test]
fn a_replaced_binary_path_is_refused_and_the_running_identity_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("core-copy");
    fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
    image::target_identity(&copy).expect("the test binary is a thin arm64 Mach-O");
    let mut command = Command::new(&copy);
    command
        .env(ROLE, "image")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    assert_role(command);
    assert!(
        image::target_identity(&copy).is_err(),
        "the role did not replace the path"
    );
}

// ---------------------------------------------------------------- signals and watchdog

/// A signal that the watchdog's kqueue reports first is still counted by the final check's own
/// kqueue: the exec is refused.
fn watchdog_first() -> RoleResult {
    io(signals::block_at_entry(), "block")?;
    let mut watchdog = io(signals::SignalObserver::at_entry(), "watchdog")?;
    let mut final_check = io(signals::SignalObserver::at_entry(), "final check")?;
    let reader = io(signals::SignalReader::start(), "reader")?;
    let (_, consumed) = io(reader.stop(), "stop")?;

    send_self(libc::SIGTERM)?;
    wait_readable(watchdog.as_fd().as_raw_fd())?;
    ensure(
        io(watchdog.delivered(), "watchdog")?.of(libc::SIGTERM) == 1,
        "the watchdog did not see the signal",
    )?;
    let left = io(final_check.unconsumed(&consumed), "final check")?;
    ensure(left == [libc::SIGTERM], format!("final check saw {left:?}"))?;
    // Reading again never loses what it saw.
    let again = io(final_check.unconsumed(&consumed), "final check again")?;
    ensure(
        again == [libc::SIGTERM],
        format!("second read saw {again:?}"),
    )?;
    ensure(
        pending_here(libc::SIGTERM),
        "the observers consumed the signal",
    )?;
    Ok(())
}

#[test]
fn the_final_check_counts_a_signal_the_watchdog_read_first() {
    assert_role(role_command("watchdog-first"));
}

/// The reader takes a signal pending since before it started and one sent while it waits, each
/// exactly once; after it stops, a new signal stays pending and the final check refuses.
fn reader_once() -> RoleResult {
    io(signals::block_at_entry(), "block")?;
    send_self(libc::SIGINT)?;
    let mut observer = io(signals::SignalObserver::at_entry(), "observer")?;
    let mut reader = io(signals::SignalReader::start(), "reader")?;
    ensure(
        io(reader.recv(), "first")? == Some(libc::SIGINT),
        "pre-start SIGINT",
    )?;
    send_self(libc::SIGTERM)?;
    ensure(
        io(reader.recv(), "second")? == Some(libc::SIGTERM),
        "later SIGTERM",
    )?;
    let (latched, consumed) = io(reader.stop(), "stop")?;
    ensure(latched.is_empty(), format!("latched {latched:?}"))?;
    ensure(
        consumed.of(libc::SIGINT) == 1 && consumed.of(libc::SIGTERM) == 1,
        format!("consumed {consumed:?}"),
    )?;
    let left = io(observer.unconsumed(&consumed), "check")?;
    ensure(left.is_empty(), format!("unconsumed {left:?}"))?;

    send_self(libc::SIGTERM)?;
    ensure(
        pending_here(libc::SIGTERM),
        "a post-stop signal is not pending",
    )?;
    let left = io(observer.unconsumed(&consumed), "check after stop")?;
    ensure(left == [libc::SIGTERM], format!("after stop {left:?}"))?;
    Ok(())
}

#[test]
fn the_reader_takes_each_signal_once_and_a_signal_after_stop_stays_pending() {
    assert_role(role_command("reader-once"));
}

/// The macOS pipe capacity for one-byte writes; a pipe holding this much blocks its writer.
const PIPE_FULL: libc::intptr_t = 65536;

/// Blocks until the pipe holds at least `bytes` (kqueue `NOTE_LOWAT`).
fn wait_for_bytes(fd: RawFd, bytes: libc::intptr_t) -> RoleResult {
    // SAFETY: a new kqueue owned by this function, with one read filter on a valid descriptor.
    let queue = unsafe { libc::kqueue() };
    ensure(queue >= 0, "kqueue")?;
    let queue = unsafe { OwnedFd::from_raw_fd(queue) };
    let change = libc::kevent {
        ident: fd as libc::uintptr_t,
        filter: libc::EVFILT_READ,
        flags: libc::EV_ADD | libc::EV_ENABLE,
        fflags: libc::NOTE_LOWAT,
        data: bytes,
        udata: std::ptr::null_mut(),
    };
    let mut event: libc::kevent = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: registers the change and waits for one event without a timeout.
        let n = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &change,
                1,
                &mut event,
                1,
                std::ptr::null(),
            )
        };
        if n == 1 && event.data >= bytes {
            return Ok(());
        }
        if n < 0 && std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
            return Err("kevent".into());
        }
    }
}

/// A flood fills the reader's pipe while nobody reads it, so the reader blocks in its write and
/// the flood keeps a shutdown signal pending ahead of the stop signal. Stopping must still end
/// the reader, latch every forwarded signal, and leave later signals pending.
fn reader_flood() -> RoleResult {
    io(signals::block_at_entry(), "block")?;
    // Observe without consuming. Darwin's EVFILT_SIGNAL gives counts, not sender PIDs
    // or timestamps, so bracket delivery attempts by phase. Never fail on diagnostics.
    let mut observer = signals::SignalObserver::at_entry();
    let mut sigint = || match &mut observer {
        Ok(observer) => observer.delivered().map(|counts| counts.of(libc::SIGINT)),
        Err(error) => Err(std::io::Error::from(error.kind())),
    };
    let entry = sigint();
    let reader = io(signals::SignalReader::start(), "reader")?;
    let flooding = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flooder = {
        let flooding = Arc::clone(&flooding);
        std::thread::spawn(move || {
            while flooding.load(std::sync::atomic::Ordering::SeqCst) {
                // SAFETY: sends a signal every thread blocks to this process.
                unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
            }
        })
    };
    wait_for_bytes(reader.as_fd().as_raw_fd(), PIPE_FULL)?;
    let full = sigint();
    let (latched, consumed) = io(reader.stop(), "stop")?;
    let stopped = sigint();
    flooding.store(false, std::sync::atomic::Ordering::SeqCst);
    flooder.join().map_err(|_| "flooder panicked")?;
    ensure(
        latched.len() as libc::intptr_t >= PIPE_FULL,
        format!("latched only {}", latched.len()),
    )?;
    ensure(
        latched.iter().all(|&signal| signal == libc::SIGTERM),
        "latched a signal other than SIGTERM",
    )
    .map_err(|message| {
        let unexpected = latched
            .iter()
            .copied()
            .enumerate()
            .filter(|&(_, signal)| signal != libc::SIGTERM);
        let sample: Vec<_> = unexpected.clone().take(16).collect();
        format!(
            "{message}: {} of {}; first mismatches (zero-based offset, byte) {sample:?}; \
             SIGINT ({}) consumed={}, cumulative delivery attempts (sender unavailable): \
             entry={entry:?}, pipe full={full:?}, stopped={stopped:?}, flooder joined={:?}",
            unexpected.count(),
            latched.len(),
            libc::SIGINT,
            consumed.of(libc::SIGINT),
            sigint(),
        )
    })?;
    ensure(
        consumed.of(libc::SIGTERM) == latched.len() as u64,
        format!("consumed {consumed:?}"),
    )?;
    // SIGINT: the flood can already have left a SIGTERM pending after the stop.
    ensure(
        !pending_here(libc::SIGINT),
        "SIGINT pending before it was sent",
    )?;
    send_self(libc::SIGINT)?;
    ensure(
        pending_here(libc::SIGINT),
        "a signal after stop is not pending",
    )
}

#[test]
fn stopping_the_reader_under_a_signal_flood_drains_its_full_pipe_and_ends_it() {
    // Repeated: whether the stop signal finds the reader in `sigwait` or blocked in a write
    // depends on scheduling.
    for _ in 0..10 {
        assert_role(role_command("reader-flood"));
    }
}

/// The observer records a signal sent before its kqueue existed (the entry `sigpending` seed)
/// and one sent while the lifecycle is held by a barrier; neither observation consumes it, and a
/// forwarded signal nobody read yet is latched when the reader stops.
fn observer_held() -> RoleResult {
    io(signals::block_at_entry(), "block")?;
    send_self(libc::SIGTERM)?;
    let mut observer = io(signals::SignalObserver::at_entry(), "observer")?;
    ensure(
        io(observer.delivered(), "seed")?.of(libc::SIGTERM) == 1,
        "the entry seed missed a pending SIGTERM",
    )?;
    let reader = io(signals::SignalReader::start(), "reader")?;

    let barrier = Arc::new(Barrier::new(2));
    let lifecycle = {
        let barrier = Arc::clone(&barrier);
        std::thread::spawn(move || {
            let mut reader = reader;
            barrier.wait();
            let first = reader.recv();
            (reader, first)
        })
    };
    send_self(libc::SIGINT)?;
    wait_readable(observer.as_fd().as_raw_fd())?;
    let delivered = io(observer.delivered(), "observe")?;
    ensure(
        delivered.of(libc::SIGINT) == 1 && delivered.of(libc::SIGTERM) == 1,
        format!("observed {delivered:?}"),
    )?;
    let left = io(observer.unconsumed(&signals::Counts::default()), "held")?;
    ensure(left.len() == 2, format!("while held {left:?}"))?;

    barrier.wait();
    let (reader, first) = lifecycle.join().map_err(|_| "lifecycle panicked")?;
    let first = io(first, "lifecycle recv")?.ok_or("the inbox closed")?;
    // The reader forwarded both; the lifecycle read one, the other is latched by `stop`.
    let (latched, consumed) = io(reader.stop(), "stop")?;
    let mut all: Vec<_> = latched.iter().copied().chain([first]).collect();
    all.sort_unstable();
    let mut both = vec![libc::SIGINT, libc::SIGTERM];
    both.sort_unstable();
    ensure(all == both, format!("forwarded {all:?}"))?;
    let left = io(observer.unconsumed(&consumed), "after stop")?;
    ensure(left.is_empty(), format!("after stop {left:?}"))?;
    Ok(())
}

#[test]
fn the_observer_sees_signals_before_registration_and_while_the_lifecycle_is_held() {
    assert_role(role_command("observer-held"));
}

// ---------------------------------------------------------------- physical-adopt deadline

const DEADLINE_EXIT: i32 = 74;

fn deadline_expires() -> RoleResult {
    let now = io(deadline::monotonic_now_ns(), "clock")?;
    let _armed = io(deadline::arm(now, DEADLINE_EXIT), "arm")?;
    // Never completes adoption: only the deadline ends this process.
    loop {
        // SAFETY: waits for a signal.
        unsafe { libc::pause() };
    }
}

/// A kernel timer cannot run on virtual time, so this asserts the exit code the deadline
/// produces, not how long it took; the deadline is already due when it is armed.
#[test]
fn the_physical_adopt_deadline_ends_a_process_that_never_adopts() {
    let (code, stdout, stderr) = run(role_command("deadline"));
    assert_eq!(
        code,
        Some(DEADLINE_EXIT),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

fn deadline_disarm() -> RoleResult {
    let now = io(deadline::monotonic_now_ns(), "clock")?;
    let armed = io(deadline::arm(now + 3_600_000_000_000, DEADLINE_EXIT), "arm")?;
    io(armed.disarm(), "disarm")?;
    // SAFETY: reads this process's real-time timer.
    let mut current: libc::itimerval = unsafe { std::mem::zeroed() };
    ensure(
        unsafe { libc::getitimer(libc::ITIMER_REAL, &mut current) } == 0,
        "getitimer",
    )?;
    ensure(
        current.it_value.tv_sec == 0 && current.it_value.tv_usec == 0,
        "the timer is still armed",
    )
}

#[test]
fn a_disarmed_deadline_leaves_no_timer() {
    assert_role(role_command("deadline-disarm"));
}

fn alarm_blocked_here() -> bool {
    // SAFETY: only reads the calling thread's mask.
    let mut current: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut current) };
    unsafe { libc::sigismember(&current, libc::SIGALRM) == 1 }
}

/// The last `SIGALRM` of a timer callback already running when the timer was cancelled.
fn deadline_late_alarm() -> RoleResult {
    let now = io(deadline::monotonic_now_ns(), "clock")?;
    let armed = io(deadline::arm(now + 3_600_000_000_000, DEADLINE_EXIT), "arm")?;
    io(armed.disarm(), "disarm")?;
    ensure(!alarm_blocked_here(), "SIGALRM is blocked")?;
    // Delivered to this thread before kill returns: the default action would end the process.
    send_self(libc::SIGALRM)?;
    ensure(!pending_here(libc::SIGALRM), "SIGALRM was not delivered")
}

#[test]
fn a_late_alarm_after_the_disarm_does_not_end_the_process() {
    assert_role(role_command("deadline-late-alarm"));
}

/// The watchdog's monitor is created with `SIGALRM` blocked; an alarm due meanwhile stays
/// pending and still ends the process through the entry thread once it is unblocked.
fn deadline_blocked_spawn() -> RoleResult {
    let now = io(deadline::monotonic_now_ns(), "clock")?;
    let _armed = io(deadline::arm(now + 3_600_000_000_000, DEADLINE_EXIT), "arm")?;
    let inside = io(
        deadline::with_alarm_blocked(|| -> RoleResult {
            let monitor = std::thread::spawn(alarm_blocked_here);
            ensure(
                monitor.join().map_err(|_| "monitor panicked")?,
                "the monitor started with SIGALRM unblocked",
            )?;
            send_self(libc::SIGALRM)?;
            ensure(pending_here(libc::SIGALRM), "the alarm was not held")
        }),
        "blocked spawn",
    )?;
    inside?;
    Err("the held alarm did not end the process after the unblock".into())
}

#[test]
fn a_monitor_starts_with_the_alarm_blocked_and_a_held_alarm_still_ends_the_process() {
    let (code, stdout, stderr) = run(role_command("deadline-blocked-spawn"));
    assert_eq!(
        code,
        Some(DEADLINE_EXIT),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

// ---------------------------------------------------------------- inherited dispositions

fn disposition(signal: libc::c_int) -> libc::sighandler_t {
    // SAFETY: only reads the current action.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    unsafe { libc::sigaction(signal, std::ptr::null(), &mut action) };
    action.sa_sigaction
}

/// Started with `SIG_IGN` inherited for every inbox signal, as a background job of a
/// non-interactive shell inherits it for `SIGINT`: the entry resets the dispositions, so a
/// signal sent before the reader exists stays pending and is taken, and the stop signal works.
fn inherited_ignore() -> RoleResult {
    for signal in [libc::SIGINT, libc::SIGTERM, signals::STOP_SIGNAL] {
        ensure(
            disposition(signal) == libc::SIG_IGN,
            format!("signal {signal} was not inherited ignored"),
        )?;
    }
    io(signals::block_at_entry(), "block")?;
    for signal in [libc::SIGINT, libc::SIGTERM, signals::STOP_SIGNAL] {
        ensure(
            disposition(signal) == libc::SIG_DFL,
            format!("signal {signal} still has its inherited disposition"),
        )?;
    }
    let mut observer = io(signals::SignalObserver::at_entry(), "observer")?;
    send_self(libc::SIGINT)?;
    ensure(pending_here(libc::SIGINT), "the SIGINT was discarded")?;
    let mut reader = io(signals::SignalReader::start(), "reader")?;
    ensure(
        io(reader.recv(), "recv")? == Some(libc::SIGINT),
        "the reader did not take the SIGINT",
    )?;
    let (_, consumed) = io(reader.stop(), "stop")?;
    let left = io(observer.unconsumed(&consumed), "final check")?;
    ensure(left.is_empty(), format!("unconsumed {left:?}"))
}

#[test]
fn an_inherited_ignored_disposition_is_reset_at_entry() {
    use std::os::unix::process::CommandExt;
    let mut command = role_command("inherited-ignore");
    // SAFETY: only async-signal-safe sigaction calls between fork and exec.
    unsafe {
        command.pre_exec(|| {
            for signal in [libc::SIGINT, libc::SIGTERM, signals::STOP_SIGNAL] {
                if libc::signal(signal, libc::SIG_IGN) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    assert_role(command);
}

// ---------------------------------------------------------------- restart receipt

#[cfg(target_arch = "aarch64")]
#[test]
fn a_restart_receipt_is_written_through_the_verified_directory_and_read_back() {
    use core_instance::{
        ConfigIdentity,
        handoff::{boot::BootFailure, receipt::RestartBootReceipt},
    };
    let dir = tempfile::tempdir().unwrap();
    let config = ConfigIdentity::new(&dir.path().join("config")).unwrap();
    assert_eq!(config.read_restart_receipt().unwrap(), None);
    let mut receipt = RestartBootReceipt::restarting(&config, "restart".into(), 1, 2).unwrap();
    config.write_restart_receipt(&receipt).unwrap();
    assert_eq!(
        config.read_restart_receipt().unwrap().as_ref(),
        Some(&receipt)
    );
    receipt.failed(BootFailure::Terminate, None).unwrap();
    config.write_restart_receipt(&receipt).unwrap();
    assert_eq!(config.read_restart_receipt().unwrap(), Some(receipt));
    let mode = std::fs::metadata(config.restart_receipt_path()).unwrap();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode.permissions()) & 0o7777,
        0o600
    );
}
