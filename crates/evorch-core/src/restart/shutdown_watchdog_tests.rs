//! Numeric/observation/lifetime units, not the production-composition positives.
use crate::lifecycle::shutdown_watchdog::test_clock::{self, Decision, TestClock};
use std::sync::{Arc, Barrier};
#[path = "shutdown_watchdog_sink_tests.rs"]
mod sink_tests;

const NORMAL: u64 = test_clock::NORMAL_NS;
const PLANNED: u64 = test_clock::PLANNED_NS;
const NORMAL_KIND: test_clock::Kind = test_clock::Kind::Normal;
const PLANNED_KIND: test_clock::Kind = test_clock::Kind::Planned;

#[test]
fn deadline_is_armed_once_then_only_ever_shortened() {
    let state = Decision::new();
    assert!(state.arm(17, NORMAL_KIND));
    assert_eq!(test_clock::parts(state.get()), (NORMAL + 17, NORMAL_KIND));
    // A later or equal candidate never extends, whatever its kind.
    assert!(!state.arm(99_000_000_000, NORMAL_KIND));
    assert!(!state.arm(75_000_000_017, PLANNED_KIND));
    assert_eq!(test_clock::parts(state.get()), (NORMAL + 17, NORMAL_KIND));
    // An earlier one shortens it and carries its own diagnostic kind.
    assert!(state.arm(700, PLANNED_KIND));
    assert_eq!(
        test_clock::parts(state.get()),
        (PLANNED + 700, PLANNED_KIND)
    );
    assert!(!state.arm(0, NORMAL_KIND));
    assert!(!state.arm(800, PLANNED_KIND));
    assert_eq!(
        test_clock::parts(state.get()),
        (PLANNED + 700, PLANNED_KIND)
    );
    assert!(!state.expire(PLANNED + 699));
    assert!(state.expire(PLANNED + 700));
    // Terminal states cannot be re-armed.
    assert!(!state.arm(0, PLANNED_KIND));
    assert_eq!(state.get(), test_clock::EXPIRED_STATE);
}
#[test]
fn overflow_fails_closed_for_both_kinds() {
    for (now, kind) in [
        (u64::MAX, PLANNED_KIND),
        (u64::MAX - PLANNED, PLANNED_KIND),
        (u64::MAX - PLANNED - 1, PLANNED_KIND),
        (u64::MAX, NORMAL_KIND),
        (u64::MAX / 2, NORMAL_KIND),
    ] {
        let state = Decision::new();
        assert!(state.arm(now, kind));
        assert_eq!(test_clock::parts(state.get()), (1, kind));
        assert!(state.expire(now));
    }
    // An overflowing later event still only shortens.
    let state = Decision::new();
    state.arm(0, NORMAL_KIND);
    assert!(state.arm(u64::MAX, PLANNED_KIND));
    assert_eq!(test_clock::parts(state.get()), (1, PLANNED_KIND));
}
#[test]
fn completion_just_before_the_deadline_wins_but_at_the_deadline_cannot() {
    for (kind, budget) in [(NORMAL_KIND, NORMAL), (PLANNED_KIND, PLANNED)] {
        let before = Decision::new();
        before.arm(0, kind);
        assert!(before.complete(budget - 1_000_000));
        assert!(!before.expire(budget));
        assert_eq!(before.get(), test_clock::COMPLETED_STATE);
        let at = Decision::new();
        at.arm(0, kind);
        assert!(!at.complete(budget));
        assert!(at.expire(budget));
        assert_eq!(at.get(), test_clock::EXPIRED_STATE);
    }
}
#[test]
fn terminal_cas_race_has_exactly_one_winner() {
    let state = Arc::new(Decision::new());
    state.arm(0, PLANNED_KIND);
    let start = Arc::new(Barrier::new(3));
    let a = state.clone();
    let ba = start.clone();
    let complete = std::thread::spawn(move || {
        ba.wait();
        a.complete(PLANNED - 1_000_000)
    });
    let b = state.clone();
    let bb = start.clone();
    let expire = std::thread::spawn(move || {
        bb.wait();
        b.expire(PLANNED)
    });
    start.wait();
    assert_ne!(complete.join().unwrap(), expire.join().unwrap());
    assert!([test_clock::COMPLETED_STATE, test_clock::EXPIRED_STATE].contains(&state.get()));
}
#[test]
fn signal_alone_arms_the_ordinary_budget_and_capture_alone_arms_nothing() {
    let clock = TestClock::default();
    let observer = clock.observer();
    observer.capture_started();
    clock.advance_to(100_000_000_000, &observer);
    assert_eq!(test_clock::deadline(&observer), test_clock::DORMANT_STATE);
    let clock = TestClock::default();
    let observer = clock.observer();
    clock.advance_to(5, &observer);
    test_clock::signal(&observer);
    assert_eq!(
        test_clock::parts(test_clock::deadline(&observer)),
        (NORMAL + 5, NORMAL_KIND)
    );
}
#[test]
fn teardown_arms_the_ordinary_budget_without_a_signal_and_never_extends_or_forges() {
    let clock = TestClock::default();
    let observer = clock.observer();
    clock.advance_to(7, &observer);
    observer.teardown_started();
    assert_eq!(
        test_clock::parts(test_clock::deadline(&observer)),
        (NORMAL + 7, NORMAL_KIND)
    );
    clock.advance_to(900, &observer);
    observer.teardown_started();
    test_clock::signal(&observer);
    assert_eq!(
        test_clock::parts(test_clock::deadline(&observer)),
        (NORMAL + 7, NORMAL_KIND),
        "a repeat or a later signal never renews the ordinary budget"
    );
    // The teardown was not a signal: capture still waits for a real one.
    observer.capture_started();
    assert_eq!(
        test_clock::parts(test_clock::deadline(&observer)),
        (PLANNED + 900, PLANNED_KIND),
        "the real signal that followed, with the capture, shortens it"
    );
    let clock = TestClock::default();
    let observer = clock.observer();
    observer.teardown_started();
    observer.capture_started();
    assert_eq!(
        test_clock::parts(test_clock::deadline(&observer)),
        (NORMAL, NORMAL_KIND),
        "teardown plus capture is not a signal: no planned deadline"
    );
}
#[test]
fn capture_and_signal_are_order_independent_and_a_duplicate_does_not_extend() {
    for signal_first in [false, true] {
        let clock = TestClock::default();
        let observer = clock.observer();
        if signal_first {
            test_clock::signal(&observer);
            assert_eq!(
                test_clock::parts(test_clock::deadline(&observer)),
                (NORMAL, NORMAL_KIND)
            );
        } else {
            observer.capture_started();
            assert_eq!(test_clock::deadline(&observer), test_clock::DORMANT_STATE);
        }
        clock.advance_to(700, &observer);
        if signal_first {
            observer.capture_started();
        } else {
            test_clock::signal(&observer);
        }
        assert_eq!(
            test_clock::parts(test_clock::deadline(&observer)),
            (PLANNED + 700, PLANNED_KIND)
        );
        clock.advance_to(900, &observer);
        test_clock::signal(&observer);
        observer.capture_started();
        assert_eq!(
            test_clock::parts(test_clock::deadline(&observer)),
            (PLANNED + 700, PLANNED_KIND)
        );
    }
}
#[test]
fn a_late_capture_never_extends_a_shorter_remaining_ordinary_budget() {
    let clock = TestClock::default();
    let observer = clock.observer();
    test_clock::signal(&observer);
    clock.advance_to(NORMAL - 2_000_000_000, &observer);
    observer.capture_started();
    assert_eq!(
        test_clock::parts(test_clock::deadline(&observer)),
        (NORMAL, NORMAL_KIND),
        "2 s remain: the planned 10 s must not push the deadline out"
    );
}
#[test]
fn simultaneous_observation_cannot_lose_both_bits() {
    let clock = TestClock::default();
    let observer = clock.observer();
    let start = Arc::new(Barrier::new(3));
    let a = observer.clone();
    let ba = start.clone();
    let capture = std::thread::spawn(move || {
        ba.wait();
        a.capture_started();
    });
    let b = observer.clone();
    let bb = start.clone();
    let signal = std::thread::spawn(move || {
        bb.wait();
        test_clock::signal(&b);
    });
    start.wait();
    capture.join().unwrap();
    signal.join().unwrap();
    assert_eq!(
        test_clock::parts(test_clock::deadline(&observer)),
        (PLANNED, PLANNED_KIND)
    );
}
#[test]
fn before_capture_completion_wakes_parked_thread_and_reports_missing_wiring() {
    let result = TestClock::default()
        .run((), |(), _, _| Ok(()))
        .unwrap_or_else(|failure| panic!("setup: {}", failure.error));
    assert_eq!(
        result.unwrap_err().to_string(),
        "planned shutdown watchdog wiring incomplete"
    );
}
#[test]
fn wiring_receipts_never_replace_the_original_error() {
    let result: std::io::Result<()> = TestClock::default()
        .run((), |(), _, _| Err(std::io::Error::from_raw_os_error(17)))
        .unwrap_or_else(|failure| panic!("setup: {}", failure.error));
    assert_eq!(result.unwrap_err().raw_os_error(), Some(17));
}
#[test]
fn runtime_unwind_still_completes_and_joins_after_drop() {
    let result = std::panic::catch_unwind(|| {
        let _: Result<std::io::Result<()>, _> =
            TestClock::default().run((), |(), _, _| panic!("entry panic"));
    });
    assert!(result.is_err());
}
#[test]
fn runtime_drop_unit_child_is_killed_only_by_os_watchdog() {
    // `planned`: capture + signal. `bare`: no signal and no capture at all;
    // only the product's teardown (here the outer lifetime) starts the clock.
    for (case, text, absent) in [
        (
            "planned",
            "planned shutdown exceeded 10s",
            "shutdown exceeded 85s",
        ),
        ("bare", "shutdown exceeded 85s", "planned shutdown"),
    ] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "restart::shutdown_watchdog_tests::runtime_drop_unit_child",
                "--ignored",
                "--nocapture",
            ])
            .env("TOKIO_WORKER_THREADS", "2")
            .env("EVORCH_WATCHDOG_UNIT_CASE", case)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(74), "{case}: {stderr}");
        assert!(stderr.contains(text), "{case}: {stderr}");
        assert!(!stderr.contains(absent), "{case}: {stderr}");
    }
}
#[test]
#[ignore = "subprocess-only unit: deliberately terminates with _exit(74)"]
fn runtime_drop_unit_child() {
    struct DropEvent(Option<std::sync::mpsc::Sender<()>>);
    impl Drop for DropEvent {
        fn drop(&mut self) {
            let _ = self.0.take().unwrap().send(());
        }
    }
    let clock = TestClock::default();
    let bare = std::env::var("EVORCH_WATCHDOG_UNIT_CASE").is_ok_and(|case| case == "bare");
    let controlled = clock.clone();
    let (drop_entered, drop_seen) = std::sync::mpsc::channel();
    let (worker_entered, worker_seen) = std::sync::mpsc::channel();
    let (release, blocked) = std::sync::mpsc::channel::<()>();
    let _: std::io::Result<()> = clock
        .run((), |(), runtime, observer| {
            let (task_entered, task_seen) = std::sync::mpsc::channel();
            runtime.spawn(async move {
                let _on_drop = DropEvent(Some(drop_entered));
                task_entered.send(()).unwrap();
                std::future::pending::<()>().await;
            });
            runtime.spawn_blocking(move || {
                worker_entered.send(()).unwrap();
                blocked.recv().unwrap();
            });
            task_seen.recv().unwrap();
            worker_seen.recv().unwrap();
            let due = if bare {
                NORMAL
            } else {
                observer.capture_started();
                test_clock::signal(&observer);
                assert_eq!(
                    test_clock::parts(test_clock::deadline(&observer)),
                    (PLANNED, PLANNED_KIND)
                );
                PLANNED
            };
            std::thread::spawn(move || {
                let _keep_worker_blocked = release;
                drop_seen.recv().unwrap();
                controlled.advance_to(due, &observer);
                // Keep the worker blocked until process exit, including after advance.
                loop {
                    std::thread::park();
                }
            });
            Ok(())
        })
        .unwrap_or_else(|failure| panic!("setup: {}", failure.error));
    panic!("runtime Drop returned despite the blocked worker");
}

