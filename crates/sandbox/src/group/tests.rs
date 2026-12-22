use std::{collections::BTreeMap, io, time::Duration};

use super::*;

/// A scripted process table.
#[derive(Default)]
struct Table {
    processes: BTreeMap<u32, Process>,
    unreadable: Vec<u32>,
    unlistable: bool,
}

impl Table {
    fn with(mut self, pid: u32, start: u64, pgid: u32, zombie: bool) -> Self {
        self.processes.insert(
            pid,
            Process {
                start,
                pgid,
                ppid: 1,
                zombie,
            },
        );
        self
    }
}

impl Source for Table {
    fn process(&self, pid: u32) -> io::Result<Option<Process>> {
        if self.unreadable.contains(&pid) {
            return Err(io::Error::other("unreadable"));
        }
        Ok(self.processes.get(&pid).copied())
    }

    fn members(&self, pgid: u32) -> io::Result<Vec<u32>> {
        if self.unlistable {
            return Err(io::Error::other("unlistable"));
        }
        Ok(self
            .processes
            .iter()
            .filter(|(_, process)| process.pgid == pgid)
            .map(|(&pid, _)| pid)
            .collect())
    }
}

const RECORD: GroupRecord = GroupRecord {
    leader: 500,
    leader_start: 7,
};

// Given: recorded groups in every state the restart check can meet
// When: each is judged
// Then: a running launcher is waited for; an empty group, an exited launcher alone and another
//       process under the group id are gone; members without a leader, and anything unreadable,
//       stay unconfirmed
#[test]
fn a_recorded_group_is_judged_by_its_leader_and_its_members() {
    let cases = [
        (
            "the launcher runs",
            Table::default().with(500, 7, 500, false),
            Some(Recorded::LeaderRunning),
        ),
        ("nothing is left", Table::default(), Some(Recorded::Gone)),
        (
            "the launcher exited and is not reaped yet, alone",
            Table::default().with(500, 7, 500, true),
            Some(Recorded::Gone),
        ),
        (
            "the id names another process, which leads a group of its own",
            Table::default()
                .with(500, 99, 500, false)
                .with(501, 100, 500, false),
            Some(Recorded::Gone),
        ),
        (
            "only zombies are left",
            Table::default().with(501, 8, 500, true),
            Some(Recorded::Gone),
        ),
        (
            "members run and no leader: the launcher was killed early, or a later group lost its \
             leader",
            Table::default().with(501, 8, 500, false),
            None,
        ),
        (
            "the exited launcher with a member still running",
            Table::default()
                .with(500, 7, 500, true)
                .with(501, 8, 500, false),
            None,
        ),
        (
            "the group cannot be listed",
            Table {
                unlistable: true,
                ..Table::default()
            },
            None,
        ),
        (
            "the leader cannot be read",
            Table {
                unreadable: vec![500],
                ..Table::default()
            },
            None,
        ),
        (
            "a member cannot be read",
            Table {
                unreadable: vec![501],
                ..Table::default().with(501, 8, 500, false)
            },
            None,
        ),
    ];
    for (case, table, expected) in cases {
        let judged = judge(&table, RECORD);
        match expected {
            Some(expected) => assert_eq!(judged, expected, "{case}"),
            None => assert!(
                matches!(judged, Recorded::Unconfirmed(_)),
                "{case}: {judged:?}"
            ),
        }
    }
}

