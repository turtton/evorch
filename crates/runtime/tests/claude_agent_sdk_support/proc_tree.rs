//! The processes of a tree, observed by pid and start time from `/proc` (from `ps` on macOS,
//! which has no `/proc`): shared by the G1 observations and the product E2E that check an old
//! session's tree is gone.

/// A process of the host, identified by pid and start time so that a reused pid is not
/// mistaken for it. Parent, group and start time come from one read of `/proc/<pid>/stat`;
/// the command line is extra information that may be unreadable, and its absence never
/// removes a process from a tree.
#[derive(Clone, Debug, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub start: u64,
    pub cmdline: Option<String>,
}

impl Proc {
    pub fn label(&self) -> String {
        format!("{}@{}", self.pid, self.start)
    }

    pub fn names(&self, text: &str) -> bool {
        self.cmdline.as_deref().is_some_and(|c| c.contains(text))
    }
}

struct Stat {
    state: char,
    ppid: u32,
    pgid: u32,
    start: u64,
}

/// One read of `/proc/<pid>/stat`: `Ok(None)` when the process is gone, dead or a zombie,
/// `Err` when it cannot be observed (permission, I/O, an unparsable line). The command name
/// may hold spaces and parentheses, so the fields are counted after its last `)`.
#[cfg(target_os = "linux")]
fn read_stat(pid: u32) -> Result<Option<Stat>, String> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(3) => {
            return Ok(None);
        }
        Err(e) => return Err(format!("pid {pid}: cannot read stat: {e}")),
    };
    parse_stat(pid, &stat)
}

#[cfg(target_os = "linux")]
fn parse_stat(pid: u32, stat: &str) -> Result<Option<Stat>, String> {
    let bad = || format!("pid {pid}: unparsable stat {stat:?}");
    let rest = &stat[stat.rfind(')').ok_or_else(bad)? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let field = |i: usize| fields.get(i).ok_or_else(bad);
    // A process can exit mid-scan and report a detached process group (-1).
    let state = field(0)?.parse::<char>().map_err(|_| bad())?;
    if matches!(state, 'X' | 'Z') {
        return Ok(None);
    }
    Ok(Some(Stat {
        state,
        ppid: field(1)?.parse().map_err(|_| bad())?,
        pgid: field(2)?.parse().map_err(|_| bad())?,
        start: field(19)?.parse().map_err(|_| bad())?,
    }))
}

#[cfg(target_os = "linux")]
#[test]
fn exited_processes_are_gone_but_live_stat_errors_surface() {
    let parse = |fields: &str| {
        let line = format!(
            "28336 (MainThread) {fields} 0 -1 4228108 16182 0 0 0 35 7 0 0 20 0 0 0 118679"
        );
        parse_stat(28336, &line)
    };
    assert!(parse("X 0 -1 -1").unwrap().is_none());
    assert!(parse("Z 1 42 42").unwrap().is_none());
    assert!(parse("S 0 -1 -1").is_err());
    let stat = parse("S 1 42 42").unwrap().unwrap();
    assert_eq!((stat.ppid, stat.pgid, stat.start), (1, 42, 118679));
}

/// `root` and everything below it by parent links, plus every process in its process group
/// when it leads one (a descendant that was re-parented keeps the group). Command lines are
/// not consulted: a descendant that never names the session is in the tree all the same.
/// A process that cannot be observed is an error, never an absence.
pub fn process_tree(root: u32) -> Result<Vec<Proc>, String> {
    let all = all_processes()?;
    tree_of(root, all)
}

#[cfg(target_os = "linux")]
fn all_processes() -> Result<Vec<Proc>, String> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir("/proc").map_err(|e| format!("cannot list /proc: {e}"))? {
        let name = entry
            .map_err(|e| format!("cannot list /proc: {e}"))?
            .file_name();
        let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
            continue;
        };
        if let Some(stat) = read_stat(pid)? {
            all.push(Proc {
                pid,
                ppid: stat.ppid,
                pgid: stat.pgid,
                start: stat.start,
                cmdline: std::fs::read(format!("/proc/{pid}/cmdline"))
                    .ok()
                    .map(|c| String::from_utf8_lossy(&c).replace('\0', " ")),
            });
        }
    }
    Ok(all)
}

