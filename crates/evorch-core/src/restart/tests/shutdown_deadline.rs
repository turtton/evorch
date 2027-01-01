//! #1235/#1236: the ordinary shutdown budget against a real lifecycle, a real
//! signal inbox and a real writer, in a masked subprocess. Only the watchdog's
//! clock is virtual: the child advances it once the watcher has reported, with
//! the watchdog's own report, that it waits on the ordinary deadline. No cell
//! waits for wall time or polls.
use super::cancel_window::{caller, clean_stop_wait_events, hold_save};
use super::*;
use crate::{
    backend::HostBackend,
    lifecycle::{
        LifecycleDriver, OperatorSignals,
        product_exit::{ProductExitContext, ProductOptions},
        shutdown_watchdog::{
            Observer,
            test_clock::{self, TestClock, WaitProbe},
        },
    },
};
use core_instance::{ConfigIdentity, Instance, LaunchGuard, handoff::BlockedShutdownSignals};
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
    sync::mpsc,
};
use storage::recovery::restart::RestartPhase as StoredPhase;

const CHILD: &str = "restart::tests::shutdown_deadline::deadline_child";
const NORMAL_KIND: test_clock::Kind = test_clock::Kind::Normal;

/// What the parent learns from a child: its paths and how it ended.
struct Outcome {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    config: std::path::PathBuf,
    db: std::path::PathBuf,
    sockets: std::path::PathBuf,
}
impl Outcome {
    fn phases(&self) -> Vec<StoredPhase> {
        storage::Database::open_read_only(&self.db)
            .unwrap()
            .restart_transactions()
            .unwrap()
            .iter()
            .map(|tx| tx.phase)
            .collect()
    }
    fn sealed(&self) -> bool {
        self.phases().contains(&StoredPhase::Sealed)
    }
    fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.config);
        let _ = std::fs::remove_dir_all(&self.sockets);
    }
}
fn run_child(case: &str) -> Outcome {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", CHILD, "--ignored", "--nocapture"])
        .env("EVORCH_MASKED_TEST_CHILD", "1")
        .env("EVORCH_DEADLINE_CASE", case)
        .env("TOKIO_WORKER_THREADS", "2")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // EOF arrives when the child exits (cleanly or through _exit(74)).
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let code = child.wait().unwrap().code();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let paths = stdout
        .lines()
        .find_map(|line| line.strip_prefix("PATHS "))
        .unwrap_or_else(|| panic!("{case}: no paths: {stdout}\n{stderr}"));
    let mut paths = paths.split('\t').map(std::path::PathBuf::from);
    Outcome {
        code,
        config: paths.next().unwrap(),
        db: paths.next().unwrap(),
        sockets: paths.next().unwrap(),
        stdout,
        stderr,
    }
}
fn expired_normally(case: &str) -> Outcome {
    let outcome = run_child(case);
    assert_eq!(outcome.code, Some(74), "{case}: {}", outcome.stderr);
    assert!(
        outcome.stderr.contains("shutdown exceeded 85s"),
        "{case}: {}",
        outcome.stderr
    );
    assert!(
        !outcome.stderr.contains("planned shutdown"),
        "{case}: {}",
        outcome.stderr
    );
    outcome
}

#[test]
fn a_held_clean_seal_ack_ends_with_74_and_no_genuine_seal_after_a_real_sigterm() {
    let outcome = expired_normally("ack_held_signal");
    assert!(
        !outcome.phases().is_empty(),
        "the paused seal belongs to a captured transaction"
    );
    assert!(!outcome.sealed(), "an unreturned ACK must not be a seal");
    outcome.cleanup();
}
#[test]
fn a_held_clean_seal_ack_ends_with_74_for_an_accepted_stop_without_any_signal() {
    let outcome = expired_normally("ack_held_stop");
    assert!(!outcome.phases().is_empty());
    assert!(!outcome.sealed());
    outcome.cleanup();
}
#[test]
fn a_cancel_owner_holding_its_save_ack_ends_with_74_after_a_real_sigterm() {
    let outcome = expired_normally("owner_ack_held_signal");
    assert!(!outcome.sealed());
    outcome.cleanup();
}
#[test]
fn releasing_the_ack_before_the_deadline_seals_and_exits_cleanly() {
    let outcome = run_child("ack_released");
    assert_eq!(
        outcome.code,
        Some(0),
        "{}\n{}",
        outcome.stdout,
        outcome.stderr
    );
    assert!(outcome.stdout.contains("SEALED"), "{}", outcome.stdout);
    assert!(!outcome.stderr.contains("exceeded"), "{}", outcome.stderr);
}

