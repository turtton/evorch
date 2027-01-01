#[cfg(target_os = "linux")]
use std::path::Path;
use std::{
    io::{BufRead, BufReader, Read},
    process::{Command, Stdio},
};
#[allow(dead_code)]
#[path = "../../shared-test-support/exec_fixture.rs"]
mod exec_fixture;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[path = "../planned_shutdown_watchdog/support.rs"]
mod product;
use product::Child;
#[path = "runner_cleanup.rs"]
mod runner_cleanup;
pub(super) fn run(case: &str) -> Result<(), workbench_host::bootstrap::BootstrapError> {
    let product_case = case.starts_with("product_");
    if product_case {
        let _artifact = test_support::product_artifact::require_from_env();
    }
    let root = tempfile::tempdir()?;
    let sockets = test_socket_dir::SocketDir::new();
    std::fs::create_dir(sockets.path().join("ipc"))?;
    #[cfg(target_os = "linux")]
    let exe = exec_fixture::stripped_copy(
        &std::env::current_exe()?,
        &root.path().join("composition-worker"),
    );
    #[cfg(target_os = "macos")]
    let exe = exec_fixture::mach_o_copy(
        &std::env::current_exe()?,
        &root.path().join("composition-worker"),
    );
    let (child, _runner_cleanup) = runner_cleanup::spawn(
        Command::new(exe)
            .arg("--watchdog-child")
            .env("EVORCH_WATCHDOG_CASE", case)
            .env("EVORCH_WATCHDOG_ROOT", root.path())
            .env("EVORCH_WATCHDOG_SOCKETS", sockets.path())
            .env("XDG_RUNTIME_DIR", sockets.path())
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                test_support::absent_user_bus(sockets.path()),
            )
            .env(
                "XDG_STATE_HOME",
                if product_case {
                    sockets.path().to_path_buf()
                } else {
                    root.path().join("state")
                },
            )
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("TOKIO_WORKER_THREADS", "2")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )?;
    let mut child = Child(child);
    let mut stdout = BufReader::new(child.0.stdout.take().unwrap());
    let mut scratch = None;
    loop {
        let mut line = String::new();
        if stdout.read_line(&mut line)? == 0 {
            let mut stderr = String::new();
            child.0.stderr.take().unwrap().read_to_string(&mut stderr)?;
            return Err(format!("worker ended before checkpoint: {stderr}").into());
        }
        if let Some(path) = line.strip_prefix("SCRATCH ") {
            scratch = Some(std::path::PathBuf::from(path.trim_end()));
        }
        if line == "INTERNAL_STOP_ACCEPTED\n" {
            let pid = rustix::process::Pid::from_raw(child.0.id() as i32).unwrap();
            rustix::process::kill_process(pid, rustix::process::Signal::TERM)?;
        }
        if line == "CLEAN_STOP_FINISHED\n" {
            let status = child.0.wait()?;
            assert!(status.success(), "{status}");
            return Ok(());
        }
        if line.starts_with("BLOCKED ") {
            break;
        }
    }
    // Only the clean-stop cells run on macOS, and they end at CLEAN_STOP_FINISHED above.
    #[cfg(not(target_os = "linux"))]
    return Err(format!("{case}: the expiry cell is Linux-only ({scratch:?})").into());
    #[cfg(target_os = "linux")]
    blocked(case, child, root.path(), sockets.path(), scratch)
}

#[cfg(target_os = "linux")]
fn blocked(
    case: &str,
    mut child: Child,
    root: &Path,
    sockets: &Path,
    scratch: Option<std::path::PathBuf>,
) -> Result<(), workbench_host::bootstrap::BootstrapError> {
    let thread_root = sockets.join("evorch/threads");
    assert!(!thread_root.join("owners.db").exists());
    assert_watchdog_thread(child.0.id());
    let pid = rustix::process::Pid::from_raw(child.0.id() as i32).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM)?;
    let transaction_before = transaction(root);
    assert_eq!(
        transaction_before.phase,
        storage::recovery::restart::RestartPhase::Committed
    );
    assert!(transaction_before.manifest_digest.is_some());
    let status = child.0.wait()?;
    let mut stderr = String::new();
    child.0.stderr.take().unwrap().read_to_string(&mut stderr)?;
    let scratch = scratch.expect("scratch event");
    assert_eq!(status.code(), Some(74), "{case}: {stderr}");
    assert!(stderr.contains("shutdown exceeded 85s"), "{stderr}");
    assert!(!stderr.contains("planned shutdown"), "{stderr}");
    assert!(!thread_root.join("owners.db").exists());
    assert_eq!(
        transaction_before,
        transaction(root),
        "expiry changed the old record"
    );
    assert_eq!(std::fs::read(&scratch)?, b"watchdog-retained");
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
    cold_after_expiry(root, sockets, &scratch)?;
    println!("{case}: exit 74; completion/expiry disposition checked");
    Ok(())
}

#[cfg(target_os = "linux")]
fn assert_watchdog_thread(pid: u32) {
    let mut found = false;
    for task in std::fs::read_dir(format!("/proc/{pid}/task")).unwrap() {
        let task = task.unwrap().path();
        if std::fs::read_to_string(task.join("comm"))
            .unwrap()
            .starts_with("planned-shut")
        {
            let status = std::fs::read_to_string(task.join("status")).unwrap();
            let mask = status
                .lines()
                .find_map(|l| l.strip_prefix("SigBlk:"))
                .unwrap();
            let mask = u64::from_str_radix(mask.trim(), 16).unwrap();
            assert_eq!(mask & 0x5002, 0x5002, "watcher blocks INT/TERM/PIPE");
            found = true;
        }
    }
    assert!(found, "OS watchdog thread not found");
}
#[cfg(target_os = "linux")]
fn cold_after_expiry(
    root: &Path,
    sockets: &Path,
    marker: &Path,
) -> Result<(), workbench_host::bootstrap::BootstrapError> {
    let identity = core_instance::ConfigIdentity::new(&root.join("config"))?;
    let old = identity.read_record()?.unwrap();
    assert!(
        old.socket.exists(),
        "expiry must retain the saved stale socket"
    );
    assert!(std::os::unix::net::UnixStream::connect(&old.socket).is_err());
    let before = transaction(root);
    let (cold, _cold_cleanup) = runner_cleanup::spawn(&mut product::command(root, sockets))?;
    let mut cold = product::Child(cold);
    let (_out, ready) = product::ready(&mut cold);
    let new = identity.read_record()?.unwrap();
    assert_ne!(old.epoch, new.epoch);
    assert_eq!(ready["socket"].as_str(), new.socket.to_str());
    product::hello(&new.socket, Some(new.epoch), identity.identity());
    let after = transaction(root);
    assert_eq!(after.metadata, before.metadata);
    assert_eq!(after.expected, before.expected);
    assert_eq!(after.adopted_epoch, None);
    assert_eq!(after.ready_at_ms, None);
    assert!(!sockets.join("evorch/threads/owners.db").exists());
    assert_eq!(std::fs::read(marker)?, b"watchdog-retained");
    product::term(&cold);
    product::wait(&mut cold, 0);
    Ok(())
}

#[cfg(target_os = "linux")]
fn transaction(root: &Path) -> storage::recovery::restart::RestartTransaction {
    storage::Database::open(&storage::StorageConfig {
        db_path: root.join("config/evorch-events.db"),
        ..Default::default()
    })
    .unwrap()
    .restart_transaction("expiry")
    .unwrap()
    .unwrap()
}
