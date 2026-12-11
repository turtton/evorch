//! Starting a successor core under a held launch guard, with real processes
//! (the control-socket rig of `process.rs`). The guard holder is this test
//! process; "B" is a separate client process of the same config directory that
//! would start a core itself if it ever got the launch guard.
//!
//! Waiting is done on events (control-socket acknowledgements, pidfds, the
//! launcher's own readiness result). The two outcomes that only a deadline can
//! produce run on virtual time: `NotAnswering`, and a child that stays alive
//! with nobody reaping it. Reaping a real process is real time, so its exit is
//! observed as an event.
#![cfg(target_os = "linux")]
use core_instance::{InstanceError, LaunchGuard};
use core_launcher::{
    BudgetError, CoreBinary, CrashBudget, LaunchError, Launcher,
    successor::{EnvPolicy, Readiness, Reaped, Successor, wait_lifetime_free},
};
use std::{
    fs,
    io::{Read, Write},
    os::unix::net::UnixListener,
    path::PathBuf,
    process::ExitStatus,
    time::Duration,
};
use workbench_protocol::handshake::*;

mod support;
use support::*;

/// A child forked by another test holds a copy of a lock's open file description
/// until it execs, so a lock that was just released can look busy. The tests of
/// this file therefore run one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Safety valve only: every wait below ends on an event long before this.
const VALVE: Duration = Duration::from_secs(120);

fn runtime(paused: bool) -> tokio::runtime::Runtime {
    let mut builder = tokio::runtime::Builder::new_current_thread();
    builder.enable_all();
    if paused {
        builder.start_paused(true);
    }
    builder.build().unwrap()
}
fn harness() -> CoreBinary {
    CoreBinary::explicit(&binary()).unwrap()
}
fn flag(r: &Rig, name: &str) {
    fs::write(r.config.join(name), b"").unwrap();
}
fn unflag(r: &Rig, name: &str) {
    fs::remove_file(r.config.join(name)).unwrap();
}
fn recent(r: &Rig) -> u32 {
    CrashBudget::recent_crashes(r.identity().config_dir()).unwrap()
}
fn pid(peer: &Peer) -> u32 {
    peer.event["pid"].as_u64().unwrap() as u32
}
fn guard_is_held(r: &Rig) -> bool {
    matches!(
        LaunchGuard::acquire(&r.identity()),
        Err(InstanceError::AlreadyRunning)
    )
}
/// Walks a freshly spawned core through its control points up to ready.
fn bring_up(r: &Rig) -> Peer {
    let mut core = r.accept("inherited");
    core.ack();
    core.next("adopted");
    r.ready(&mut core);
    core
}
/// Runs `wait_ready` on its own thread so the controller can answer the
/// core's control points meanwhile.
fn ready_while<T>(
    launcher: &Launcher,
    guard: &LaunchGuard,
    successor: &mut Successor,
    within: Duration,
    paused: bool,
    controller: impl FnOnce() -> T,
) -> (Readiness, T) {
    std::thread::scope(|s| {
        let waiting = s.spawn(|| {
            runtime(paused)
                .block_on(successor.wait_ready(launcher, guard, within))
                .unwrap()
        });
        let driven = controller();
        (waiting.join().unwrap(), driven)
    })
}
/// A successor that dies after adopting the guard, as a build that cannot start.
fn failing_successor(r: &Rig, launcher: &Launcher, guard: &LaunchGuard) -> ExitStatus {
    flag(r, "fail-before-ready");
    let mut successor = launcher
        .spawn_under(guard, &harness(), &EnvPolicy::current())
        .unwrap();
    let (readiness, mut core) = ready_while(launcher, guard, &mut successor, VALVE, false, || {
        let mut core = r.accept("inherited");
        core.ack();
        core.next("adopted");
        core.ack();
        core
    });
    core.core = false;
    unflag(r, "fail-before-ready");
    let Readiness::Exited(status) = readiness else {
        panic!("the core must have exited: {readiness:?}");
    };
    // Exited is final: asking again neither changes the answer nor counts it again.
    let before = recent(r);
    let again = runtime(false)
        .block_on(successor.wait_ready(launcher, guard, VALVE))
        .unwrap();
    assert_eq!(again, Readiness::Exited(status));
    assert_eq!(recent(r), before);
    status
}
/// B reports waiting for the launch guard until it can join a core; returns
/// the event it ends on, having seen nothing but waiting before it.
fn b_until(b: &mut Peer, last: &str) {
    loop {
        b.ack();
        b.receive();
        let stage = b.event["stage"].as_str().unwrap().to_owned();
        if stage == last {
            return;
        }
        assert_eq!(stage, "waiting-launch", "{:?}", b.event);
    }
}

