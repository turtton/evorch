//! Process-tree inspection, for counting and cleanup checks: through /proc on Linux and through
//! `ps` on macOS, which has no /proc.

use std::collections::{BTreeMap, BTreeSet};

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

/// Whether no thread of `pid` can run: every one is stopped, or the process is over.
#[cfg(target_os = "linux")]
fn at_rest(pid: u32) -> bool {
    let Ok(threads) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return true;
    };
    threads.flatten().all(|thread| {
        std::fs::read_to_string(thread.path().join("stat")).map_or(true, |stat| {
            let state = stat
                .rfind(')')
                .and_then(|close| stat[close + 2..].chars().next());
            matches!(state, Some('T' | 'Z' | 'X'))
        })
    })
}

#[cfg(target_os = "macos")]
fn at_rest(pid: u32) -> bool {
    listed()
        .iter()
        .filter(|(proc, _)| proc.pid == pid)
        .all(|(_, state)| state.starts_with(['T', 'Z']))
}

fn signal(name: &str, pid: u32) -> bool {
    std::process::Command::new("kill")
        .args([format!("-{name}"), pid.to_string()])
        .status()
        .is_ok_and(|status| status.success())
}

/// Processes that cannot run (SIGSTOP) until this is dropped (SIGCONT).
///
/// Claude Code rewrites its config directory on its own after it has answered: it makes
/// `.claude.json.lock`, writes `.claude.json.tmp.*`, renames it and removes the lock. A strict
/// scan of that directory, or a comparison of two, is about the product only while no such
/// process runs. A test that is done with the process ends it and has its end confirmed; this is
/// for one that needs the same process afterwards.
pub struct Held(Vec<u32>);

impl Held {
    /// Stops `roots` and everything below them, and returns once none of them can run.
    pub fn new(roots: impl IntoIterator<Item = u32>) -> Self {
        let roots: Vec<u32> = roots.into_iter().collect();
        assert!(!roots.is_empty(), "no process to hold");
        let mut held = Self(Vec::new());
        loop {
            // A process forked before its parent stopped is found by the next look.
            let found: Vec<u32> = roots
                .iter()
                .flat_map(|root| tree(*root))
                .map(|proc| proc.pid)
                .filter(|pid| !held.0.contains(pid))
                .collect();
            if found.is_empty() {
                return held;
            }
            for pid in found {
                held.0.push(pid);
                assert!(
                    signal("STOP", pid) || !alive(pid),
                    "process {pid} could not be stopped"
                );
            }
            // Only the parent of a process is told that it stopped, and that is the sandbox's
            // bridge: the process table is the one place where this process can see it.
            while !held.0.iter().all(|pid| at_rest(*pid)) {
                std::thread::yield_now();
            }
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        for pid in &self.0 {
            signal("CONT", *pid);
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
