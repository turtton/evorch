//! Ownership and re-observation of a retired bridge's process tree (ADR 0048 b2, S1-K).
//!
//! Killing the guard's process group and waiting for its leader do not prove that
//! nothing of the old session runs on: a descendant that left the group, or that was
//! forked after the tree was looked at, survives a group kill, and neither the leader's
//! exit, the ledger's reap count nor a search for the session ID in command lines sees
//! it. So the tree is taken *before* anything is signalled and looked at *again*
//! afterwards, until every member of it is confirmed gone.
//!
//! Everything here reads `/proc/<pid>/stat` only; a command line is never consulted, so a
//! descendant that names nothing is a member all the same. A process is identified by its
//! PID **and** its start time, so a PID that was reused by an unrelated process is not
//! mistaken for the member it replaced, and nothing is ever signalled by number: ending
//! the tree is the guard's job, this module only observes.
//!
//! Every look has three outcomes, never two: the process runs, it does not run (gone,
//! reused PID, zombie), or it cannot be observed. The last one is never read as "gone".

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    time::Duration,
};

/// How often the tree is looked at again. The members are not children of this process
/// (they were re-parented when their parent died), so nothing signals their exit: `/proc`
/// is the only source, and polling it is the only way to follow it.
const POLL: Duration = Duration::from_millis(10);

/// A process of the host: PID plus start time (clock ticks since boot, `stat` field 22).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProcId {
    pub pid: u32,
    pub start: u64,
}

impl fmt::Display for ProcId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.pid, self.start)
    }
}

/// The fields of one `/proc/<pid>/stat` read that ownership needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcStat {
    pub state: char,
    pub ppid: u32,
    pub pgid: u32,
    pub sid: u32,
    pub start: u64,
}

impl ProcStat {
    /// A zombie (`Z`) or dead (`X`) process is gone: it only waits for its parent's `wait`.
    const fn is_gone(&self) -> bool {
        matches!(self.state, 'Z' | 'X' | 'x')
    }
}

/// Where the process table comes from. [`LinuxProc`] reads `/proc`; tests script it.
pub trait ProcSource: Send + Sync {
    /// Every PID the source lists.
    ///
    /// # Errors
    /// The table cannot be listed.
    fn pids(&self) -> Result<Vec<u32>, String>;

    /// One process: `Ok(None)` when it does not exist (any more) or is not ours to
    /// consider, `Err` when it cannot be observed (permission, I/O, an unparsable line).
    ///
    /// # Errors
    /// The process exists (or may exist) but cannot be observed.
    fn stat(&self, pid: u32) -> Result<Option<ProcStat>, String>;
}

/// The host's `/proc`. On a system without one every look is an error (unobservable),
/// which is never read as "the tree is gone".
#[derive(Debug, Clone, Copy, Default)]
pub struct LinuxProc;

impl ProcSource for LinuxProc {
    fn pids(&self) -> Result<Vec<u32>, String> {
        let mut pids = Vec::new();
        for entry in std::fs::read_dir("/proc").map_err(|e| format!("cannot list /proc: {e}"))? {
            let name = entry
                .map_err(|e| format!("cannot list /proc: {e}"))?
                .file_name();
            if let Ok(pid) = name.to_string_lossy().parse::<u32>() {
                pids.push(pid);
            }
        }
        Ok(pids)
    }

    fn stat(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        let text = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(text) => text,
            // ESRCH (3) is what a process that exits during the read reports.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(3) => {
                return Ok(None);
            }
            // `hidepid=1` lists other users' processes but refuses to open them. A
            // descendant of this process has this process's UID, so one owned by another
            // UID is not a member of any tree of ours.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                return match foreign_owner(pid) {
                    Ok(true) => Ok(None),
                    Ok(false) => Err(format!("pid {pid}: cannot read stat: {e}")),
                    Err(owner) => Err(format!(
                        "pid {pid}: cannot read stat ({e}) or its owner ({owner})"
                    )),
                };
            }
            Err(e) => return Err(format!("pid {pid}: cannot read stat: {e}")),
        };
        parse_stat(pid, &text).map(Some)
    }
}

/// Whether `/proc/<pid>` belongs to another user than this process.
fn foreign_owner(pid: u32) -> Result<bool, String> {
    use std::os::unix::fs::MetadataExt;
    let own = std::fs::metadata("/proc/self")
        .map_err(|e| e.to_string())?
        .uid();
    match std::fs::metadata(format!("/proc/{pid}")) {
        Ok(meta) => Ok(meta.uid() != own),
        // Gone between the two reads: not a process of ours any more.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.to_string()),
    }
}

