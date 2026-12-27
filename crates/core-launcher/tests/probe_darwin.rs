#![cfg(all(target_os = "macos", target_arch = "aarch64"))]
//! The candidate probe's process-group supervisor on aarch64-darwin (ADR 0054 step 4), against
//! test-only candidates: shell scripts that print a description the test wrote, or that start a
//! grandchild in their group and report the pids over a FIFO. Every wait ends on an event of
//! another process (a FIFO's end of file, `NOTE_REAP`, a probe's result); hangs are the runner's.
use core_launcher::handoff::{HandoffTarget, ProbeLimits};
use std::{
    ffi::CString,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

const PLATFORM: &str = "darwin-aarch64";

fn quote(path: &Path) -> String {
    format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn fifo(dir: &Path) -> PathBuf {
    let path = dir.join("pids");
    let raw = CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
    path
}

async fn reported(fifo: PathBuf) -> Vec<i32> {
    tokio::task::spawn_blocking(move || fs::read_to_string(fifo).unwrap())
        .await
        .unwrap()
        .split_whitespace()
        .map(|pid| pid.parse().unwrap())
        .collect()
}

/// A candidate that starts a grandchild in its own group, reports `supervisor leader
/// grandchild`, and then runs `then`.
fn grouped(dir: &Path, fifo: &Path, then: &str) -> PathBuf {
    script(
        dir,
        "candidate",
        &format!(
            "sleep 86400 &\nprintf '%s %s %s\\n' \"$PPID\" \"$$\" \"$!\" > {}\n{then}",
            quote(fifo)
        ),
    )
}

fn running(pid: i32) -> bool {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let read =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 1, (&raw mut info).cast(), size) };
    // `SZOMB` of `<sys/proc.h>`.
    read == size && info.pbi_status != 5
}

