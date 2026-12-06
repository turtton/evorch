//! The processes of a tree, observed by pid and start time from `/proc`: shared by the G1
//! observations and the product E2E that check an old session's tree is gone.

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

/// One read of `/proc/<pid>/stat`: `Ok(None)` when the process does not exist (any more),
/// `Err` when it cannot be observed (permission, I/O, an unparsable line). The command name
/// may hold spaces and parentheses, so the fields are counted after its last `)`.
fn read_stat(pid: u32) -> Result<Option<Stat>, String> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(3) => {
            return Ok(None);
        }
        Err(e) => return Err(format!("pid {pid}: cannot read stat: {e}")),
    };
    let bad = || format!("pid {pid}: unparsable stat {stat:?}");
    let rest = &stat[stat.rfind(')').ok_or_else(bad)? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let field = |i: usize| fields.get(i).ok_or_else(bad);
    Ok(Some(Stat {
        state: field(0)?.chars().next().ok_or_else(bad)?,
        ppid: field(1)?.parse().map_err(|_| bad())?,
        pgid: field(2)?.parse().map_err(|_| bad())?,
        start: field(19)?.parse().map_err(|_| bad())?,
    }))
}

/// `root` and everything below it by parent links, plus every process in its process group
/// when it leads one (a descendant that was re-parented keeps the group). Command lines are
/// not consulted: a descendant that never names the session is in the tree all the same.
/// A process that cannot be observed is an error, never an absence.
pub fn process_tree(root: u32) -> Result<Vec<Proc>, String> {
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