fn term() {
    rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::TERM)
        .unwrap();
}
/// A blocking receive of the watcher's own report; no polling, no timeout.
fn ordinary_wait(probes: mpsc::Receiver<WaitProbe>, inbox: bool) -> mpsc::Receiver<WaitProbe> {
    loop {
        let wait = probes.recv().expect("the watcher is alive");
        if wait.deadline == Some((test_clock::NORMAL_NS, NORMAL_KIND)) {
            assert_eq!(wait.inbox, inbox, "{wait:?}");
            return probes;
        }
    }
}

#[test]
#[ignore = "subprocess-only: real SIGTERM; the deadline cells end in _exit(74)"]
fn deadline_child() {
    let case = std::env::var("EVORCH_DEADLINE_CASE").unwrap();
    let mask = crate::signal_test_entry::mask().clone();
    let inbox = mask.inbox().unwrap();
    let (sender, probes) = test_clock::probe();
    let clock = TestClock::with_probe(sender);
    let controlled = clock.clone();
    let result = clock.run_with_inbox((), inbox, move |(), runtime, inbox, observer| {
        runtime.block_on(cell(case, mask, inbox, observer, controlled, probes))
    });
    match result {
        Ok(Ok(())) => println!("CELL_FINISHED"),
        Ok(Err(error)) => panic!("cell: {error}"),
        Err(failure) => panic!("setup: {}", failure.error),
    }
}

