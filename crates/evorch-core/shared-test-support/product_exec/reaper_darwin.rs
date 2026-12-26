//! The reaper on macOS: the same role and protocol as the Linux reaper (`reaper.rs`), without a
//! subreaper, a pidfd or `/proc` (ADR 0054, "Other `/proc` checks": test support).
//!
//! * Its stdin is one end of a Unix socket pair. The control lines arrive on it, and the
//!   leader's three pipes leave on it as one `SCM_RIGHTS` message, sent before `LEADER`
//!   (`test_support::darwin_family::send_fds`), instead of being reopened through `/proc`.
//! * The family is the leader's process group: the leader starts in a new one, and everything it
//!   starts stays in it unless it leaves it. `KILL` kills the group, waits for the leader's exit
//!   without reaping it (its unreaped pid keeps the group id reserved), and waits until the group
//!   holds nothing else (`sandbox::group::wait_until_only`). A descendant that leaves the group
//!   is out of scope, as in ADR 0054 gap 1.
//! * The reaper leads a process group of its own, so the test runner's kill of the harness's
//!   group does not reach it: the harness's death is the end of the control socket, and the
//!   family is killed and reaped then.
//! * `JOINED` cannot carry the statuses of the family's other processes, which are not the
//!   reaper's children here: each is reported with the status unknown (-1).
use super::observe;
use serde::{Deserialize, Serialize};
use std::{
    io::{BufRead, BufReader, Write},
    os::{
        fd::{AsFd, FromRawFd},
        unix::{
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

pub const ROLE_TEST: &str = "f4p_family_reaper";
pub const ENV_SPEC: &str = "EVORCH_F4P_REAPER_SPEC";
pub const EVENT_PREFIX: &str = "F4P-R ";

/// What the reaper starts as the leader. The environment is complete: the
/// leader gets exactly these variables.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Spec {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<String>,
}

fn emit(kind: &str, data: serde_json::Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(
        out,
        "{EVENT_PREFIX}{}",
        serde_json::json!({"kind": kind, "data": data})
    );
    let _ = out.flush();
}

/// The raw wait status of the leader's exit, leaving it unreaped (`WNOWAIT`).
fn wait_exited_unreaped(pid: i32) -> Option<i32> {
    loop {
        // SAFETY: a zeroed siginfo is a valid output buffer.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waits for this process's own child and leaves it a zombie.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if waited == 0 {
            return Some(match info.si_code {
                libc::CLD_EXITED => (info.si_status & 0xff) << 8,
                libc::CLD_DUMPED => (info.si_status & 0x7f) | 0x80,
                _ => info.si_status & 0x7f,
            });
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return None;
        }
    }
}

fn others(leader: i32) -> Vec<observe::ProcInfo> {
    observe::group(leader)
        .into_iter()
        .filter(|p| p.pid != leader && p.state != 'Z')
        .collect()
}

/// Waits until nothing of the group but the leader is left. No deadline a test could hit: a
/// family that never empties is a hang, which the test runner bounds.
fn wait_group_empty(leader: i32) {
    let unbounded = Instant::now() + Duration::from_secs(365 * 24 * 3600);
    let _ = sandbox::group::wait_until_only(leader as u32, &[leader as u32], unbounded);
}

/// Kills the leader's group, waits for the leader's exit without reaping it, then until the
/// group holds nothing else. Returns what was running besides the leader when it began.
fn kill_phase(leader: i32) -> Vec<observe::ProcInfo> {
    let killed = others(leader);
    // SAFETY: signals the family's own group, and the leader, an unreaped child of this process.
    unsafe {
        libc::killpg(leader, libc::SIGKILL);
        libc::kill(leader, libc::SIGKILL);
    }
    let _ = wait_exited_unreaped(leader);
    wait_group_empty(leader);
    killed
}

/// Runs the reaper role. Never returns normally: it exits the process.
pub fn run() -> ! {
    let spec: Spec = serde_json::from_str(
        &std::env::var(ENV_SPEC).unwrap_or_else(|_| panic!("{ENV_SPEC} is not set")),
    )
    .expect("a reaper spec");
    // SAFETY: descriptor 0 is the reaper's end of the control socket (`process.rs` sets it), and
    // nothing else of this process reads its stdin.
    let control = unsafe { UnixStream::from_raw_fd(0) };
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .env_clear()
        .envs(spec.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            emit("SPAWN_FAILED", serde_json::json!(error.to_string()));
            std::process::exit(0);
        }
    };
    let leader = child.id() as i32;
    let (leader_in, leader_out, leader_err) = (
        child.stdin.take().expect("piped"),
        child.stdout.take().expect("piped"),
        child.stderr.take().expect("piped"),
    );
    let sent = test_support::darwin_family::send_fds(
        &control,
        &[leader_in.as_fd(), leader_out.as_fd(), leader_err.as_fd()],
    );
    let mut acked = false;
    let mut lines = BufReader::new(control.try_clone().expect("a second handle")).lines();
    if sent.is_ok() {
        emit("LEADER", serde_json::json!({"pid": leader}));
        // The ACK is the first line. Anything else (or EOF) means the harness
        // gave up on this family before it started.
        acked = matches!(lines.next(), Some(Ok(line)) if line == "ACK");
    } else {
        emit(
            "SPAWN_FAILED",
            serde_json::json!("the pipes could not be sent"),
        );
    }
    drop((leader_in, leader_out, leader_err));
    if acked {
        std::thread::spawn(move || {
            let status = wait_exited_unreaped(leader);
            emit("EXITED", serde_json::json!(status.unwrap_or(0)));
        });
    }
    let mut reaped = false;
    if acked {
        while let Some(Ok(line)) = lines.next() {
            let (word, argument) = line.split_once(' ').unwrap_or((line.as_str(), ""));
            match word {
                "SIGNAL" => {
                    if let Ok(signal) = argument.parse::<i32>() {
                        // SAFETY: the leader is this process's child and stays unreaped until
                        // REAP, so its pid names it.
                        unsafe { libc::kill(leader, signal) };
                    }
                }
                "SNAPSHOT" => emit("SNAPSHOT", serde_json::json!(others(leader))),
                "JOIN" => {
                    std::thread::spawn(move || {
                        let pinned = others(leader);
                        emit("JOINING", serde_json::json!(pinned.len()));
                        wait_group_empty(leader);
                        let joined: Vec<(i32, i32)> = pinned.iter().map(|p| (p.pid, -1)).collect();
                        emit("JOINED", serde_json::json!(joined));
                    });
                }
                "KILL" => emit("KILLED", serde_json::json!(kill_phase(leader))),
                "REAP" => {
                    let status = child.wait().expect("reap the leader");
                    emit("REAPED", serde_json::json!(status.into_raw()));
                    reaped = true;
                    break;
                }
                _ => (),
            }
        }
    }
    if !reaped {
        // The harness is gone, or never acknowledged: the family goes with it.
        let _ = kill_phase(leader);
        let status: ExitStatus = child.wait().unwrap_or_else(|_| ExitStatus::from_raw(0));
        emit("REAPED", serde_json::json!(status.into_raw()));
    }
    std::process::exit(0);
}