fn kill_host_and_wait_for_supervisor(mut host: std::process::Child, supervisor: i32) {
    // XNU sends NOTE_EXIT before setting SZOMB, so running() can still see the
    // supervisor as live. We are not its parent and cannot waitpid it ourselves.
    #[allow(deprecated)]
    const REAP: u32 = libc::NOTE_REAP;
    let queue = unsafe { libc::kqueue() };
    assert!(queue >= 0);
    let change = libc::kevent {
        ident: supervisor as usize,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: REAP,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // Arm before killing the host so even an immediate reap is observable.
    let armed =
        unsafe { libc::kevent(queue, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
    let arm_error = io::Error::last_os_error();
    host.kill().unwrap();
    host.wait().unwrap();
    assert_eq!(armed, 0, "{arm_error}");
    let mut event: libc::kevent = unsafe { std::mem::zeroed() };
    let got = unsafe { libc::kevent(queue, std::ptr::null(), 0, &mut event, 1, std::ptr::null()) };
    let error = io::Error::last_os_error();
    unsafe { libc::close(queue) };
    assert_eq!(got, 1, "{error}");
    assert_eq!(event.flags & libc::EV_ERROR, 0);
    assert_ne!(event.fflags & REAP, 0);
}

fn limits() -> ProbeLimits {
    ProbeLimits {
        timeout: Duration::from_secs(60),
        output_bytes: 4096,
    }
}

/// A thin arm64 Mach-O to describe: a copy of this test binary.
fn image(dir: &Path) -> PathBuf {
    let path = dir.join("core");
    fs::copy(std::env::current_exe().unwrap(), &path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn sha256(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    format!("sha256:{:x}", Sha256::digest(fs::read(path).unwrap()))
}

fn describing(dir: &Path, elf: &Path) -> PathBuf {
    let description = serde_json::json!({
        "version": 2,
        "elf_path": elf,
        "build_identity": sha256(elf),
        "handoff_format": 1,
        "restart_format": 1,
        "snapshot_format": 1,
        "schema": {"minimum": 62, "maximum": 63},
        "protocol": 1,
        "platform": PLATFORM,
        "tool_catalog": "fixture-catalog-v1",
    });
    let file = dir.join("description.json");
    fs::write(&file, description.to_string()).unwrap();
    script(dir, "describe", &format!("exec cat {}", quote(&file)))
}

#[tokio::test]
async fn a_thin_arm64_description_is_probed_and_reprobed() {
    let dir = tempfile::tempdir().unwrap();
    let elf = image(dir.path());
    let candidate = describing(dir.path(), &elf);
    let target = HandoffTarget::probe(&candidate, limits()).await.unwrap();
    let description = target.description();
    assert_eq!(description.elf_path, elf);
    assert_eq!(
        description.build_identity,
        core_instance::platform::darwin::image::target_identity(&elf).unwrap()
    );
    description.require(1, 1, 1, 62, 1, PLATFORM).unwrap();
    target.reprobe(limits()).await.unwrap();
    // The described image replaced after the probe: the target no longer revalidates.
    fs::copy(&candidate, &elf).unwrap();
    assert!(target.revalidate().is_err());
}

#[tokio::test]
async fn a_universal_or_x86_64_mach_o_is_refused_as_a_target() {
    let dir = tempfile::tempdir().unwrap();
    // `MH_MAGIC_64` with `CPU_TYPE_X86_64`, and the big-endian `FAT_MAGIC`.
    let x86_64 = [0xcf, 0xfa, 0xed, 0xfe, 0x07, 0x00, 0x00, 0x01];
    let universal = [0xca, 0xfe, 0xba, 0xbe, 0x00, 0x00, 0x00, 0x02];
    for (name, header) in [("x86_64", x86_64), ("universal", universal)] {
        let case = dir.path().join(name);
        fs::create_dir(&case).unwrap();
        let elf = case.join("core");
        fs::write(&elf, header).unwrap();
        fs::set_permissions(&elf, fs::Permissions::from_mode(0o700)).unwrap();
        let candidate = describing(&case, &elf);
        let error = HandoffTarget::probe(&candidate, limits())
            .await
            .err()
            .unwrap_or_else(|| panic!("{name} was accepted"));
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{name}: {error}");
    }
}

#[tokio::test]
async fn cancelling_a_candidate_that_never_answers_kills_its_group() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = fifo(dir.path());
    let candidate = grouped(dir.path(), &fifo, "wait");
    let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
    let probe = tokio::spawn(async move {
        HandoffTarget::probe_cancellable(&candidate, limits(), async {
            let _ = cancelled.await;
        })
        .await
    });
    let pids = reported(fifo).await;
    assert!(pids[1..].iter().all(|&pid| running(pid)), "{pids:?}");
    cancel.send(()).unwrap();
    let error = probe.await.unwrap().err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted, "{error}");
    // The probe returns after its supervisor confirmed the group empty and exited.
    for pid in pids {
        assert!(!running(pid), "{pid} still runs");
    }
}

/// The pids of `pgid`'s members that still run.
fn running_members(pgid: i32) -> Vec<i32> {
    let mut members = [0 as libc::pid_t; 4096];
    // `PROC_PGRP_ONLY` of `<libproc.h>`.
    let got = unsafe {
        libc::proc_listpids(
            2,
            pgid as u32,
            members.as_mut_ptr().cast(),
            std::mem::size_of_val(&members) as libc::c_int,
        )
    };
    assert!(got >= 0, "{}", io::Error::last_os_error());
    members[..got as usize / std::mem::size_of::<libc::pid_t>()]
        .iter()
        .copied()
        .filter(|&pid| pid != 0 && running(pid))
        .collect()
}

#[tokio::test]
async fn cancelling_while_the_leader_forks_leaves_no_member_in_its_group() {
    // A cancellation overlaps a fork only by chance, so the case runs several times.
    for _ in 0..10 {
        cancel_while_forking().await;
    }
}

async fn cancel_while_forking() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = fifo(dir.path());
    // The candidate reports itself and then forks without pause, so the cancellation below
    // overlaps a fork of the leader.
    let candidate = script(
        dir.path(),
        "candidate",
        &format!(
            "printf '%s\\n' \"$$\" > {}\nwhile :; do sleep 86400 & done",
            quote(&fifo)
        ),
    );
    let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
    let probe = tokio::spawn(async move {
        HandoffTarget::probe_cancellable(&candidate, limits(), async {
            let _ = cancelled.await;
        })
        .await
    });
    let leader = reported(fifo).await[0];
    cancel.send(()).unwrap();
    let error = probe.await.unwrap().err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted, "{error}");
    let survivors = running_members(leader);
    // A failed run must not leave its survivors behind.
    unsafe { libc::kill(-leader, libc::SIGKILL) };
    assert!(
        survivors.is_empty(),
        "group {leader} still runs {survivors:?}"
    );
}

#[tokio::test]
async fn a_candidate_that_exits_leaves_no_grandchild_in_its_group() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = fifo(dir.path());
    let candidate = grouped(dir.path(), &fifo, "exit 0");
    let probe = tokio::spawn(async move { HandoffTarget::probe(&candidate, limits()).await });
    let pids = reported(fifo).await;
    // The grandchild holds the output open, so the probe ends only once its group is killed.
    let error = probe.await.unwrap().err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "{error}");
    for pid in pids {
        assert!(!running(pid), "{pid} still runs");
    }
}

