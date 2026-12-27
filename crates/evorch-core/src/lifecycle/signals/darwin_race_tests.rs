//! ADR 0054 step 5: the final-signal race with the Tokio consumer held. The reader forwards a
//! signal while the lifecycle does not read it (a barrier the test owns), then the planned exec
//! stops the reader: the exec must be refused, the shutdown is still delivered, and the restored
//! reader keeps reading.
use super::*;

fn masked_child(case: &str) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "lifecycle::signals::race_tests::held_consumer_child",
            "--ignored",
            "--nocapture",
        ])
        .env("EVORCH_MASKED_TEST_CHILD", "1")
        .env("EVORCH_SIGNAL_RACE_CASE", case)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{case}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_signal_forwarded_while_the_consumer_is_held_refuses_the_exec_and_restores_the_reader() {
    masked_child("forwarded");
}

/// Blocks until the descriptor is readable: the event, with no timeout (the runner owns hangs).
fn readable(fd: RawFd) {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd; -1 waits for the event itself.
    loop {
        match unsafe { libc::poll(&mut poll, 1, -1) } {
            1 => return,
            -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            n => panic!("poll: {n} {}", io::Error::last_os_error()),
        }
    }
}

#[test]
#[ignore = "subprocess-only: the entry shim blocks the shutdown signals before libtest"]
fn held_consumer_child() {
    assert_eq!(
        std::env::var("EVORCH_SIGNAL_RACE_CASE").unwrap(),
        "forwarded"
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let signals = OperatorSignals::new(crate::signal_test_entry::mask()).unwrap();
    let (release, held) = tokio::sync::oneshot::channel::<()>();
    let mut consumer = signals.clone();
    let consumer = runtime.spawn(async move {
        held.await.unwrap();
        consumer.received().await;
        consumer
    });
    let send = || {
        rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::TERM)
            .unwrap();
    };
    send();
    // The reader took the signal and forwarded it; the held consumer has not read it.
    readable(signals.forwarded());
    assert_eq!(signals.receipts(), 0);
    let stopped = signals.stop().unwrap();
    assert!(stopped.exec_pending().unwrap(), "the exec must be refused");
    assert!(stopped.check_pending().is_err());
    assert_eq!(signals.receipts(), 1, "the forwarded signal was latched");
    drop(stopped);
    release.send(()).unwrap();
    let mut consumer = runtime.block_on(consumer).unwrap();
    // The restored reader forwards the next signal to the lifecycle.
    send();
    assert_eq!(runtime.block_on(consumer.next_receipt(1)), Some(2));
}