#[cfg(target_os = "linux")]
fn signal_hook_child(case: &str) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "restart::shutdown_watchdog_tests::real_inbox_hook_child",
            "--ignored",
            "--nocapture",
        ])
        .env("EVORCH_MASKED_TEST_CHILD", "1")
        .env("EVORCH_WATCHDOG_UNIT_CASE", case)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{case}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
#[cfg(target_os = "linux")]
#[test]
fn real_inbox_received_and_stopped_hooks_cover_both_event_orders() {
    for case in [
        "received-signal-first",
        "received-capture-first",
        "stopped-signal-first",
        "stopped-capture-first",
    ] {
        signal_hook_child(case);
    }
}
#[cfg(target_os = "linux")]
#[test]
fn real_signal_between_before_hook_and_read_is_not_lost_before_capture() {
    signal_hook_child("between-hook-and-read");
}
#[cfg(target_os = "linux")]
#[test]
#[ignore = "subprocess-only: existing entry shim blocks real process signals"]
fn real_inbox_hook_child() {
    use crate::lifecycle::OperatorSignals;
    use std::os::fd::AsRawFd;
    let case = std::env::var("EVORCH_WATCHDOG_UNIT_CASE").unwrap();
    let mask = crate::signal_test_entry::mask();
    let inbox = mask.inbox().unwrap();
    let probe = mask.inbox().unwrap();
    assert!(!probe.is_pending().unwrap());
    let clock = TestClock::default();
    // No watcher races the reader here: this proves the reader hooks, not poll.
    let observer = clock.observer();
    let send = || {
        rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::TERM)
            .unwrap();
    };
    if case == "between-hook-and-read" {
        let signals = observer
            .read_pending(inbox.as_raw_fd(), || {
                // The wrapper's before hook has already found an empty inbox.
                assert!(!inbox.is_pending().unwrap());
                send();
                assert!(inbox.is_pending().unwrap());
                inbox.read_pending()
            })
            .unwrap();
        assert!(!signals.is_empty());
        assert!(!probe.is_pending().unwrap());
        assert_eq!(
            test_clock::parts(test_clock::deadline(&observer)),
            (NORMAL, NORMAL_KIND)
        );
        clock.advance_to(700, &observer);
        observer.capture_started();
        assert_eq!(
            test_clock::parts(test_clock::deadline(&observer)),
            (PLANNED + 700, PLANNED_KIND)
        );
        return;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let mut signals = OperatorSignals::from_inbox(inbox).unwrap();
    signals.set_shutdown_watchdog(observer.clone()).unwrap();
    let signal_first = case.ends_with("signal-first");
    if !signal_first {
        observer.capture_started();
    }
    if case.starts_with("stopped-") {
        let stopped = signals.stop().unwrap();
        send();
        assert!(stopped.check_pending().is_err());
        assert!(!probe.is_pending().unwrap());
        // check_pending consumed first; received returns via its shutdown latch.
        runtime.block_on(signals.received());
        drop(stopped);
    } else {
        send();
        runtime.block_on(signals.received());
        assert!(!probe.is_pending().unwrap());
    }
    if signal_first {
        assert_eq!(
            test_clock::parts(test_clock::deadline(&observer)),
            (NORMAL, NORMAL_KIND)
        );
        clock.advance_to(700, &observer);
        observer.capture_started();
        assert_eq!(
            test_clock::parts(test_clock::deadline(&observer)),
            (PLANNED + 700, PLANNED_KIND)
        );
    } else {
        assert_eq!(
            test_clock::parts(test_clock::deadline(&observer)),
            (PLANNED, PLANNED_KIND)
        );
    }
}

