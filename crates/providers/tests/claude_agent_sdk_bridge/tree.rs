//! Process-tree inspection, for counting and cleanup checks: through /proc on Linux and through
//! `ps` on macOS, which has no /proc.

use std::{
    collections::{BTreeMap, BTreeSet},
    marker::PhantomData,
};

#[cfg(target_os = "linux")]
use providers::provider::claude_agent_sdk::{HostProc, ProcSource as _};

#[derive(Debug, Clone)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub comm: String,
    pub rss_kib: u64,
    pub pss_kib: Option<u64>,
}

#[cfg(target_os = "linux")]
fn field_kib(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(key))
        .and_then(|rest| rest.trim().trim_end_matches("kB").trim().parse().ok())
}

#[cfg(target_os = "linux")]
fn all() -> BTreeMap<u32, Proc> {
    let mut procs = BTreeMap::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // `pid (comm) state ppid ...`: comm may contain spaces and parentheses.
        let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
            continue;
        };
        let comm = stat[open + 1..close].to_owned();
        let ppid = stat[close + 2..]
            .split(' ')
            .nth(1)
            .and_then(|p| p.parse().ok())
            .unwrap_or(0);
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let pss_kib = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
            .ok()
            .and_then(|text| field_kib(&text, "Pss:"));
        procs.insert(
            pid,
            Proc {
                pid,
                ppid,
                comm,
                rss_kib: field_kib(&status, "VmRSS:").unwrap_or(0),
                pss_kib,
            },
        );
    }
    procs
}

/// Every process `ps` lists, with its parent, state, resident size and command name.
#[cfg(target_os = "macos")]
fn listed() -> Vec<(Proc, String)> {
    let child = std::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,stat=,rss=,comm="])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("ps runs");
    let observer = child.id();
    let output = child.wait_with_output().expect("ps runs");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ppid = fields.next()?.parse().ok()?;
            let state = fields.next()?.to_owned();
            let rss_kib = fields.next()?.parse().ok()?;
            let command = fields.collect::<Vec<_>>().join(" ");
            let comm = command.rsplit('/').next().unwrap_or_default().to_owned();
            // The `ps` of this observation lists itself; it is not a process under test.
            if pid == observer {
                return None;
            }
            Some((
                Proc {
                    pid,
                    ppid,
                    comm,
                    rss_kib,
                    pss_kib: None,
                },
                state,
            ))
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn all() -> BTreeMap<u32, Proc> {
    listed()
        .into_iter()
        .map(|(proc, _)| (proc.pid, proc))
        .collect()
}

#[cfg(target_os = "macos")]
pub fn alive(pid: u32) -> bool {
    listed()
        .iter()
        .any(|(proc, state)| proc.pid == pid && !state.starts_with('Z'))
}

/// `root` and every descendant of it.
pub fn tree(root: u32) -> Vec<Proc> {
    let procs = all();
    let mut members = BTreeSet::from([root]);
    loop {
        let before = members.len();
        for proc in procs.values() {
            if members.contains(&proc.ppid) {
                members.insert(proc.pid);
            }
        }
        if members.len() == before {
            break;
        }
    }
    members
        .iter()
        .filter_map(|pid| procs.get(pid).cloned())
        .collect()
}

#[cfg(target_os = "linux")]
pub fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        // A zombie awaiting reap is not running.
        stat.rfind(')')
            .and_then(|close| stat[close + 2..].chars().next())
            != Some('Z')
    })
}

/// `root` and everything below it by the `(pid, ppid)` links of a listing.
fn below(root: u32, links: &[(u32, u32)]) -> BTreeSet<u32> {
    let mut found: BTreeSet<u32> = links
        .iter()
        .map(|(pid, _)| *pid)
        .filter(|pid| *pid == root)
        .collect();
    loop {
        let before = found.len();
        for (pid, parent) in links {
            if found.contains(parent) {
                found.insert(*pid);
            }
        }
        if found.len() == before {
            return found;
        }
    }
}