#[test]
fn a_waiting_client_joins_the_successor_and_never_starts_a_core() {
    let _serial = serial();
    let r = Rig::new();
    let launcher = local_launcher(&r);
    let guard = LaunchGuard::acquire(&r.identity()).unwrap();
    let (mut client, mut b) = r.client(&r.config);
    b.next("waiting-launch");

    let mut successor = launcher
        .spawn_under(&guard, &harness(), &EnvPolicy::current())
        .unwrap();
    let (readiness, core) = ready_while(&launcher, &guard, &mut successor, VALVE, false, || {
        bring_up(&r)
    });
    assert_eq!(readiness, Readiness::Ready);
    assert_eq!(successor.pid(), pid(&core));
    assert!(successor.try_alive());

    // The guard is still ours, yet B reaches the successor and starts nothing.
    assert!(guard_is_held(&r));
    b_until(&mut b, "connected");
    let epoch = b.event["value"].clone();
    b.ack();
    assert!(client.0.wait().unwrap().success());
    let connected = runtime(false)
        .block_on(launcher.connect_existing(VALVE))
        .unwrap()
        .expect("the successor answers");
    assert_eq!(
        connected.client.server_hello().instance_epoch.0 as u32,
        epoch
    );
    // T-L7: the kernel names the successor as the other end.
    assert_eq!(connected.peer_pid, Some(pid(&core)));
    drop(guard);
}

#[test]
fn a_successor_that_dies_before_ready_keeps_the_guard_until_the_current_build_starts_once() {
    let _serial = serial();
    let r = Rig::new();
    let launcher = local_launcher(&r);
    let guard = LaunchGuard::acquire(&r.identity()).unwrap();
    let (mut client, mut b) = r.client(&r.config);
    b.next("waiting-launch");

    let status = failing_successor(&r, &launcher, &guard);
    assert_eq!(status.code(), Some(1));
    assert_eq!(recent(&r), 1, "a failed start counts once");
    // Guard unbroken: B is still waiting, and has not started a core.
    assert!(guard_is_held(&r));
    b.ack();
    b.receive();
    assert_eq!(b.event["stage"], "waiting-launch", "{:?}", b.event);

    // Start current build: the old binary starts exactly once, under the same guard.
    let mut current = launcher
        .spawn_under(&guard, launcher.binary(), &EnvPolicy::current())
        .unwrap();
    let (readiness, core) = ready_while(&launcher, &guard, &mut current, VALVE, false, || {
        bring_up(&r)
    });
    assert_eq!(readiness, Readiness::Ready);
    b_until(&mut b, "connected");
    b.ack();
    assert!(client.0.wait().unwrap().success());
    assert!(core.core);
    drop(guard);
}

#[test]
fn a_successor_that_never_answers_is_reaped_even_if_it_ignores_sigterm_and_b_then_starts_once() {
    let _serial = serial();
    let r = Rig::new();
    flag(&r, "ignore-sigterm");
    let launcher = local_launcher(&r);
    let guard = LaunchGuard::acquire(&r.identity()).unwrap();
    let (mut client, mut b) = r.client(&r.config);
    b.next("waiting-launch");

    let mut successor = launcher
        .spawn_under(&guard, &harness(), &EnvPolicy::current())
        .unwrap();
    // The core has reported in, so SIGTERM is already ignored; it never listens.
    let stalled = r.accept("inherited");
    let rt = runtime(true);
    let readiness = rt
        .block_on(successor.wait_ready(&launcher, &guard, Duration::from_secs(120)))
        .unwrap();
    assert_eq!(readiness, Readiness::NotAnswering);
    assert!(successor.try_alive(), "waiting alone kills nothing");
    // The child ignores SIGTERM, so it ends only by SIGKILL. Real time here: the
    // exit must be observed as an event, not raced against a virtual deadline.
    let reaped = runtime(false).block_on(successor.reap_within(Duration::from_millis(50), VALVE));
    assert_eq!(reaped, Reaped::Reaped);
    assert!(!successor.try_alive());
    assert!(guard_is_held(&r));
    drop(stalled);

    // Only now does the guard go, and B starts the one core.
    drop(guard);
    b_until(&mut b, "before-spawn");
    b.ack();
    b.next("spawned");
    let core = bring_up(&r);
    b.ack();
    b.next("connected");
    b.ack();
    assert!(client.0.wait().unwrap().success());
    assert!(core.core);
}