async fn cell(
    case: String,
    mask: Arc<BlockedShutdownSignals>,
    inbox: core_instance::handoff::ShutdownInbox,
    observer: Observer,
    clock: TestClock,
    probes: mpsc::Receiver<WaitProbe>,
) -> std::io::Result<()> {
    let (dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let sockets = tempfile::tempdir_in("/tmp")?;
    let config = ConfigIdentity::new(dir.path()).map_err(std::io::Error::other)?;
    let launch = LaunchGuard::acquire(&config).map_err(std::io::Error::other)?;
    let instance =
        Arc::new(Instance::acquire(&launch, sockets.path()).map_err(std::io::Error::other)?);
    drop(launch);
    println!(
        "PATHS {}\t{}\t{}",
        dir.path().display(),
        host.storage_config().db_path.display(),
        sockets.path().display()
    );
    std::io::stdout().flush()?;
    let signals = OperatorSignals::from_inbox(inbox)?;
    let mut driver = LifecycleDriver::new(&host);
    driver.set_shutdown_watchdog(observer.clone())?;
    let backend = Arc::new(HostBackend::new(
        host.host.clone(),
        instance.identity.clone(),
    ));
    let exit = ProductExitContext::new(
        instance.clone(),
        mask,
        signals.clone(),
        driver.control_drain(),
        ProductOptions::new(dir.path().to_path_buf(), false),
    );
    let listener = instance.bind().map_err(std::io::Error::other)?;
    listener.set_nonblocking(true)?;
    let listener = tokio::net::UnixListener::from_std(listener)?;
    // A separate task: the lifecycle loop below may park its worker thread.
    let controller = tokio::spawn(control(
        case.clone(),
        ControlParts {
            core: driver.restart.clone(),
            stop: driver.stop_handle(),
            writer: host.storage_writer().clone(),
            observer,
            clock,
            probes,
        },
    ));
    let outcome = driver
        .run_owned_with_web(&mut host, backend, listener, None, signals, &exit)
        .await;
    controller.await.unwrap();
    if case == "ack_released" {
        let db = storage::Database::open_read_only(&host.storage_config().db_path)
            .map_err(std::io::Error::other)?;
        let sealed = db
            .restart_transactions()
            .map_err(std::io::Error::other)?
            .iter()
            .any(|tx| tx.phase == StoredPhase::Sealed);
        assert!(sealed, "the released clean stop must seal");
        println!("SEALED");
    }
    host.shutdown().await.map_err(std::io::Error::other)?;
    outcome
}

struct ControlParts {
    core: RestartCoordinator,
    stop: crate::lifecycle::stop::StopHandle,
    writer: storage::StorageHandle,
    observer: Observer,
    clock: TestClock,
    probes: mpsc::Receiver<WaitProbe>,
}
async fn control(case: String, parts: ControlParts) {
    let ControlParts {
        core,
        stop,
        writer,
        observer,
        clock,
        probes,
    } = parts;
    // Keeps whatever holds the ACK alive until the process ends.
    let mut hold: Vec<Box<dyn std::any::Any + Send>> = Vec::new();
    let has_signal = case.ends_with("_signal") || case == "ack_released";
    if case == "owner_ack_held_signal" {
        let producer = core.0.runtime.producer_gate().try_enter().unwrap();
        let (id, queued) = request_with_queued_run(&core).await;
        let (saved, release) = hold_save(&writer, queued);
        let owner = core.clone();
        let cancel = caller(move || owner.cancel(id));
        tokio::task::spawn_blocking(move || saved.recv().unwrap())
            .await
            .unwrap();
        let waits = clean_stop_wait_events(&core);
        term();
        // The clean stop reached its wait for the owner that holds the ACK.
        tokio::task::spawn_blocking(move || waits.recv().unwrap())
            .await
            .unwrap();
        hold.push(Box::new((producer, release, cancel)));
    } else {
        let (reached_tx, reached) = mpsc::channel::<bool>();
        let (release_tx, released) = mpsc::channel::<()>();
        writer.pause_next_graph_write(reached_tx, released).unwrap();
        if case == "ack_held_stop" {
            stop.request().await.unwrap();
        } else {
            term();
        }
        let pre_commit = tokio::task::spawn_blocking(move || {
            let at = reached.recv().unwrap();
            (at, reached)
        })
        .await
        .unwrap();
        assert!(!pre_commit.0, "the seal paused before its commit");
        if case == "ack_released" {
            release_tx.send(()).unwrap();
            // The post-commit rendezvous then returns at once.
            drop(release_tx);
            return;
        }
        hold.push(Box::new((release_tx, pre_commit.1)));
    }
    let probes = tokio::task::spawn_blocking(move || ordinary_wait(probes, !has_signal))
        .await
        .unwrap();
    clock.advance_to(test_clock::NORMAL_NS, &observer);
    hold.push(Box::new(probes));
    std::future::pending::<()>().await;
}

/// A signal reader that failed delivered no real signal, so the watcher cannot
/// start the budget itself. The clean stop then waits for the cancellation
/// owner that holds its writer ACK; the budget must already be running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_signal_reader_starts_the_ordinary_budget_before_waiting_for_a_cancel_owner() {
    if masked_child().await {
        return;
    }
    let (dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let sockets = tempfile::tempdir_in("/tmp").unwrap();
    let config = ConfigIdentity::new(dir.path()).unwrap();
    let launch = LaunchGuard::acquire(&config).unwrap();
    let instance = Arc::new(Instance::acquire(&launch, sockets.path()).unwrap());
    drop(launch);
    let mask = crate::signal_test_entry::mask().clone();
    let signals = OperatorSignals::new(&mask).unwrap();
    let driver = LifecycleDriver::new(&host);
    let exit = ProductExitContext::new(
        instance,
        mask,
        signals,
        driver.control_drain(),
        ProductOptions::new(dir.path().to_path_buf(), false),
    );
    let observer = TestClock::default().observer();
    let core = driver.restart.clone();
    let producer = core.0.runtime.producer_gate().try_enter().unwrap();
    let (id, queued) = request_with_queued_run(&core).await;
    let (saved, release) = hold_save(host.storage_writer(), queued);
    let owner = core.clone();
    let cancel = caller(move || owner.cancel(id));
    tokio::task::spawn_blocking(move || saved.recv().unwrap())
        .await
        .unwrap();
    let waits = clean_stop_wait_events(&core);
    let runtime = tokio::runtime::Handle::current();
    let armed = tokio::task::block_in_place(|| {
        std::thread::scope(|scope| {
            let stop = scope.spawn(|| {
                let _entered = runtime.enter();
                let mut loop_host = crate::lifecycle::loop_host::LoopHost::Owned {
                    host: &mut host,
                    context: &exit,
                };
                crate::lifecycle::start_signal_stop(&mut loop_host, &core, 0, Some(&observer))
            });
            // The clean stop reached its wait for the owner that holds the ACK.
            waits.recv().unwrap();
            let armed = test_clock::deadline(&observer);
            drop(release);
            cancel.join().unwrap().ok();
            stop.join().unwrap();
            armed
        })
    });
    assert_eq!(
        test_clock::parts(armed),
        (test_clock::NORMAL_NS, NORMAL_KIND)
    );
    drop(producer);
}

/// Re-runs the calling test in a child that masks SIGINT/SIGTERM at process
/// entry, the policy `OperatorSignals` requires. True in the parent.
async fn masked_child() -> bool {
    if std::env::var_os("EVORCH_MASKED_TEST_CHILD").is_some() {
        return false;
    }
    let name = std::thread::current().name().unwrap().to_owned();
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name, "--nocapture"])
        .env("EVORCH_MASKED_TEST_CHILD", "1")
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