/// Every process `ps` lists except the `ps` of this observation, with `Stat` fields: the start
/// time is `lstart` (seconds resolution) folded into a number, which with the pid tells a
/// reused pid apart as `/proc`'s start time does.
#[cfg(target_os = "macos")]
fn listed() -> Result<Vec<(Proc, char)>, String> {
    let child = std::process::Command::new("/bin/ps")
        .args(["-axww", "-o", "pid=,ppid=,pgid=,stat=,lstart=,command="])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run ps: {e}"))?;
    let observer = child.id();
    let output = child
        .wait_with_output()
        .map_err(|e| format!("cannot run ps: {e}"))?;
    if !output.status.success() {
        return Err(format!("ps failed: {}", output.status));
    }
    let mut out = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let bad = || format!("unparsable ps line {line:?}");
        if fields.len() < 9 {
            return Err(bad());
        }
        let pid: u32 = fields[0].parse().map_err(|_| bad())?;
        if pid == observer {
            continue;
        }
        let start = fields[4..9].join(" ");
        let start = start.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        });
        out.push((
            Proc {
                pid,
                ppid: fields[1].parse().map_err(|_| bad())?,
                pgid: fields[2].parse().map_err(|_| bad())?,
                start,
                cmdline: Some(fields[9..].join(" ")),
            },
            fields[3].chars().next().ok_or_else(bad)?,
        ));
    }
    Ok(out)
}

#[cfg(target_os = "macos")]
fn all_processes() -> Result<Vec<Proc>, String> {
    Ok(listed()?.into_iter().map(|(proc, _)| proc).collect())
}

#[cfg(target_os = "macos")]
fn read_stat(pid: u32) -> Result<Option<Stat>, String> {
    Ok(listed()?
        .into_iter()
        .find(|(proc, _)| proc.pid == pid)
        .map(|(proc, state)| Stat {
            state,
            ppid: proc.ppid,
            pgid: proc.pgid,
            start: proc.start,
        }))
}

fn tree_of(root: u32, all: Vec<Proc>) -> Result<Vec<Proc>, String> {
    let leader = all.iter().any(|p| p.pid == root && p.pgid == root);
    let mut members = vec![root];
    let mut grown = true;
    while grown {
        grown = false;
        for p in &all {
            let in_tree = members.contains(&p.ppid) || (leader && p.pgid == root);
            if in_tree && !members.contains(&p.pid) {
                members.push(p.pid);
                grown = true;
            }
        }
    }
    if !members.iter().all(|m| all.iter().any(|p| p.pid == *m)) {
        return Err(format!("the root {root} of the tree does not exist"));
    }
    Ok(all
        .into_iter()
        .filter(|p| members.contains(&p.pid))
        .collect())
}

/// Those of `tree` that still run: same pid and start time, not a zombie (whose process is
/// gone and waits only for its parent's `wait`). A gone process, a reused pid and a zombie
/// are not running; a process that cannot be observed is an `Err` naming it.
pub fn still_running(tree: &[Proc]) -> Result<Vec<Proc>, String> {
    let mut running = Vec::new();
    for p in tree {
        if read_stat(p.pid)?.is_some_and(|s| s.state != 'Z' && s.start == p.start) {
            running.push(p.clone());
        }
    }
    Ok(running)
}

/// Waits until nothing of `tree` runs. The processes are not children of this one, so nothing
/// signals their exit: `/proc` is looked at again at intervals, elapsed time is never the
/// success condition, and a process that never goes away is a hang that nextest bounds. What
/// is left is printed whenever it changes.
pub async fn wait_until_gone(tree: &[Proc]) {
    let mut shown = Vec::new();
    loop {
        let running = still_running(tree).unwrap_or_else(|e| panic!("process unobservable: {e}"));
        if running.is_empty() {
            return;
        }
        let labels: Vec<String> = running.iter().map(Proc::label).collect();
        if labels != shown {
            eprintln!("waiting for process(es) to exit: {labels:?}");
            shown = labels;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}
