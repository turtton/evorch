//! Evidence that a launch's process group is gone, on macOS (ADR 0053 D4).
//!
//! The ADR 0052 launcher leads a new session and process group; its pid is the group id, and
//! everything it starts stays in that group unless it leaves it. On Linux the evidence that a tree
//! is gone is the PID-namespace init and `/proc`; on macOS it is the group, read from the kernel
//! (`proc_listpids` with the process-group filter), under one rule: **a process id is not reused
//! while a process group with that id exists.**
//!
//! - In the core's lifetime ([`wait_until_only`]): once the group is killed and before the
//!   launcher is reaped (its unreaped pid keeps the group id reserved), the owner waits on a
//!   kqueue for every other member's exit, listing the group again until the launcher is the only
//!   member left.
//! - Across a restart ([`judge`]): the record keeps the group id and the launcher's start time.
//!   The launcher, on owner loss, waits until it is the only member before it exits (see
//!   `owned/launcher/launcher.c`), so a running launcher is waited for; an empty group is gone;
//!   another process under the group id means the old group ended before the id was reused; a
//!   group with members and no leader cannot be told apart from a later, unrelated group, so it
//!   stays unconfirmed and nothing is signalled.
//!
//! What it does not prove: a descendant that left the group (ADR 0052 gap 2, accepted by ADR 0053
//! owner decision 2). Nothing here signals anything; it only observes. Every look has three
//! outcomes: running, not running, or not observable, and the last is never read as gone.

use std::{collections::BTreeSet, fmt, io, time::Instant};

use serde::{Deserialize, Serialize};

/// A process, as far as the evidence needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Process {
    /// Start time, microseconds since the epoch: with the pid, it tells a process from a later
    /// one that got the same pid.
    pub start: u64,
    pub pgid: u32,
    /// The parent's pid (a process whose parent exited has the system's init as its parent).
    pub ppid: u32,
    /// Exited and waiting to be reaped: listed, but no longer running.
    pub zombie: bool,
}

/// What the restart check keeps of a launch: the group id, which is the launcher's pid, and the
/// launcher's start time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupRecord {
    pub leader: u32,
    pub leader_start: u64,
}

impl fmt::Display for GroupRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "group {} (leader started {})",
            self.leader, self.leader_start
        )
    }
}

/// What a restarted core finds of a recorded group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    /// The launcher still runs: it ends only once it is alone in its group, so wait for its exit
    /// and judge again.
    LeaderRunning,
    /// Nothing of the group runs.
    Gone,
    /// It cannot be shown that the group is gone. Nothing may be signalled on this evidence.
    Unconfirmed(String),
}

/// Where processes and groups are read from: the kernel ([`Kernel`]), or a test's table.
pub trait Source {
    /// One process, `Ok(None)` when no process has this pid.
    ///
    /// # Errors
    /// The process may exist but cannot be read.
    fn process(&self, pid: u32) -> io::Result<Option<Process>>;

    /// Every pid in the group, zombies included.
    ///
    /// # Errors
    /// The group cannot be listed.
    fn members(&self, pgid: u32) -> io::Result<Vec<u32>>;
}

/// The identity of `pid` for a [`GroupRecord`], read from `source`.
///
/// # Errors
/// The process does not exist, cannot be read, has exited, or does not lead its own group.
pub fn record(source: &dyn Source, pid: u32) -> io::Result<GroupRecord> {
    match source.process(pid)? {
        Some(process) if !process.zombie && process.pgid == pid => Ok(GroupRecord {
            leader: pid,
            leader_start: process.start,
        }),
        Some(_) => Err(io::Error::other(format!(
            "process {pid} has exited or does not lead its own process group"
        ))),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("process {pid} does not exist"),
        )),
    }
}