/// A launch that cannot run (SIGSTOP) until this is dropped (SIGCONT).
///
/// Claude Code rewrites its config directory on its own after it has answered: it makes
/// `.claude.json.lock`, writes `.claude.json.tmp.*`, renames it and removes the lock. A strict
/// scan of that directory, or a comparison of two, is about the product only while no such
/// process runs. A test that is done with the process ends it and has its end confirmed; this is
/// for one that needs the same process afterwards.
///
/// Only processes this one started are signalled. On Linux each signal goes through a pidfd, which
/// never reaches another process that was given the same PID. macOS has no such handle: the
/// signal goes to the process group of the launcher, whose number is not given away before the
/// launcher is reaped. `'a` is the borrow of whoever could reap it.
pub struct Held<'a> {
    #[cfg(target_os = "linux")]
    processes: Pinned,
    #[cfg(target_os = "macos")]
    group: rustix::process::Pid,
    owner: PhantomData<&'a ()>,
}

/// Processes by PID, each with a handle on that very process.
#[cfg(target_os = "linux")]
type Pinned = BTreeMap<u32, std::os::fd::OwnedFd>;

#[cfg(target_os = "linux")]
enum Look {
    Running,
    Stopped,
    Over,
}

#[cfg(target_os = "linux")]
impl Held<'_> {
    /// Stops `root` and everything below it, and returns once each of them is seen stopped (or
    /// over, for one below `root`). Whatever cannot be observed fails the test.
    ///
    /// Only the parent of a process is told that it stopped, and that is the launch's own guard
    /// or a process of the sandbox: this one has to look. The runner bounds the wait.
    pub fn new(root: u32) -> Self {
        Self::by(root, Self::links)
    }

    /// As [`new`](Self::new), where `links` reads the `(pid, ppid)` of every process.
    ///
    /// What is read first only says which handles to take. No signal is sent to a process, not
    /// even on the way out of a failure, before [`launch`](Self::launch) has shown whose it is.
    pub fn by(root: u32, mut links: impl FnMut() -> Vec<(u32, u32)>) -> Self {
        let this = std::process::id();
        let listed = links();
        let mut above = below(this, &listed);
        above.retain(|pid| *pid != this && *pid != root && below(*pid, &listed).contains(&root));
        let above = Self::open(above);
        let mut held = Self {
            processes: Pinned::new(),
            owner: PhantomData,
        };
        let mut found = BTreeSet::from([root]);
        while !found.is_empty() {
            let mut opened = Self::open(found);
            let listed = links();
            let launch = Self::launch(root, &[&above, &held.processes, &opened], listed);
            assert!(
                root != this && launch.contains(&root),
                "process {root} is not shown to be one this process started, or it has ended"
            );
            opened.retain(|pid, _| launch.contains(pid));
            let new: Vec<u32> = opened.keys().copied().collect();
            held.processes.append(&mut opened);
            for pid in new {
                while matches!(Self::look(pid, &held.processes[&pid]), Look::Running) {
                    std::thread::yield_now();
                }
            }
            // A process forked before its parent stopped is found by the next listing, and so is
            // one that was given the PID of a process that is gone.
            let listed = links();
            held.processes
                .retain(|pid, process| Self::pid_of(process) == Some(*pid));
            assert!(
                held.processes.contains_key(&root),
                "process {root} ended before it could be held"
            );
            found = below(root, &listed);
            found.retain(|pid| !held.processes.contains_key(pid));
        }
        assert!(
            matches!(Self::look(root, &held.processes[&root]), Look::Stopped),
            "process {root} ended before it could be held"
        );
        held
    }

    /// The parent of every process. One whose first thread is over is listed like a zombie while
    /// its other threads run, so none is left out here.
    fn links() -> Vec<(u32, u32)> {
        let pids = HostProc.pids().unwrap_or_else(|error| panic!("{error}"));
        pids.into_iter()
            .filter_map(|pid| {
                let stat = HostProc.stat(pid).unwrap_or_else(|error| panic!("{error}"));
                stat.map(|stat| (pid, stat.ppid))
            })
            .collect()
    }

    /// Handles of those of `pids` that exist. Whose they are is for [`launch`](Self::launch).
    fn open(pids: BTreeSet<u32>) -> Pinned {
        use rustix::process::{Pid, PidfdFlags, pidfd_open};
        let mut opened = Pinned::new();
        for pid in pids {
            let raw = Pid::from_raw(pid.try_into().unwrap()).unwrap();
            match pidfd_open(raw, PidfdFlags::empty()) {
                Ok(process) => {
                    opened.insert(pid, process);
                }
                Err(rustix::io::Errno::SRCH) => {}
                Err(error) => panic!("cannot open process {pid}: {error}"),
            }
        }
        opened
    }

    /// `root` and what is below it, if `root` is below this process; nothing otherwise.
    ///
    /// `links` were read after the handles `pinned` were taken. A handle that has its PID even
    /// now had it all that time, so the link read by that number is one of its process. No other
    /// link is used: its number may have been of one process when its own parent was read, and of
    /// another when its child's was. Only this process needs no handle to be itself.
    fn launch(root: u32, pinned: &[&Pinned], mut links: Vec<(u32, u32)>) -> BTreeSet<u32> {
        let this = std::process::id();
        links.retain(|(pid, _)| {
            let mut handles = pinned.iter().filter_map(|some| some.get(pid));
            *pid == this || handles.any(|process| Self::pid_of(process) == Some(*pid))
        });
        if below(this, &links).contains(&root) {
            below(root, &links)
        } else {
            BTreeSet::new()
        }
    }

    /// The PID `process` has; `None` once it was reaped (the kernel shows -1), which is when its
    /// PID can be given away.
    fn pid_of(process: &std::os::fd::OwnedFd) -> Option<u32> {
        use std::os::fd::AsRawFd as _;
        let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", process.as_raw_fd()))
            .unwrap_or_else(|error| panic!("cannot observe a process handle: {error}"));
        let pid: i64 = info
            .lines()
            .find_map(|line| line.strip_prefix("Pid:"))
            .and_then(|pid| pid.trim().parse().ok())
            .unwrap_or_else(|| panic!("no PID in the information of a process handle: {info:?}"));
        u32::try_from(pid).ok()
    }

    /// Looks at every thread of `pid`, then sends the stop (again). That the handle takes it is
    /// what makes the look one at this process: its PID is not given away while it exists.
    fn look(pid: u32, process: &std::os::fd::OwnedFd) -> Look {
        let threads = Self::threads(pid);
        match rustix::process::pidfd_send_signal(process, rustix::process::Signal::STOP) {
            Ok(()) => {}
            Err(rustix::io::Errno::SRCH) => return Look::Over,
            Err(error) => panic!("cannot stop process {pid}: {error}"),
        }
        match threads.as_deref() {
            None | Some([]) => Look::Running,
            Some(all) if all.iter().all(|state| matches!(state, 'Z' | 'X')) => Look::Over,
            Some(all) if all.iter().all(|state| matches!(state, 'T' | 'Z' | 'X')) => Look::Stopped,
            Some(_) => Look::Running,
        }
    }

    /// The state of every thread of `pid`; `None` when the process or one of them ended during
    /// the look, which says nothing about the others.
    fn threads(pid: u32) -> Option<Vec<char>> {
        fn seen<T>(pid: u32, read: std::io::Result<T>) -> Option<T> {
            match read {
                Ok(value) => Some(value),
                // ESRCH (3) is what a thread that exits during the read reports.
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        || error.raw_os_error() == Some(3) =>
                {
                    None
                }
                Err(error) => panic!("cannot observe the threads of process {pid}: {error}"),
            }
        }
        let mut states = Vec::new();
        for thread in seen(pid, std::fs::read_dir(format!("/proc/{pid}/task")))? {
            let stat = seen(pid, thread)?.path().join("stat");
            let stat = seen(pid, std::fs::read_to_string(stat))?;
            let state = stat
                .rfind(") ")
                .and_then(|close| stat[close + 2..].chars().next());
            states.push(state.unwrap_or_else(|| panic!("unparsable stat of {pid}: {stat:?}")));
        }
        Some(states)
    }

    fn release(&self) -> Result<(), String> {
        let mut failed = Vec::new();
        for (pid, process) in &self.processes {
            match rustix::process::pidfd_send_signal(process, rustix::process::Signal::CONT) {
                Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                Err(error) => failed.push(format!("process {pid}: {error}")),
            }
        }
        if failed.is_empty() {
            Ok(())
        } else {
            Err(failed.join("; "))
        }
    }
}