#[tokio::test]
async fn the_supervisor_kills_the_group_when_the_core_is_killed() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = fifo(dir.path());
    let candidate = grouped(dir.path(), &fifo, "wait");
    let host = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["probe_host", "--exact", "--nocapture"])
        .env(HOST_TARGET, &candidate)
        .spawn()
        .unwrap();
    let pids = reported(fifo).await;
    let supervisor = pids[0];
    assert!(running(supervisor));
    // The supervisor exits only after it confirmed the candidate's group empty.
    tokio::task::spawn_blocking(move || kill_host_and_wait_for_supervisor(host, supervisor))
        .await
        .unwrap();
    for pid in pids {
        assert!(!running(pid), "{pid} still runs");
    }
}

const HOST_TARGET: &str = "EVORCH_TEST_PROBE_HOST_TARGET";

/// The probing core of the test above, run as its own process (this binary started again with
/// `--exact probe_host`) so that the test can kill it with `SIGKILL`. In an ordinary run the
/// variable is unset and it returns at once.
#[test]
fn probe_host() {
    let Some(target) = std::env::var_os(HOST_TARGET) else {
        return;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _ = runtime.block_on(HandoffTarget::probe(Path::new(&target), limits()));
    panic!("the probe host must be killed by the test");
}

// Prevent paused time's automatic advancement while a real OS child works, so that the
// supervisor's own deadline, not the host's, ends the probe below. Event-driven, not a
// completion timeout; nextest owns hang detection.
struct ClockHold {
    tx: Option<std::sync::mpsc::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}
impl ClockHold {
    async fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let (ready, wait) = tokio::sync::oneshot::channel();
        let task = tokio::task::spawn_blocking(move || {
            ready.send(()).unwrap();
            let _ = rx.recv();
        });
        wait.await.unwrap();
        Self { tx: Some(tx), task }
    }
    async fn finish(mut self) {
        self.tx.take().unwrap().send(()).unwrap();
        self.task.await.unwrap();
    }
}

async fn probe_with_paused_host_clock(body: &str, timeout: Duration) -> io::Error {
    let clock = ClockHold::new().await;
    let dir = tempfile::tempdir().unwrap();
    let candidate = script(dir.path(), "candidate", body);
    let result = HandoffTarget::probe(
        &candidate,
        ProbeLimits {
            timeout,
            output_bytes: 4096,
        },
    )
    .await;
    clock.finish().await;
    result.err().expect("probe unexpectedly succeeded")
}

#[tokio::test(start_paused = true)]
async fn the_supervisor_deadline_is_reported_as_timeout() {
    // The supervisor's whole-millisecond budget is zero, so its deadline is already due; the
    // candidate stops itself and cannot exit on its own.
    let error = probe_with_paused_host_clock("kill -STOP $$", Duration::from_nanos(1)).await;
    assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
}

#[tokio::test(start_paused = true)]
async fn a_candidate_exit_124_is_not_reported_as_timeout() {
    let error = probe_with_paused_host_clock("exit 124", Duration::from_secs(60)).await;
    assert_eq!(error.kind(), io::ErrorKind::Other, "{error}");
}