#[test]
fn completed_outer_lifetime_joins_before_late_clock_and_never_expires() {
    let clock = TestClock::default();
    let mut saved = None;
    let result = clock
        .run((), |(), _, observer| {
            test_clock::wire(&observer);
            observer.capture_started();
            test_clock::signal(&observer);
            clock.advance_to(9_999_000_000, &observer);
            saved = Some(observer);
            Ok("normal cleanup")
        })
        .unwrap_or_else(|failure| panic!("setup: {}", failure.error))
        .unwrap();
    assert_eq!(result, "normal cleanup");
    let observer = saved.unwrap();
    assert_eq!(test_clock::deadline(&observer), test_clock::COMPLETED_STATE);
    clock.advance_to(10_000_000_000, &observer);
    assert_eq!(test_clock::deadline(&observer), test_clock::COMPLETED_STATE);
}
fn next_wait(
    probes: &std::sync::mpsc::Receiver<test_clock::WaitProbe>,
    accept: impl Fn(&test_clock::WaitProbe) -> bool,
) -> test_clock::WaitProbe {
    // A blocking receive of the watcher's own report: no polling, no timeout.
    loop {
        let wait = probes.recv().expect("the watcher is alive");
        if accept(&wait) {
            return wait;
        }
    }
}
#[test]
fn one_observation_alone_matches_its_contract_over_virtual_time() {
    let clock = TestClock::default();
    clock
        .run((), |(), _, observer| {
            test_clock::wire(&observer);
            observer.capture_started();
            clock.advance_to(100_000_000_000, &observer);
            assert_eq!(test_clock::deadline(&observer), test_clock::DORMANT_STATE);
            Ok(())
        })
        .unwrap_or_else(|failure| panic!("setup: {}", failure.error))
        .unwrap();
    // A signal alone no longer dies at the planned 10 s: only the ordinary
    // budget runs, and finishing inside it completes normally.
    let clock = TestClock::default();
    let mut saved = None;
    clock
        .run((), |(), _, observer| {
            test_clock::wire(&observer);
            test_clock::signal(&observer);
            clock.advance_to(PLANNED + 1, &observer);
            clock.advance_to(NORMAL - 1_000_000, &observer);
            assert_eq!(
                test_clock::parts(test_clock::deadline(&observer)),
                (NORMAL, NORMAL_KIND)
            );
            saved = Some(observer);
            Ok(())
        })
        .unwrap_or_else(|failure| panic!("setup: {}", failure.error))
        .unwrap();
    assert_eq!(
        test_clock::deadline(&saved.unwrap()),
        test_clock::COMPLETED_STATE
    );
}
#[test]
fn real_clock_wait_after_a_signal_alone_is_bounded_and_ignores_the_inbox() {
    let (sender, probes) = test_clock::probe();
    test_clock::run_real_clock(sender, (), |(), _, observer| {
        test_clock::wire(&observer);
        test_clock::signal(&observer);
        let wait = next_wait(&probes, |wait| wait.deadline.is_some());
        assert_eq!(wait.deadline.map(|(_, kind)| kind), Some(NORMAL_KIND));
        assert!(!wait.inbox, "an unconsumed signal must not be polled again");
        assert!(
            0 < wait.timeout_ms && wait.timeout_ms <= 85_000,
            "{}",
            wait.timeout_ms
        );
        Ok(())
    })
    .unwrap_or_else(|failure| panic!("setup: {}", failure.error))
    .unwrap();
}
#[test]
fn real_clock_wait_after_a_teardown_alone_is_bounded_and_watches_the_inbox() {
    let (sender, probes) = test_clock::probe();
    test_clock::run_real_clock(sender, (), |(), _, observer| {
        test_clock::wire(&observer);
        observer.watch_signals();
        observer.teardown_started();
        let wait = next_wait(&probes, |wait| wait.deadline.is_some());
        assert_eq!(wait.deadline.map(|(_, kind)| kind), Some(NORMAL_KIND));
        assert!(wait.inbox, "a signal after the teardown must still be seen");
        assert!(
            0 < wait.timeout_ms && wait.timeout_ms <= 85_000,
            "{}",
            wait.timeout_ms
        );
        Ok(())
    })
    .unwrap_or_else(|failure| panic!("setup: {}", failure.error))
    .unwrap();
}
#[test]
fn a_capture_after_a_signal_the_watcher_saw_moves_its_wait_to_the_planned_deadline() {
    use std::io::Write;
    let (sender, probes) = test_clock::probe();
    let clock = TestClock::with_probe(sender);
    let (inbox, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
    clock
        .run_with_peer((), inbox, |(), _, observer| {
            test_clock::wire(&observer);
            observer.watch_signals();
            clock.advance_to(1_000_000_000, &observer);
            // Readable inbox: the watcher itself observes it; nobody else does.
            peer.write_all(&[1]).unwrap();
            let first = next_wait(&probes, |wait| wait.deadline.is_some());
            assert_eq!(
                first,
                test_clock::WaitProbe {
                    inbox: false,
                    deadline: Some((1_000_000_000 + NORMAL, NORMAL_KIND)),
                    timeout_ms: -1,
                }
            );
            // No clock move and no notify: only the capture's own unpark.
            observer.capture_started();
            let second = next_wait(&probes, |wait| {
                wait.deadline.is_some_and(|(_, kind)| kind == PLANNED_KIND)
            });
            assert_eq!(
                second.deadline,
                Some((1_000_000_000 + PLANNED, PLANNED_KIND))
            );
            assert!(!second.inbox);
            Ok(())
        })
        .unwrap_or_else(|failure| panic!("setup: {}", failure.error))
        .unwrap();
}
#[test]
fn watcher_observes_a_real_sigterm_itself_while_the_reader_is_stopped_and_expires() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "restart::shutdown_watchdog_tests::watcher_real_sigterm_child",
            "--ignored",
            "--nocapture",
        ])
        .env("EVORCH_MASKED_TEST_CHILD", "1")
        .env("TOKIO_WORKER_THREADS", "2")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(74), "{stderr}");
    assert!(stderr.contains("shutdown exceeded 85s"), "{stderr}");
    assert!(!stderr.contains("planned shutdown"), "{stderr}");
}
#[test]
#[ignore = "subprocess-only: real SIGTERM, then deliberately terminates with _exit(74)"]
fn watcher_real_sigterm_child() {
    let mask = crate::signal_test_entry::mask();
    let inbox = mask.inbox().unwrap();
    let (sender, probes) = test_clock::probe();
    let clock = TestClock::with_probe(sender);
    let controlled = clock.clone();
    let _: std::io::Result<()> = clock
        .run_with_inbox((), inbox, |(), _, _inbox, observer| {
            // The reader never runs: this inbox is held, unread, by this closure.
            observer.watch_signals();
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::TERM)
                .unwrap();
            let wait = next_wait(&probes, |wait| wait.deadline.is_some());
            assert_eq!(wait.deadline, Some((NORMAL, NORMAL_KIND)));
            assert!(!wait.inbox);
            controlled.advance_to(NORMAL, &observer);
            loop {
                std::thread::park();
            }
        })
        .unwrap_or_else(|failure| panic!("setup: {}", failure.error));
    panic!("expiry returned");
}
#[test]
fn closed_synthetic_fd_is_hup_not_a_shutdown_observation() {
    use std::os::fd::AsRawFd;
    let (socket, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    drop(peer);
    // Linux returns POLLIN|POLLHUP for EOF. Neither reader hook nor watcher
    // may mistake that for a real signal; this is strictly a poll leaf unit.
    assert_eq!(
        test_clock::poll_unit(socket.as_raw_fd()),
        (false, false, true)
    );
}

#[test]
fn mandatory_watchdog_setup_failure_returns_the_unconsumed_context() {
    let context = Box::new(String::from("unconsumed planned boot context"));
    let address = std::ptr::from_ref(context.as_ref());
    match TestClock::default().run_invalid_inbox(context) {
        Ok(_) => panic!("invalid mandatory fd must fail before Runtime / entry"),
        Err(failure) => {
            assert_eq!(failure.error.raw_os_error(), Some(9)); // EBADF
            assert_eq!(std::ptr::from_ref(failure.context.as_ref()), address);
            assert_eq!(*failure.context, "unconsumed planned boot context");
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn darwin_child(test: &str, entry: &str, case: &str) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("restart::shutdown_watchdog_tests::{test}"),
            "--ignored",
            "--nocapture",
        ])
        .env("EVORCH_MASKED_TEST_CHILD", entry)
        .env("EVORCH_WATCHDOG_UNIT_CASE", case)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{case}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
/// The darwin reader forwards a signal it took; reading it from the pipe is the receipt, and
/// the watchdog hook publishes it, before or after a capture.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn darwin_reader_receipt_publishes_the_signal_in_both_event_orders() {
    for case in ["signal-first", "capture-first"] {
        darwin_child("darwin_reader_hook_child", "1", case);
    }
}
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
#[ignore = "subprocess-only: the entry shim blocks real process signals"]
fn darwin_reader_hook_child() {
    use crate::lifecycle::OperatorSignals;
    let case = std::env::var("EVORCH_WATCHDOG_UNIT_CASE").unwrap();
    let clock = TestClock::default();
    let observer = clock.observer();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let mut signals = OperatorSignals::new(crate::signal_test_entry::mask()).unwrap();
    signals.set_shutdown_watchdog(observer.clone()).unwrap();
    let signal_first = case == "signal-first";
    if !signal_first {
        observer.capture_started();
    }
    rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::TERM)
        .unwrap();
    runtime.block_on(signals.received());
    assert_eq!(signals.receipts(), 1);
    if signal_first {
        assert_eq!(
            test_clock::parts(test_clock::deadline(&observer)),
            (NORMAL, NORMAL_KIND)
        );
        clock.advance_to(700, &observer);
        observer.capture_started();
        assert_eq!(
            test_clock::parts(test_clock::deadline(&observer)),
            (PLANNED + 700, PLANNED_KIND)
        );
    } else {
        assert_eq!(
            test_clock::parts(test_clock::deadline(&observer)),
            (PLANNED, PLANNED_KIND)
        );
    }
}
/// A `SIGTERM` already pending when the entry registers the watchdog's kqueue is not reported
/// by the kqueue itself; the entry's `sigpending` check makes the watcher see it anyway, and the
/// reader still takes it exactly once.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn darwin_watcher_sees_a_signal_pending_before_entry_and_the_reader_takes_it_once() {
    darwin_child("darwin_pending_at_entry_child", "pending-term", "pending");
}
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
#[ignore = "subprocess-only: the entry shim raises SIGTERM before registering the kqueue"]
fn darwin_pending_at_entry_child() {
    use crate::lifecycle::OperatorSignals;
    let inbox = crate::signal_test_entry::mask().inbox().unwrap();
    let (sender, probes) = test_clock::probe();
    TestClock::with_probe(sender)
        .run_with_inbox((), inbox, |(), runtime, inbox, observer| {
            test_clock::wire(&observer);
            observer.watch_signals();
            let wait = next_wait(&probes, |wait| wait.deadline.is_some());
            assert_eq!(wait.deadline, Some((NORMAL, NORMAL_KIND)));
            assert!(!wait.inbox, "an observed signal is not polled again");
            let _entered = runtime.enter();
            let mut signals = OperatorSignals::from_inbox(inbox)?;
            runtime.block_on(signals.received());
            assert_eq!(signals.receipts(), 1);
            Ok(())
        })
        .unwrap_or_else(|failure| panic!("setup: {}", failure.error))
        .unwrap();
}