/// Judges a recorded group after a restart (see the module documentation).
pub fn judge(source: &dyn Source, record: GroupRecord) -> Recorded {
    let unconfirmed = |what: String| Recorded::Unconfirmed(format!("{record}: {what}"));
    let leader = match source.process(record.leader) {
        Ok(leader) => leader,
        Err(error) => return unconfirmed(format!("the leader cannot be read: {error}")),
    };
    match leader {
        Some(process) if process.start == record.leader_start && !process.zombie => {
            return Recorded::LeaderRunning;
        }
        // Another process holds the id now: the old group ended before the id could be reused.
        Some(process) if process.start != record.leader_start => return Recorded::Gone,
        // The launcher itself, exited and not yet reaped: its group is judged by its members.
        Some(_) | None => {}
    }
    let mut settled = BTreeSet::new();
    for _ in 0..JUDGE_ROUNDS {
        let members = match source.members(record.leader) {
            Ok(members) => members,
            Err(error) => return unconfirmed(format!("the group cannot be listed: {error}")),
        };
        let mut look = Look::default();
        for pid in members.into_iter().filter(|&pid| pid != record.leader) {
            match source.process(pid) {
                Ok(process) => look.note(pid, process, record.leader, &settled),
                Err(error) => return unconfirmed(format!("member {pid} cannot be read: {error}")),
            }
        }
        if !look.running.is_empty() {
            // Survivors of the old group, or a later group whose leader has exited: not told
            // apart.
            return unconfirmed(format!(
                "{} process(es) run in the group but its leader is gone",
                look.running.len()
            ));
        }
        if look.settled() {
            return Recorded::Gone;
        }
        settled = look.zombies;
    }
    unconfirmed("the group's members kept changing while it was inspected".to_owned())
}

/// How often [`judge`] lists a changing group before it leaves it unconfirmed.
const JUDGE_ROUNDS: usize = 8;

/// One listing of a group and the look at each member it named.
///
/// A member that was listed and then found gone, out of the group or newly a zombie may have
/// started another member before it went, which that listing cannot show. So a listing confirms
/// that nothing runs only when every member it names was already a zombie at the previous look
/// (a zombie starts nothing), which an empty listing satisfies; anything else needs a fresh one.
#[derive(Default)]
struct Look {
    running: Vec<u32>,
    zombies: BTreeSet<u32>,
    changed: bool,
}

impl Look {
    fn note(&mut self, pid: u32, process: Option<Process>, pgid: u32, settled: &BTreeSet<u32>) {
        match process {
            Some(process) if process.zombie => {
                self.changed |= !settled.contains(&pid);
                self.zombies.insert(pid);
            }
            Some(process) if process.pgid == pgid => self.running.push(pid),
            // Gone, or left the group, after the listing named it.
            Some(_) | None => self.changed = true,
        }
    }

    const fn settled(&self) -> bool {
        self.running.is_empty() && !self.changed
    }
}