/// Parses one `/proc/<pid>/stat` line. The command name may hold spaces and parentheses,
/// so the fields are counted after its last `)`.
fn parse_stat(pid: u32, stat: &str) -> Result<ProcStat, String> {
    let bad = || format!("pid {pid}: unparsable stat {stat:?}");
    let rest = &stat[stat.rfind(')').ok_or_else(bad)? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let field = |i: usize| fields.get(i).ok_or_else(bad);
    Ok(ProcStat {
        state: field(0)?.chars().next().ok_or_else(bad)?,
        ppid: field(1)?.parse().map_err(|_| bad())?,
        pgid: field(2)?.parse().map_err(|_| bad())?,
        sid: field(3)?.parse().map_err(|_| bad())?,
        start: field(19)?.parse().map_err(|_| bad())?,
    })
}

/// What a confirmed-gone tree looked like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retired {
    /// Every process that was ever a member: the root, its descendants as first seen
    /// before the kill, and whatever was forked or stayed in the group afterwards.
    pub members: Vec<ProcId>,
    /// Members that still ran at the first look after the kill returned. A leader that was
    /// waited for is no proof of the rest: these are the ones such a proof would have missed.
    pub running_at_first_look: Vec<ProcId>,
    /// Looks taken after the kill, the first included.
    pub looks: usize,
}

/// Why a retired tree is not confirmed gone. In every case the old session must be treated
/// as possibly still alive: no new session may be started on the strength of it.
#[derive(Debug, thiserror::Error)]
pub enum RetireError {
    #[error("the bridge process group could not be stopped: {0}")]
    Kill(std::io::Error),
    #[error("the bridge's process tree cannot be observed, so its end is unknown: {0}")]
    Unobservable(String),
    #[error("{} process(es) of the retired bridge still run after {waited:?}: {}", running.len(), join(running))]
    StillRunning {
        running: Vec<ProcId>,
        waited: Duration,
    },
}