/// A signal reader that failed delivered no real signal, so the watcher cannot
/// start the budget itself: the signal stop must start it before it returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_signal_reader_starts_the_ordinary_budget_and_ends_unsealed() {
    if masked_child().await {
        return;
    }
    let (dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let sockets = tempfile::tempdir_in("/tmp").unwrap();
    let config = ConfigIdentity::new(dir.path()).unwrap();
    let launch = LaunchGuard::acquire(&config).unwrap();
    let instance = Arc::new(Instance::acquire(&launch, sockets.path()).unwrap());
    drop(launch);
    let mask = crate::signal_test_entry::mask().clone();
    let signals = OperatorSignals::new(&mask).unwrap();
    let driver = LifecycleDriver::new(&host);
    let exit = ProductExitContext::new(
        instance,
        mask,
        signals,
        driver.control_drain(),
        ProductOptions::new(dir.path().to_path_buf(), false),
    );
    let observer = TestClock::default().observer();
    let core = driver.restart.clone();
    let runtime = tokio::runtime::Handle::current();
    let stop = tokio::task::block_in_place(|| {
        let _entered = runtime.enter();
        let mut loop_host = crate::lifecycle::loop_host::LoopHost::Owned {
            host: &mut host,
            context: &exit,
        };
        crate::lifecycle::start_signal_stop(&mut loop_host, &core, 0, Some(&observer))
    });
    // Before any await: the budget was started by the call, not by the teardown.
    assert_eq!(
        test_clock::parts(test_clock::deadline(&observer)),
        (test_clock::NORMAL_NS, NORMAL_KIND)
    );
    let result = stop.unwrap().finished().await;
    assert!(
        matches!(
            &result,
            crate::restart::clean_stop::CleanStopProgress::Unsealed { id: None, reason }
                if reason.contains("signal reader stopped without a confirmed receipt")
        ),
        "{result:?}"
    );
    assert!(
        storage::Database::open_read_only(&host.storage_config().db_path)
            .unwrap()
            .restart_transactions()
            .unwrap()
            .is_empty()
    );
}