/// Why [`wait_until_only`] did not confirm the group gone.
#[derive(Debug, thiserror::Error)]
pub enum WaitError {
    #[error("the process group could not be observed: {0}")]
    Unobservable(#[from] io::Error),
    #[error("{0} member(s) of the process group still ran at the deadline")]
    StillRunning(usize),
    #[error("the members of the process group still changed at the deadline")]
    Unsettled,
}

/// Waits until every member of the group `pgid` other than the pids in `keep` (the unreaped
/// launcher) has exited, listing the group again after every exit seen, until `deadline`.
///
/// Call it after the group was killed and **before** the launcher is reaped: the unreaped
/// launcher keeps the group id reserved, so the listing names the launch's group and no other.
///
/// # Errors
/// The group cannot be listed or watched, or members still run at the deadline.
pub fn wait_until_only(pgid: u32, keep: &[u32], deadline: Instant) -> Result<(), WaitError> {
    wait_with(&Kernel, pgid, keep, deadline)
}

fn wait_with(
    source: &dyn Source,
    pgid: u32,
    keep: &[u32],
    deadline: Instant,
) -> Result<(), WaitError> {
    let mut settled = BTreeSet::new();
    // Listings in a row that found nothing running but changed under the look.
    let mut changing = 0;
    loop {
        let mut look = Look::default();
        for pid in source.members(pgid)? {
            if !keep.contains(&pid) {
                look.note(pid, source.process(pid)?, pgid, &settled);
            }
        }
        if look.settled() {
            return Ok(());
        }
        let now = Instant::now();
        if look.running.is_empty() {
            // Nothing runs but the listing changed under the look: list again at once, also
            // at the deadline, unless the group keeps changing past it.
            changing += 1;
            if now >= deadline && changing > JUDGE_ROUNDS {
                return Err(WaitError::Unsettled);
            }
        } else {
            changing = 0;
            if now >= deadline {
                return Err(WaitError::StillRunning(look.running.len()));
            }
            exit_of_any(&look.running, deadline - now)?;
        }
        settled = look.zombies;
    }
}

/// Returns when one of `pids` exits (or is already gone), or after `timeout`.
#[cfg(target_os = "macos")]
fn exit_of_any(pids: &[u32], timeout: std::time::Duration) -> io::Result<()> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    // SAFETY: creates a queue that the OwnedFd below closes.
    let raw = unsafe { libc::kqueue() };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh descriptor nothing else owns.
    let queue = unsafe { OwnedFd::from_raw_fd(raw) };
    for &pid in pids {
        let change = libc::kevent {
            ident: pid as usize,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one change from the stack, no events out.
        let added = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if added < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                // Already gone: list again at once.
                return Ok(());
            }
            return Err(error);
        }
    }
    let wait = libc::timespec {
        tv_sec: libc::time_t::try_from(timeout.as_secs()).unwrap_or(libc::time_t::MAX),
        tv_nsec: libc::c_long::from(timeout.subsec_nanos()),
    };
    // SAFETY: an empty event buffer on the stack.
    let mut fired: libc::kevent = unsafe { std::mem::zeroed() };
    // SAFETY: no changes, at most one event out, a timeout on the stack.
    let got = unsafe { libc::kevent(queue.as_raw_fd(), std::ptr::null(), 0, &mut fired, 1, &wait) };
    if got < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn exit_of_any(_pids: &[u32], timeout: std::time::Duration) -> io::Result<()> {
    std::thread::sleep(timeout.min(std::time::Duration::from_millis(10)));
    Ok(())
}

/// The kernel's process table. Only macOS has it; elsewhere every look is unobservable.
#[derive(Debug, Clone, Copy, Default)]
pub struct Kernel;

/// `PROC_PGRP_ONLY` of `<libproc.h>`.
#[cfg(target_os = "macos")]
const PROC_PGRP_ONLY: u32 = 2;
/// `SZOMB` of `<sys/proc.h>`.
#[cfg(target_os = "macos")]
const ZOMBIE: u32 = 5;

#[cfg(target_os = "macos")]
impl Source for Kernel {
    fn process(&self, pid: u32) -> io::Result<Option<Process>> {
        let Ok(raw) = libc::c_int::try_from(pid) else {
            return Ok(None);
        };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: a zeroed `proc_bsdinfo` is a valid output buffer of `size` bytes.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        // SAFETY: writes at most `size` bytes into `info`. A nonzero argument lets XNU answer
        // for a zombie too (its `proc_pidinfo` looks zombies up only then).
        let read = unsafe {
            libc::proc_pidinfo(raw, libc::PROC_PIDTBSDINFO, 1, (&raw mut info).cast(), size)
        };
        if read == size {
            return Ok(Some(Process {
                start: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
                pgid: info.pbi_pgid,
                ppid: info.pbi_ppid,
                zombie: info.pbi_status == ZOMBIE,
            }));
        }
        let error = io::Error::last_os_error();
        // A pid that names no process fails with ESRCH; any other failure is not taken to mean
        // "no process".
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        Err(io::Error::new(
            error.kind(),
            format!("process {pid} cannot be read: {error}"),
        ))
    }