// Given: a group leader, a process that leads no group, a zombie and no process
// When: each is recorded
// Then: only the running leader gives a record, with its start time
#[test]
fn only_a_running_group_leader_is_recorded() {
    let table = Table::default()
        .with(500, 7, 500, false)
        .with(501, 8, 500, false)
        .with(502, 9, 502, true);
    assert_eq!(record(&table, 500).unwrap(), RECORD);
    assert!(record(&table, 501).is_err());
    assert!(record(&table, 502).is_err());
    assert_eq!(
        record(&table, 503).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

// Given: a group whose members stay
// When: it is waited for with a deadline
// Then: the wait ends at the deadline with the count of members still running; members kept
//       (the launcher) and zombies are not counted
#[test]
fn a_wait_counts_what_still_runs_at_the_deadline() {
    let table = Table::default()
        .with(500, 7, 500, false)
        .with(501, 8, 500, false)
        .with(502, 9, 500, true);
    let deadline = Instant::now() + Duration::from_millis(30);
    assert!(matches!(
        wait_with(&table, 500, &[500], deadline),
        Err(WaitError::StillRunning(1))
    ));
    assert!(wait_with(&table, 500, &[500, 501], deadline).is_ok());
}

/// A process table that moves on at each listing: listing `n` names the members of `steps[n]`,
/// and every look after it already sees `steps[n + 1]` (the last table stays in force).
struct Changing {
    steps: Vec<Table>,
    listed: std::cell::Cell<usize>,
}

impl Changing {
    fn table(&self, n: usize) -> &Table {
        &self.steps[n.min(self.steps.len() - 1)]
    }
}

impl Source for Changing {
    fn process(&self, pid: u32) -> io::Result<Option<Process>> {
        self.table(self.listed.get()).process(pid)
    }

    fn members(&self, pgid: u32) -> io::Result<Vec<u32>> {
        let n = self.listed.get();
        self.listed.set(n + 1);
        self.table(n).members(pgid)
    }
}

/// A group whose every listing names one new member that is gone when it is looked at.
#[derive(Default)]
struct Churning {
    listed: std::cell::Cell<u32>,
}

impl Source for Churning {
    fn process(&self, _pid: u32) -> io::Result<Option<Process>> {
        Ok(None)
    }

    fn members(&self, _pgid: u32) -> io::Result<Vec<u32>> {
        self.listed.set(self.listed.get() + 1);
        Ok(vec![600 + self.listed.get()])
    }
}

/// A listing that names `listed`, after which `then` is in force.
fn changing(listed: Table, then: Vec<Table>) -> Changing {
    let mut steps = vec![listed];
    steps.extend(then);
    Changing {
        steps,
        listed: std::cell::Cell::new(0),
    }
}

// Given: a leaderless group whose last listed member A starts a member B and exits between the
//        listing and the look at A
// When: the record is judged, and the group is waited for
// Then: neither confirms the group gone from the stale listing: the fresh listing names B, so
//       the judgement is unconfirmed and the wait still counts B at its deadline
#[test]
fn a_member_that_went_during_the_look_needs_a_fresh_listing() {
    let source = || {
        changing(
            Table::default().with(501, 8, 500, false),
            vec![Table::default().with(502, 9, 500, false)],
        )
    };
    assert!(matches!(judge(&source(), RECORD), Recorded::Unconfirmed(_)));
    let deadline = Instant::now() + Duration::from_millis(30);
    assert!(matches!(
        wait_with(&source(), 500, &[], deadline),
        Err(WaitError::StillRunning(1))
    ));

    // A fresh listing that is empty, or holds only zombies already seen, confirms it.
    let gone = || {
        changing(
            Table::default().with(501, 8, 500, false),
            vec![Table::default()],
        )
    };
    assert_eq!(judge(&gone(), RECORD), Recorded::Gone);
    assert!(wait_with(&gone(), 500, &[], deadline).is_ok());
}

// Given: a leaderless group whose members never stop changing (each listed member is gone when
//        it is looked at, and the next listing names another)
// When: it is judged, and waited for
// Then: the judgement is unconfirmed after its rounds, and the wait ends unsettled at its deadline
#[test]
fn a_group_that_keeps_changing_is_never_confirmed_gone() {
    let source = Churning::default;
    assert!(matches!(judge(&source(), RECORD), Recorded::Unconfirmed(_)));
    let deadline = Instant::now() + Duration::from_millis(30);
    assert!(matches!(
        wait_with(&source(), 500, &[], deadline),
        Err(WaitError::Unsettled)
    ));
}

#[cfg(target_os = "macos")]
mod kernel {
    use std::{
        io::{BufRead as _, BufReader},
        os::unix::process::CommandExt as _,
        process::{Child, Command, Stdio},
    };

    use super::*;

    /// A shell that leads a new group and prints `$$` and the pid of a background member that
    /// ignores SIGTERM, then waits for it.
    fn group_with_a_member() -> (Child, u32, u32) {
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "trap '' TERM; sh -c 'trap \"\" TERM; while :; do sleep 1; done' & echo $$ $!; wait",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .process_group(0);
        let mut child = command.spawn().unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let mut pids = line.split_whitespace().map(|pid| pid.parse().unwrap());
        (child, pids.next().unwrap(), pids.next().unwrap())
    }

    fn kill(pid: i32, signal: i32) {
        // SAFETY: signals a process or group this test started.
        unsafe { libc::kill(pid, signal) };
    }

    // Given: a running group with a member that ignores SIGTERM
    // When: it is listed, recorded and judged while its leader runs
    // Then: the kernel lists both, the record is the leader's, and the leader is running
    #[test]
    fn a_running_group_is_listed_and_its_leader_is_running() {
        let (mut leader, pgid, member) = group_with_a_member();
        let mut members = Kernel.members(pgid).unwrap();
        members.sort_unstable();
        assert!(
            members.contains(&pgid) && members.contains(&member),
            "{members:?}"
        );
        let record = record_now(pgid).unwrap();
        assert_eq!(judge_now(record), Recorded::LeaderRunning);
        kill(-(pgid as i32), libc::SIGKILL);
        leader.wait().unwrap();
    }

    // Given: a group whose member ignores SIGTERM
    // When: the group is killed and, before the leader is reaped, waited for
    // Then: the wait confirms that only the unreaped leader is left, and after the reap the record
    //       is judged gone
    #[test]
    fn a_killed_group_is_confirmed_gone_before_its_leader_is_reaped() {
        let (mut leader, pgid, member) = group_with_a_member();
        let record = record_now(pgid).unwrap();
        kill(-(pgid as i32), libc::SIGTERM);
        std::thread::sleep(Duration::from_millis(50));
        assert!(Kernel.process(member).unwrap().is_some_and(|p| !p.zombie));
        kill(-(pgid as i32), libc::SIGKILL);
        wait_until_only(pgid, &[pgid], Instant::now() + Duration::from_secs(10)).unwrap();
        leader.wait().unwrap();
        assert_eq!(judge_now(record), Recorded::Gone);
    }

    // Given: a group whose leader is killed alone while a member still runs (the launcher killed
    //        before its group wait finished)
    // When: the record is judged
    // Then: it stays unconfirmed, and the member is not signalled by the judgement
    #[test]
    fn a_group_without_its_leader_stays_unconfirmed() {
        let (mut leader, pgid, member) = group_with_a_member();
        let record = record_now(pgid).unwrap();
        kill(pgid as i32, libc::SIGKILL);
        leader.wait().unwrap();
        assert!(matches!(judge_now(record), Recorded::Unconfirmed(_)));
        assert!(Kernel.process(member).unwrap().is_some_and(|p| !p.zombie));
        kill(member as i32, libc::SIGKILL);
        wait_until_only(pgid, &[], Instant::now() + Duration::from_secs(10)).unwrap();
        assert_eq!(judge_now(record), Recorded::Gone);
    }

    // Given: a group leader that exited and is not reaped yet
    // When: it is read and its record judged
    // Then: the kernel answers for the zombie with its group and start time, so the record is
    //       judged by its (empty) group, which is gone
    #[test]
    fn an_unreaped_leader_is_read_as_a_zombie_of_its_group() {
        let mut leader = Command::new("/bin/sleep")
            .arg("0.2")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = leader.id();
        let record = record_now(pid).unwrap();
        // SAFETY: waits for this test's child without reaping it (WNOWAIT).
        let waited = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                pid,
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited, 0);
        let zombie = Kernel.process(pid).unwrap().unwrap();
        assert!(zombie.zombie, "{zombie:?}");
        assert_eq!(zombie.pgid, pid);
        assert_eq!(zombie.start, record.leader_start);
        assert_eq!(zombie.ppid, std::process::id());
        assert_eq!(judge_now(record), Recorded::Gone);
        leader.wait().unwrap();
        assert_eq!(Kernel.process(pid).unwrap(), None);
    }

    // Given: this process
    // When: the whole process table is listed
    // Then: it lists this process and its parent
    #[test]
    fn the_whole_table_lists_this_process() {
        let pids = all_pids().unwrap();
        assert!(pids.contains(&std::process::id()));
        let me = Kernel.process(std::process::id()).unwrap().unwrap();
        assert!(pids.contains(&me.ppid), "{}", me.ppid);
    }

    // Given: a record whose start time is not the running leader's (the pid was reused)
    // When: it is judged
    // Then: it is gone: the old group ended before its id could be given to another process
    #[test]
    fn a_reused_group_id_means_the_old_group_ended() {
        let (mut leader, pgid, _member) = group_with_a_member();
        let mut record = record_now(pgid).unwrap();
        record.leader_start -= 1;
        assert_eq!(judge_now(record), Recorded::Gone);
        kill(-(pgid as i32), libc::SIGKILL);
        leader.wait().unwrap();
    }
}