#[test]
fn a_live_successor_that_was_not_reaped_still_blocks_every_other_start() {
    let _serial = serial();
    let r = Rig::new();
    let guard = LaunchGuard::acquire(&r.identity()).unwrap();
    let mut successor = local_launcher(&r)
        .spawn_under(&guard, &harness(), &EnvPolicy::current())
        .unwrap();
    let _stalled = r.accept("inherited");
    drop(guard);
    // The child shares the guard's open file description.
    assert!(guard_is_held(&r));
    assert!(successor.try_alive());
    let other = local_launcher(&r).diagnostic_after(Duration::from_secs(1));
    let outcome = runtime(true).block_on(other.connect_or_start());
    assert!(
        matches!(outcome, Err(LaunchError::NotReady)),
        "{:?}",
        outcome.err()
    );
}

fn refusal() -> HandshakeReply {
    HandshakeReply::Rejected(HandshakeRejected {
        reason: RejectReason::UnsupportedVersion,
        message: "test refuses every version".into(),
        supported_versions: vec![ProtocolVersion::CURRENT],
        missing_capabilities: vec![],
        recommended_action: RecommendedAction::UpgradeClient,
    })
}

#[test]
fn a_version_refusal_from_the_spawned_core_still_counts_as_ready() {
    let _serial = serial();
    let r = Rig::new();
    flag(&r, "reject-hello");
    let launcher = local_launcher(&r);
    let guard = LaunchGuard::acquire(&r.identity()).unwrap();
    let mut successor = launcher
        .spawn_under(&guard, &harness(), &EnvPolicy::current())
        .unwrap();
    let (readiness, core) = ready_while(&launcher, &guard, &mut successor, VALVE, false, || {
        bring_up(&r)
    });
    assert_eq!(readiness, Readiness::Ready);
    assert_eq!(successor.pid(), pid(&core));
}

#[test]
fn an_answer_from_another_process_is_not_the_successor() {
    let _serial = serial();
    let r = Rig::new();
    let launcher = local_launcher(&r);
    let guard = LaunchGuard::acquire(&r.identity()).unwrap();
    let mut successor = launcher
        .spawn_under(&guard, &harness(), &EnvPolicy::current())
        .unwrap();
    // The successor stays alive and silent; this process answers in its place.
    let _stalled = r.accept("inherited");
    // After the spawn: spawning removes stale sockets.
    let socket: PathBuf = r.identity().socket(&r.runtime).unwrap();
    let listener: UnixListener = core_instance::bind_private_socket(&socket).unwrap();
    let readiness = std::thread::scope(|s| {
        s.spawn(|| {
            let (mut stream, _) = listener.accept().unwrap();
            let mut len = [0u8; 4];
            stream.read_exact(&mut len).unwrap();
            let mut hello = vec![0; u32::from_be_bytes(len) as usize];
            stream.read_exact(&mut hello).unwrap();
            let frame = workbench_protocol::framing::encode_frame(&refusal(), 1024 * 1024).unwrap();
            stream.write_all(&frame).unwrap();
        });
        runtime(false)
            .block_on(successor.wait_ready(&launcher, &guard, VALVE))
            .unwrap()
    });
    assert_eq!(readiness, Readiness::OtherCore);
    assert!(
        successor.try_alive(),
        "another core is never a reason to kill ours"
    );
}

#[test]
fn one_earlier_failure_still_admits_the_current_build_after_a_failed_successor() {
    let _serial = serial();
    let r = Rig::new();
    let launcher = local_launcher(&r);
    let guard = LaunchGuard::acquire(&r.identity()).unwrap();
    CrashBudget::record_failed_start(&guard).unwrap();
    failing_successor(&r, &launcher, &guard);
    assert_eq!(recent(&r), 2);
    let _current = launcher
        .spawn_under(&guard, launcher.binary(), &EnvPolicy::current())
        .expect("two crashes are within the budget");
    let _started = r.accept("inherited");
}