    fn members(&self, pgid: u32) -> io::Result<Vec<u32>> {
        let mut capacity = 256_usize;
        loop {
            let mut pids = vec![0 as libc::pid_t; capacity];
            let bytes = libc::c_int::try_from(capacity * std::mem::size_of::<libc::pid_t>())
                .map_err(|_| io::Error::other("the process group is too large to list"))?;
            // `proc_listpids` returns 0 both for an empty group and for a failed call, which
            // only `errno` tells apart, so it is cleared first.
            // SAFETY: `__error` returns this thread's `errno`.
            unsafe { *libc::__error() = 0 };
            // SAFETY: writes at most `bytes` bytes into `pids`.
            let got = unsafe {
                libc::proc_listpids(PROC_PGRP_ONLY, pgid, pids.as_mut_ptr().cast(), bytes)
            };
            if got < 0 || (got == 0 && io::Error::last_os_error().raw_os_error() != Some(0)) {
                let error = io::Error::last_os_error();
                return Err(io::Error::new(
                    error.kind(),
                    format!("process group {pgid} cannot be listed: {error}"),
                ));
            }
            let count = usize::try_from(got).unwrap_or(0) / std::mem::size_of::<libc::pid_t>();
            // A full buffer may have been cut short: list again with more room.
            if count < capacity {
                pids.truncate(count);
                return Ok(pids
                    .into_iter()
                    .filter_map(|pid| u32::try_from(pid).ok())
                    .filter(|&pid| pid != 0)
                    .collect());
            }
            capacity *= 4;
        }
    }
}

#[cfg(not(target_os = "macos"))]
impl Source for Kernel {
    fn process(&self, _pid: u32) -> io::Result<Option<Process>> {
        Err(io::Error::other(
            "process groups are read this way on macOS only",
        ))
    }

    fn members(&self, _pgid: u32) -> io::Result<Vec<u32>> {
        Err(io::Error::other(
            "process groups are read this way on macOS only",
        ))
    }
}

/// Every pid of the system, from the kernel (`proc_listallpids`). macOS only; elsewhere an error.
///
/// # Errors
/// The kernel cannot list them.
pub fn all_pids() -> io::Result<Vec<u32>> {
    #[cfg(target_os = "macos")]
    {
        let mut capacity = 4096_usize;
        loop {
            let mut pids = vec![0 as libc::pid_t; capacity];
            let bytes = libc::c_int::try_from(capacity * std::mem::size_of::<libc::pid_t>())
                .map_err(|_| io::Error::other("the process table is too large to list"))?;
            // SAFETY: writes at most `bytes` bytes into `pids`.
            let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
            if got <= 0 {
                return Err(io::Error::new(
                    io::Error::last_os_error().kind(),
                    format!(
                        "the process table cannot be listed: {}",
                        io::Error::last_os_error()
                    ),
                ));
            }
            // `proc_listallpids` returns a count of pids, not bytes.
            let count = usize::try_from(got).unwrap_or(0);
            if count < capacity {
                pids.truncate(count);
                return Ok(pids
                    .into_iter()
                    .filter_map(|pid| u32::try_from(pid).ok())
                    .filter(|&pid| pid != 0)
                    .collect());
            }
            capacity *= 4;
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(io::Error::other(
            "the process table is read this way on macOS only",
        ))
    }
}

/// The user id that owns `pid`, `Ok(None)` when no process has it. macOS only (the short
/// record of `proc_pidinfo`, which the kernel gives for another user's process too, while
/// it refuses the full one); elsewhere an error.
///
/// # Errors
/// The process may exist but cannot be read.
pub fn owner(pid: u32) -> io::Result<Option<u32>> {
    #[cfg(target_os = "macos")]
    {
        let Ok(raw) = libc::c_int::try_from(pid) else {
            return Ok(None);
        };
        let size = std::mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
        // SAFETY: a zeroed `proc_bsdshortinfo` is a valid output buffer of `size` bytes.
        let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
        // SAFETY: writes at most `size` bytes into `info`; the nonzero argument answers for a
        // zombie too, as in `Kernel::process`.
        let read = unsafe {
            libc::proc_pidinfo(
                raw,
                libc::PROC_PIDT_SHORTBSDINFO,
                1,
                (&raw mut info).cast(),
                size,
            )
        };
        if read == size {
            return Ok(Some(info.pbsi_uid));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        Err(io::Error::new(
            error.kind(),
            format!("the owner of process {pid} cannot be read: {error}"),
        ))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        Err(io::Error::other(
            "process owners are read this way on macOS only",
        ))
    }
}

/// [`record`] from the kernel.
///
/// # Errors
/// As [`record`].
pub fn record_now(pid: u32) -> io::Result<GroupRecord> {
    record(&Kernel, pid)
}

/// [`judge`] from the kernel.
pub fn judge_now(record: GroupRecord) -> Recorded {
    judge(&Kernel, record)
}

#[cfg(test)]
mod tests;
