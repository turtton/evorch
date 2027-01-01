//! Real macOS tests of the primitives (ADR 0054 step 1, "Tests"): build identity, signals and
//! the restart receipt.
//!
//! Each scenario must start in a single-threaded process, which a libtest test never is. The
//! test therefore runs this test binary again with `EVORCH_DARWIN_ROLE` set; a Mach-O
//! constructor (`__mod_init_func`) runs the role before libtest's `main` exists and `_exit`s with
//! its result. The test waits for the child's end of file and exit status (no sleeps or
//! timeouts; nextest bounds a hang).
#![cfg(target_os = "macos")]

use core_instance::platform::darwin::{image, signals};
use std::{
    fs,
    io::ErrorKind,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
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
        "image" => pinned_image(),
        "watchdog-first" => watchdog_first(),
        "reader-once" => reader_once(),
        "reader-flood" => reader_flood(),
        "observer-held" => observer_held(),
        "inherited-ignore" => inherited_ignore(),
        other => Err(format!("unknown role {other}")),
    }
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