fn join(ids: &[ProcId]) -> String {
    ids.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The processes that belong to one bridge, kept across looks.
#[derive(Debug, Clone)]
pub struct TreeWatch {
    root: ProcId,
    /// The root's process group still had a process at the last look. While it does, a
    /// process in that group is a member even if it was re-parented (a group ID is not
    /// reused while the group has a process); once the group has been seen empty, or the
    /// root's PID was seen on another process, the number may belong to anyone, so it stops
    /// counting. Likewise for the session the root leads: a process that left the group
    /// but not the session, and lost its parent, is still found.
    group_live: bool,
    session_live: bool,
    members: BTreeSet<ProcId>,
}

impl TreeWatch {
    /// Takes the tree rooted at `root`: the root, everything below it by parent links, and
    /// the rest of its process group and session.
    ///
    /// The root must run: a tree taken after the root is gone cannot be traced back to the
    /// bridge (what it left behind has lost its parent), and an empty look at it would prove
    /// nothing.
    ///
    /// # Errors
    /// The process table cannot be fully observed, or `root` does not run.
    pub fn capture(source: &dyn ProcSource, root: ProcId) -> Result<Self, String> {
        match source.stat(root.pid)? {
            Some(stat) if stat.start == root.start && !stat.is_gone() => {}
            _ => {
                return Err(format!(
                    "the bridge ({root}) was not running when its process tree was taken, \
                     so what it left behind cannot be traced back to it"
                ));
            }
        }
        let mut watch = Self {
            root,
            group_live: true,
            session_live: true,
            members: BTreeSet::from([root]),
        };
        watch.observe(source)?;
        Ok(watch)
    }

    /// The identity of the running process `pid`, for a session to remember at its start.
    ///
    /// # Errors
    /// The process cannot be observed, or does not run.
    pub fn identify(source: &dyn ProcSource, pid: u32) -> Result<ProcId, String> {
        match source.stat(pid)? {
            Some(stat) if !stat.is_gone() => Ok(ProcId {
                pid,
                start: stat.start,
            }),
            _ => Err(format!("pid {pid} is not running")),
        }
    }

    pub fn members(&self) -> Vec<ProcId> {
        self.members.iter().copied().collect()
    }

    /// One look at the whole table: processes forked since (children of a member that still
    /// runs, and processes of the root's group) join, and the members that run are returned.
    ///
    /// # Errors
    /// Any process of the table cannot be observed. A table that is not fully seen proves
    /// nothing about what is missing from it.
    pub fn observe(&mut self, source: &dyn ProcSource) -> Result<Vec<ProcId>, String> {
        let mut table = BTreeMap::new();
        for pid in source.pids()? {
            if let Some(stat) = source.stat(pid)? {
                table.insert(pid, stat);
            }
        }
        let root = self.root;
        let runs = |id: &ProcId| {
            table
                .get(&id.pid)
                .is_some_and(|stat| stat.start == id.start && !stat.is_gone())
        };
        // The root's PID on another process: the group and session numbers are anyone's now.
        if table
            .get(&root.pid)
            .is_some_and(|stat| stat.start != root.start)
        {
            self.group_live = false;
            self.session_live = false;
        }
        loop {
            let running: BTreeSet<u32> = self
                .members
                .iter()
                .filter(|id| runs(id))
                .map(|id| id.pid)
                .collect();
            let mut joined = Vec::new();
            for (&pid, stat) in &table {
                let id = ProcId {
                    pid,
                    start: stat.start,
                };
                if stat.is_gone() || self.members.contains(&id) {
                    continue;
                }
                let child = running.contains(&stat.ppid);
                // The root's own PID can only be the root: another process on it is a reuse.
                let grouped = self.group_live
                    && stat.pgid == root.pid
                    && (pid != root.pid || stat.start == root.start);
                let sessioned = self.session_live
                    && stat.sid == root.pid
                    && (pid != root.pid || stat.start == root.start);
                if child || grouped || sessioned {
                    joined.push(id);
                }
            }
            if joined.is_empty() {
                break;
            }
            self.members.extend(joined);
        }
        let anchored = |of: fn(&ProcStat) -> u32| {
            table.iter().any(|(&pid, stat)| {
                of(stat) == root.pid && (pid != root.pid || stat.start == root.start)
            })
        };
        self.group_live &= anchored(|stat| stat.pgid);
        self.session_live &= anchored(|stat| stat.sid);
        Ok(self.members.iter().filter(|id| runs(id)).copied().collect())
    }

    /// Looks again until no member runs. `deadline` is a safety valve for a hang, not a
    /// success condition: when it passes with members still running the tree is *not*
    /// confirmed gone. It is polled because the members are not children of this process,
    /// so nothing can signal their exit.
    ///
    /// # Errors
    /// A member cannot be observed, or one still runs when `deadline` has passed.
    pub async fn wait_gone(
        &mut self,
        source: &dyn ProcSource,
        deadline: Duration,
    ) -> Result<Retired, RetireError> {
        let started = tokio::time::Instant::now();
        let mut first = None;
        let mut looks = 0;
        loop {
            let running = self.observe(source).map_err(RetireError::Unobservable)?;
            looks += 1;
            let first_look = first.get_or_insert_with(|| running.clone());
            if running.is_empty() {
                return Ok(Retired {
                    members: self.members(),
                    running_at_first_look: first_look.clone(),
                    looks,
                });
            }
            let waited = started.elapsed();
            if waited >= deadline {
                return Err(RetireError::StillRunning { running, waited });
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Clone)]
    enum Entry {
        Proc(ProcStat),
        Unreadable,
    }

    type Table = Vec<(u32, Entry)>;

    /// A scripted process table. Each listing (`pids`) starts a new look: it moves on to
    /// the next scripted table, and the last one stays.
    struct Script {
        tables: Vec<Table>,
        looks: Mutex<usize>,
        unlistable: bool,
    }

    impl Script {
        fn new(tables: Vec<Table>) -> Self {
            Self {
                tables,
                looks: Mutex::new(0),
                unlistable: false,
            }
        }

        fn current(&self) -> &Table {
            let looks = *self.looks.lock().unwrap();
            &self.tables[looks.saturating_sub(1).min(self.tables.len() - 1)]
        }
    }

    impl ProcSource for Script {
        fn pids(&self) -> Result<Vec<u32>, String> {
            if self.unlistable {
                return Err("cannot list /proc: scripted".to_owned());
            }
            *self.looks.lock().unwrap() += 1;
            Ok(self.current().iter().map(|(pid, _)| *pid).collect())
        }

        fn stat(&self, pid: u32) -> Result<Option<ProcStat>, String> {
            match self.current().iter().find(|(p, _)| *p == pid) {
                Some((_, Entry::Proc(stat))) => Ok(Some(*stat)),
                Some((_, Entry::Unreadable)) => Err(format!("pid {pid}: scripted unreadable")),
                None => Ok(None),
            }
        }
    }

    fn entry(state: char, pid: u32, ppid: u32, pgid: u32, start: u64) -> (u32, Entry) {
        session_entry(state, pid, ppid, pgid, pgid, start)
    }

    fn session_entry(
        state: char,
        pid: u32,
        ppid: u32,
        pgid: u32,
        sid: u32,
        start: u64,
    ) -> (u32, Entry) {
        (
            pid,
            Entry::Proc(ProcStat {
                state,
                ppid,
                pgid,
                sid,
                start,
            }),
        )
    }

    fn run(pid: u32, ppid: u32, pgid: u32, start: u64) -> (u32, Entry) {
        entry('S', pid, ppid, pgid, start)
    }

    fn zombie(pid: u32, ppid: u32, pgid: u32, start: u64) -> (u32, Entry) {
        entry('Z', pid, ppid, pgid, start)
    }

    fn id(pid: u32, start: u64) -> ProcId {
        ProcId { pid, start }
    }

    const ROOT: u32 = 100;
    const LONG: Duration = Duration::from_secs(30);

    /// A bwrap-like root that leads its group, an inner init that left it (own session) and
    /// that init's child, and an unrelated process. The script has no command lines: a look
    /// never asks for one.
    fn live_tree() -> Table {
        vec![
            run(1, 0, 1, 1),
            run(ROOT, 1, ROOT, 10),
            run(101, ROOT, 101, 11),
            run(102, 101, 101, 12),
            run(7000, 1, 7000, 5),
        ]
    }

    #[test]
    fn a_stat_line_is_read_after_its_last_parenthesis() {
        let line = "42 (we) ird ) name) S 7 9 9 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 12345 0 0";
        assert_eq!(
            parse_stat(42, line).unwrap(),
            ProcStat {
                state: 'S',
                ppid: 7,
                pgid: 9,
                sid: 9,
                start: 12345
            }
        );
        assert!(parse_stat(42, "42 (x) S 7").is_err(), "too few fields");
        assert!(parse_stat(42, "garbage").is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn an_anonymous_descendant_that_outlives_the_leader_is_waited_for() {
        let script = Script::new(vec![
            live_tree(),
            // The leader is gone; the other two were re-parented to init and left the group.
            vec![
                run(1, 0, 1, 1),
                run(101, 1, 101, 11),
                run(102, 101, 101, 12),
            ],
            vec![run(1, 0, 1, 1), run(102, 1, 101, 12)],
            vec![run(1, 0, 1, 1)],
        ]);
        let mut watch = TreeWatch::capture(&script, id(ROOT, 10)).unwrap();
        assert_eq!(
            watch.members(),
            vec![id(ROOT, 10), id(101, 11), id(102, 12)],
            "the unrelated process is not a member"
        );
        let retired = watch.wait_gone(&script, LONG).await.unwrap();
        assert_eq!(
            retired.running_at_first_look,
            vec![id(101, 11), id(102, 12)]
        );
        assert_eq!(retired.looks, 3);
        assert_eq!(retired.members.len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_descendant_forked_after_the_capture_is_followed_too() {
        let script = Script::new(vec![
            vec![
                run(1, 0, 1, 1),
                run(ROOT, 1, ROOT, 10),
                run(101, ROOT, 101, 11),
            ],
            // 101 forked 103 after the capture, then died: 103 is known only through 101.
            vec![
                run(1, 0, 1, 1),
                run(101, 1, 101, 11),
                run(103, 101, 103, 30),
            ],
            vec![run(1, 0, 1, 1), run(103, 1, 103, 30)],
            vec![run(1, 0, 1, 1), zombie(103, 1, 103, 30)],
        ]);
        let mut watch = TreeWatch::capture(&script, id(ROOT, 10)).unwrap();
        assert_eq!(watch.members(), vec![id(ROOT, 10), id(101, 11)]);
        let retired = watch.wait_gone(&script, LONG).await.unwrap();
        assert!(retired.members.contains(&id(103, 30)));
        assert_eq!(retired.looks, 3, "103 ran until the last-but-one look");
    }

    #[tokio::test(start_paused = true)]
    async fn a_reused_pid_is_not_the_member_it_replaced_and_its_children_are_not_adopted() {
        let script = Script::new(vec![
            vec![
                run(1, 0, 1, 1),
                run(ROOT, 1, ROOT, 10),
                run(101, ROOT, 101, 11),
            ],
            // Everything ended; 101 now belongs to an unrelated process with a child.
            vec![
                run(1, 0, 1, 1),
                run(101, 1, 101, 99_999),
                run(150, 101, 150, 99_999),
            ],
        ]);
        let mut watch = TreeWatch::capture(&script, id(ROOT, 10)).unwrap();
        let retired = watch.wait_gone(&script, LONG).await.unwrap();
        assert!(retired.running_at_first_look.is_empty());
        assert_eq!(retired.members, vec![id(ROOT, 10), id(101, 11)]);
    }

    #[test]
    fn a_tree_taken_after_the_root_ended_cannot_be_traced_back_and_is_refused() {
        // The leader is gone and a descendant lives on in another group and session, its
        // parent lost: an empty set of members here would say nothing about it.
        let script = Script::new(vec![vec![run(1, 0, 1, 1), run(101, 1, 101, 11)]]);
        assert!(TreeWatch::capture(&script, id(ROOT, 10)).is_err());
        // The root's PID on another process is not the root either.
        let script = Script::new(vec![vec![run(ROOT, 1, ROOT, 77_777)]]);
        assert!(TreeWatch::capture(&script, id(ROOT, 10)).is_err());
        let script = Script::new(vec![vec![zombie(ROOT, 1, ROOT, 10)]]);
        assert!(TreeWatch::capture(&script, id(ROOT, 10)).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_descendant_that_left_the_group_and_lost_its_parent_is_found_by_its_session() {
        let script = Script::new(vec![
            vec![run(ROOT, 1, ROOT, 10)],
            // Born after the capture, moved to a group of its own (the session stayed), and
            // its parent is gone already: only the session still says whose it is.
            vec![session_entry('S', 140, 1, 140, ROOT, 50)],
            vec![run(1, 0, 1, 1)],
        ]);
        let mut watch = TreeWatch::capture(&script, id(ROOT, 10)).unwrap();
        assert_eq!(watch.observe(&script).unwrap(), vec![id(140, 50)]);
        let retired = watch.wait_gone(&script, LONG).await.unwrap();
        assert_eq!(retired.members, vec![id(ROOT, 10), id(140, 50)]);
    }

    #[test]
    fn seeing_the_roots_pid_on_another_process_stops_following_its_group_and_session() {
        let script = Script::new(vec![
            vec![run(ROOT, 1, ROOT, 10)],
            // Reused at once, with a companion of the new group, the old group never seen empty.
            vec![run(ROOT, 1, ROOT, 77_777), run(130, ROOT, ROOT, 77_778)],
        ]);
        let mut watch = TreeWatch::capture(&script, id(ROOT, 10)).unwrap();
        assert!(watch.observe(&script).unwrap().is_empty());
        assert_eq!(watch.members(), vec![id(ROOT, 10)]);
    }

    #[test]
    fn the_roots_pid_on_another_process_is_not_the_root_even_as_a_group_leader() {
        let script = Script::new(vec![
            vec![run(ROOT, 1, ROOT, 10)],
            // The root is gone and its PID was reused by a process that leads a group.
            vec![run(ROOT, 1, ROOT, 77_777)],
        ]);
        let mut watch = TreeWatch::capture(&script, id(ROOT, 10)).unwrap();
        assert!(watch.observe(&script).unwrap().is_empty());
        assert_eq!(watch.members(), vec![id(ROOT, 10)]);
    }

    #[test]
    fn a_re_parented_group_member_counts_while_the_group_lives_and_not_after() {
        let script = Script::new(vec![
            vec![run(ROOT, 1, ROOT, 10)],
            vec![run(ROOT, 1, ROOT, 10), run(120, 1, ROOT, 40)],
            vec![run(120, 1, ROOT, 40)],
            // Seen empty: from here on the group ID is anyone's.
            vec![run(1, 0, 1, 1)],
            vec![run(ROOT, 1, ROOT, 88_888), run(130, 1, ROOT, 88_889)],
        ]);
        let mut watch = TreeWatch::capture(&script, id(ROOT, 10)).unwrap();
        assert_eq!(
            watch.observe(&script).unwrap(),
            vec![id(ROOT, 10), id(120, 40)]
        );
        assert_eq!(watch.observe(&script).unwrap(), vec![id(120, 40)]);
        assert!(watch.group_live);
        assert!(watch.observe(&script).unwrap().is_empty());
        assert!(!watch.group_live);
        assert!(watch.observe(&script).unwrap().is_empty());
        assert!(!watch.members().contains(&id(130, 88_889)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_member_that_cannot_be_observed_is_unknown_never_gone() {
        // At the capture.
        let script = Script::new(vec![vec![(ROOT, Entry::Unreadable)]]);
        assert!(TreeWatch::capture(&script, id(ROOT, 10)).is_err());

        // During the wait: everything else is gone, but 101 cannot be read.
        let script = Script::new(vec![
            live_tree(),
            vec![run(1, 0, 1, 1), (101, Entry::Unreadable)],
        ]);
        let mut watch = TreeWatch::capture(&script, id(ROOT, 10)).unwrap();
        let error = watch.wait_gone(&script, LONG).await.unwrap_err();
        assert!(matches!(error, RetireError::Unobservable(_)), "{error}");

        // Any process of the table, member or not: a table not fully seen proves nothing.
        let script = Script::new(vec![
            live_tree(),
            vec![run(1, 0, 1, 1), (4242, Entry::Unreadable)],
        ]);
        let mut watch = TreeWatch::capture(&script, id(ROOT, 10)).unwrap();
        assert!(matches!(
            watch.wait_gone(&script, LONG).await,
            Err(RetireError::Unobservable(_))
        ));

        // The listing itself.
        let mut script = Script::new(vec![live_tree()]);
        let mut watch = TreeWatch::capture(&script, id(ROOT, 10)).unwrap();
        script.unlistable = true;
        assert!(matches!(
            watch.wait_gone(&script, LONG).await,
            Err(RetireError::Unobservable(_))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_member_that_never_goes_makes_the_deadline_an_error_not_a_success() {
        let script = Script::new(vec![
            live_tree(),
            vec![run(1, 0, 1, 1), run(102, 1, 101, 12)],
        ]);
        let mut watch = TreeWatch::capture(&script, id(ROOT, 10)).unwrap();
        let error = watch
            .wait_gone(&script, Duration::from_secs(5))
            .await
            .unwrap_err();
        match error {
            RetireError::StillRunning { running, waited } => {
                assert_eq!(running, vec![id(102, 12)]);
                assert!(waited >= Duration::from_secs(5));
            }
            other => panic!("{other}"),
        }
        // A watch that failed to confirm can look again later, from what it already holds.
        let script = Script::new(vec![vec![run(1, 0, 1, 1)]]);
        assert!(watch.wait_gone(&script, LONG).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_zombie_member_does_not_run() {
        let script = Script::new(vec![
            live_tree(),
            vec![
                run(1, 0, 1, 1),
                zombie(ROOT, 1, ROOT, 10),
                zombie(101, 1, 101, 11),
                zombie(102, 101, 101, 12),
            ],
        ]);
        let mut watch = TreeWatch::capture(&script, id(ROOT, 10)).unwrap();
        assert!(watch.wait_gone(&script, LONG).await.is_ok());
    }

    /// The real `/proc`: a leader, and under it a shell that names nothing and waits on a
    /// pipe whose only write end the fixture holds. Dropping the fixture (also while
    /// unwinding) closes that end and ends the leader through the `Child` that owns it; no
    /// process is ever signalled by number.
    struct Fixture {
        leader: Option<std::process::Child>,
        gate: Option<std::io::PipeWriter>,
    }

    impl Fixture {
        fn start() -> (Self, u32) {
            use std::{
                io::BufRead,
                os::unix::process::CommandExt,
                process::{Command, Stdio},
            };
            let (gate_reader, gate) = std::io::pipe().unwrap();
            let mut fixture = Self {
                leader: None,
                gate: Some(gate),
            };
            let mut leader = Command::new("sh")
                .arg("-c")
                // dash points a background command's stdin at /dev/null, so the pipe is kept
                // on fd 3 before the command is backgrounded and handed over from there.
                .arg("exec 3<&0; sh -c \"$0\" <&3 3<&- & wait")
                .arg("echo $$; read _")
                .stdin(Stdio::from(gate_reader))
                .stdout(Stdio::piped())
                .process_group(0)
                .spawn()
                .unwrap();
            let mut ready = std::io::BufReader::new(leader.stdout.take().unwrap());
            fixture.leader = Some(leader);
            let mut line = String::new();
            ready.read_line(&mut line).unwrap();
            let descendant = line.trim().parse().unwrap();
            (fixture, descendant)
        }

        fn leader_pid(&self) -> u32 {
            self.leader.as_ref().unwrap().id()
        }

        fn end_leader(&mut self) {
            let leader = self.leader.as_mut().unwrap();
            leader.kill().unwrap();
            leader.wait().unwrap();
            self.leader = None;
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.gate = None;
            if let Some(mut leader) = self.leader.take() {
                let _ = leader.kill();
                let _ = leader.wait();
            }
        }
    }

    /// A fixture that fails (an assertion, an unwind) while its anonymous descendant lives:
    /// its drop must leave nothing behind, seen from outside by the same PID and start time.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_fixture_that_fails_while_its_descendant_lives_leaves_nothing_behind() {
        let (fixture, descendant) = Fixture::start();
        let leader = TreeWatch::identify(&LinuxProc, fixture.leader_pid()).unwrap();
        let mut watch = TreeWatch::capture(&LinuxProc, leader).unwrap();
        let sleeper = watch
            .members()
            .into_iter()
            .find(|m| m.pid == descendant)
            .expect("the descendant is a member");
        let running = watch.observe(&LinuxProc).unwrap();
        assert!(
            running.contains(&sleeper) && running.contains(&leader),
            "both live before the failure: {running:?}"
        );

        let failed = std::thread::spawn(move || {
            let _owned = fixture;
            panic!("forced failure with the descendant alive");
        })
        .join();
        assert!(failed.is_err(), "the fixture's owner did fail");

        // Nothing signals a process that is not a child, so the table is looked at until
        // the descendant, which reads EOF once the drop closed the pipe, is gone.
        let retired = watch
            .wait_gone(&LinuxProc, Duration::from_secs(600))
            .await
            .unwrap();
        assert!(retired.members.contains(&sleeper));
        assert!(watch.observe(&LinuxProc).unwrap().is_empty());
    }

    #[test]
    fn the_real_proc_tells_present_absent_and_a_reused_start_apart() {
        let own = std::process::id();
        let stat = LinuxProc.stat(own).unwrap().expect("this process exists");
        assert!(!stat.is_gone());
        assert!(LinuxProc.pids().unwrap().contains(&own));
        assert_eq!(
            TreeWatch::identify(&LinuxProc, own).unwrap(),
            id(own, stat.start),
            "the start time identifies the process"
        );
        assert_eq!(
            LinuxProc.stat(u32::MAX - 1).unwrap(),
            None,
            "no such process"
        );
        assert!(
            TreeWatch::identify(&LinuxProc, u32::MAX - 1).is_err(),
            "a root that does not run has no identity"
        );
    }

    /// A command-line scan is blind to this descendant (it names nothing); the tree is not.
    /// It outlives its leader, is reported until the test closes the pipe it waits on, and
    /// only then is the tree confirmed gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_real_anonymous_descendant_outlives_its_leader_and_is_reported_until_it_exits() {
        let (mut fixture, descendant) = Fixture::start();
        let leader = TreeWatch::identify(&LinuxProc, fixture.leader_pid()).unwrap();
        let mut watch = TreeWatch::capture(&LinuxProc, leader).unwrap();
        let sleeper = watch
            .members()
            .into_iter()
            .find(|m| m.pid == descendant)
            .expect("the descendant is a member without being named");

        fixture.end_leader();
        // A deadline of zero: one look, then the verdict. No time is waited.
        let error = watch
            .wait_gone(&LinuxProc, Duration::ZERO)
            .await
            .unwrap_err();
        match error {
            RetireError::StillRunning { running, .. } => {
                assert!(running.contains(&sleeper), "{running:?}");
                assert!(!running.contains(&leader), "the leader was reaped");
            }
            other => panic!("{other}"),
        }

        fixture.gate = None; // the only write end: the descendant reads EOF and ends
        // The descendant is not this process's child, so nothing signals its end; the table
        // is looked at again until it is gone (a hang is for nextest to end).
        let retired = watch
            .wait_gone(&LinuxProc, Duration::from_secs(600))
            .await
            .unwrap();
        assert!(retired.members.contains(&sleeper));
    }
}