/// A row of `ps`: one process, its parent, its group and its state.
#[cfg(target_os = "macos")]
struct Row {
    pid: u32,
    parent: u32,
    group: u32,
    state: String,
}

#[cfg(target_os = "macos")]
impl Held<'_> {
    /// Stops the process group `launcher` leads, and returns once each of its processes is seen
    /// stopped (or over, for one other than the launcher). Whatever cannot be observed, and a
    /// process of the launch outside its group, fails the test. The runner bounds the wait.
    pub fn new(launcher: u32) -> Self {
        let rows = Self::rows();
        assert!(
            rows.iter().any(|row| row.pid == launcher
                && row.parent == std::process::id()
                && row.group == launcher),
            "process {launcher} does not lead a group this process started, or it has ended"
        );
        let held = Self {
            group: rustix::process::Pid::from_raw(launcher.try_into().unwrap()).unwrap(),
            owner: PhantomData,
        };
        loop {
            // Sent again: a process forked while the group was signalled may have missed it.
            rustix::process::kill_process_group(held.group, rustix::process::Signal::STOP)
                .unwrap_or_else(|error| panic!("cannot stop the group {launcher}: {error}"));
            if Self::at_rest(launcher, &Self::rows()) {
                return held;
            }
            std::thread::yield_now();
        }
    }

    fn rows() -> Vec<Row> {
        let output = std::process::Command::new("/bin/ps")
            .args(["-axo", "pid=,ppid=,pgid=,stat="])
            .output()
            .expect("ps runs");
        assert!(output.status.success(), "ps failed: {}", output.status);
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| {
                let fields: Vec<&str> = line.split_whitespace().collect();
                let [pid, parent, group, state] = fields[..] else {
                    panic!("unparsable ps line {line:?}");
                };
                let number = |field: &str| {
                    field
                        .parse()
                        .unwrap_or_else(|error| panic!("unparsable ps line {line:?}: {error}"))
                };
                Row {
                    pid: number(pid),
                    parent: number(parent),
                    group: number(group),
                    state: state.to_owned(),
                }
            })
            .collect()
    }

    fn at_rest(launcher: u32, rows: &[Row]) -> bool {
        let links: Vec<(u32, u32)> = rows.iter().map(|row| (row.pid, row.parent)).collect();
        let launch = below(launcher, &links);
        let state = rows
            .iter()
            .find(|row| row.pid == launcher)
            .map(|row| row.state.as_str());
        assert!(
            state.is_some_and(|state| !state.starts_with('Z')),
            "the launcher {launcher} ended while its group was stopped: {state:?}"
        );
        for row in rows.iter().filter(|row| launch.contains(&row.pid)) {
            assert!(
                row.group == launcher || row.state.starts_with('Z'),
                "process {} left the group {launcher} of its launch: it cannot be held",
                row.pid
            );
        }
        rows.iter()
            .filter(|row| row.group == launcher)
            .all(|row| row.state.starts_with(['T', 'Z']))
    }

    fn release(&self) -> Result<(), String> {
        rustix::process::kill_process_group(self.group, rustix::process::Signal::CONT)
            .map_err(|error| error.to_string())
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let released = self.release();
        if !std::thread::panicking() {
            released.expect("the held processes go on");
        }
    }
}

/// Counts per command name, e.g. `node=1 claude=1`.
pub fn breakdown(procs: &[Proc]) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for proc in procs {
        *counts.entry(proc.comm.as_str()).or_default() += 1;
    }
    counts
        .iter()
        .map(|(name, count)| format!("{name}={count}"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn rss_mib(procs: &[Proc]) -> f64 {
    procs.iter().map(|p| p.rss_kib).sum::<u64>() as f64 / 1024.0
}

pub fn pss_mib(procs: &[Proc]) -> Option<f64> {
    procs
        .iter()
        .map(|p| p.pss_kib)
        .sum::<Option<u64>>()
        .map(|kib| kib as f64 / 1024.0)
}