#[test]
fn two_earlier_failures_refuse_the_current_build_while_the_guard_stays_held() {
    let _serial = serial();
    let r = Rig::new();
    let launcher = local_launcher(&r);
    let guard = LaunchGuard::acquire(&r.identity()).unwrap();
    CrashBudget::record_failed_start(&guard).unwrap();
    CrashBudget::record_failed_start(&guard).unwrap();
    failing_successor(&r, &launcher, &guard);
    assert_eq!(recent(&r), 3);
    let refused = launcher
        .spawn_under(&guard, launcher.binary(), &EnvPolicy::current())
        .err()
        .expect("the budget is spent");
    assert!(
        matches!(&refused, LaunchError::Budget(BudgetError::Exhausted { .. })),
        "{refused}"
    );
    assert!(guard_is_held(&r));
    r.control.set_nonblocking(true).unwrap();
    assert_eq!(
        r.control.accept().err().map(|e| e.kind()),
        Some(std::io::ErrorKind::WouldBlock),
        "no core was started"
    );
}

#[test]
fn a_live_core_blocks_the_spawn_and_the_lifetime_wait_until_it_is_gone() {
    let _serial = serial();
    let r = Rig::new();
    let launcher = local_launcher(&r);
    let guard = LaunchGuard::acquire(&r.identity()).unwrap();
    let rt = runtime(false);
    assert!(
        rt.block_on(wait_lifetime_free(&guard, Duration::ZERO))
            .unwrap()
    );

    let mut successor = launcher
        .spawn_under(&guard, &harness(), &EnvPolicy::current())
        .unwrap();
    let (readiness, mut core) =
        ready_while(&launcher, &guard, &mut successor, VALVE, false, || {
            bring_up(&r)
        });
    assert_eq!(readiness, Readiness::Ready);
    let refused = launcher
        .spawn_under(&guard, &harness(), &EnvPolicy::current())
        .err()
        .expect("a core owns the lifetime lock");
    assert!(
        matches!(
            &refused,
            LaunchError::Instance(InstanceError::AlreadyRunning)
        ),
        "{refused}"
    );
    assert!(
        !rt.block_on(wait_lifetime_free(&guard, Duration::ZERO))
            .unwrap()
    );

    core.kill();
    assert!(!successor.try_alive());
    assert!(rt.block_on(wait_lifetime_free(&guard, VALVE)).unwrap());
}

/// What a core that was stopped (or killed) leaves behind: its socket file.
fn leave_socket(r: &Rig) {
    let socket: PathBuf = r.identity().socket(&r.runtime).unwrap();
    drop(core_instance::bind_private_socket(&socket).unwrap());
    assert!(socket.exists());
}

// Given: the socket a cleanly stopped core left behind, three updates in a row
// When: each one starts its successor after its own confirmed stop
// Then: the sockets are removed and none of them is counted as a crash
#[test]
fn updates_in_a_row_do_not_spend_the_crash_budget_on_their_own_clean_stops() {
    let _serial = serial();
    let r = Rig::new();
    let launcher = local_launcher(&r);
    let guard = LaunchGuard::acquire(&r.identity()).unwrap();
    for _ in 0..3 {
        leave_socket(&r);
        let mut successor = launcher
            .spawn_after_clean_stop(&guard, &harness(), &EnvPolicy::current())
            .expect("a start after a clean stop is admitted");
        let _core = r.accept("inherited");
        assert_eq!(recent(&r), 0);
        let reaped =
            runtime(false).block_on(successor.reap_within(Duration::from_millis(50), VALVE));
        assert_eq!(reaped, Reaped::Reaped);
    }
}

// Given: the same leftover socket, but nothing confirmed the stop
// When: the ordinary spawn starts a core
// Then: it is still counted as a crash, and three of them spend the budget
#[test]
fn a_leftover_socket_nobody_confirmed_is_still_counted_as_a_crash() {
    let _serial = serial();
    let r = Rig::new();
    let launcher = local_launcher(&r);
    let guard = LaunchGuard::acquire(&r.identity()).unwrap();
    for expected in 1..=2 {
        leave_socket(&r);
        let mut successor = launcher
            .spawn_under(&guard, &harness(), &EnvPolicy::current())
            .expect("within the budget");
        let _core = r.accept("inherited");
        assert_eq!(recent(&r), expected);
        let reaped =
            runtime(false).block_on(successor.reap_within(Duration::from_millis(50), VALVE));
        assert_eq!(reaped, Reaped::Reaped);
    }
    leave_socket(&r);
    let refused = launcher
        .spawn_under(&guard, &harness(), &EnvPolicy::current())
        .err()
        .expect("the third leftover spends the budget");
    assert!(
        matches!(&refused, LaunchError::Budget(BudgetError::Exhausted { .. })),
        "{refused}"
    );
}
