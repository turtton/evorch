//! The boundary record: what it keeps, and when a launch of the run may go on. Every look at
//! the process table is scripted, so that "gone", "a reused PID" and "cannot be observed" are
//! told apart without any real process.

use std::collections::BTreeMap;

use super::*;
use crate::{ContentBlock, Message, Role, provider::claude_agent_sdk::session::ProcStat};

/// The run every fixture of this module is of.
const TEST_RUN: &str = "run-1";

fn settle(
    run: &RunDir,
    binding: Option<&Binding>,
    source: &dyn ProcSource,
    purpose: &Purpose<'_>,
) -> Result<Settled, IntentRefusal> {
    super::settle(run, TEST_RUN, binding, source, purpose)
}

fn stopped(run: &RunDir) -> Result<Option<Stopped>, IntentRefusal> {
    super::stopped(run, TEST_RUN)
}

fn pending_unsent(run: &RunDir) -> Result<Option<Intent>, IntentRefusal> {
    super::pending_unsent(run, TEST_RUN)
}

#[derive(Default)]
pub(in super::super) struct Table {
    pub(in super::super) procs: BTreeMap<u32, ProcStat>,
    /// Every listing of the table fails.
    pub(in super::super) unlistable: Option<String>,
    /// A look at one of these fails (permission, I/O).
    pub(in super::super) unreadable: Vec<u32>,
    /// This very process is missing from the listing, as when `/proc` is not the host's.
    pub(in super::super) own_missing: bool,
    /// Another user's process by a general look (not ours to consider), but refused to a look
    /// at a recorded PID, as `hidepid` does.
    pub(in super::super) foreign: Vec<u32>,
}

fn proc(state: char, start: u64) -> ProcStat {
    ProcStat {
        state,
        ppid: 1,
        pgid: 1,
        sid: 1,
        start,
    }
}

impl Table {
    pub(in super::super) fn running(mut self, pid: u32, start: u64) -> Self {
        self.procs.insert(pid, proc('S', start));
        self
    }

    pub(in super::super) fn zombie(mut self, pid: u32, start: u64) -> Self {
        self.procs.insert(pid, proc('Z', start));
        self
    }
}

impl ProcSource for Table {
    fn pids(&self) -> Result<Vec<u32>, String> {
        if let Some(error) = &self.unlistable {
            return Err(error.clone());
        }
        let mut pids: Vec<u32> = self.procs.keys().copied().collect();
        if !self.own_missing {
            pids.push(std::process::id());
        }
        Ok(pids)
    }

    fn stat(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        if self.unreadable.contains(&pid) {
            return Err(format!("pid {pid}: permission denied"));
        }
        if self.foreign.contains(&pid) {
            return Ok(None);
        }
        Ok(self.procs.get(&pid).copied())
    }

    fn stat_recorded(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        if self.foreign.contains(&pid) {
            return Err(format!("pid {pid}: permission denied"));
        }
        self.stat(pid)
    }

    fn ns_pids(&self, _pid: u32) -> Result<Option<Vec<u32>>, String> {
        Ok(None)
    }

    fn group_source(&self) -> &dyn sandbox::group::Source {
        self
    }
}

/// The table's own process groups: on macOS the synthetic PIDs never reach the real kernel,
/// where one may belong to another user's process and be refused.
impl sandbox::group::Source for Table {
    fn process(&self, pid: u32) -> std::io::Result<Option<sandbox::group::Process>> {
        if self.unreadable.contains(&pid) || self.foreign.contains(&pid) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("process {pid} cannot be read: Operation not permitted"),
            ));
        }
        Ok(self.procs.get(&pid).map(|stat| sandbox::group::Process {
            start: stat.start,
            pgid: stat.pgid,
            ppid: stat.ppid,
            zombie: stat.is_gone(),
        }))
    }

    fn members(&self, pgid: u32) -> std::io::Result<Vec<u32>> {
        Ok(self
            .procs
            .iter()
            .filter(|(_, stat)| stat.pgid == pgid)
            .map(|(&pid, _)| pid)
            .collect())
    }
}

pub(in super::super) const ROOT: Proc = Proc {
    pid: 400,
    start: 40,
};
pub(in super::super) const INIT: Proc = Proc {
    pid: 401,
    start: 41,
};
pub(in super::super) const INNER: Proc = Proc {
    pid: 402,
    start: 42,
};

const INTENT_FORMAT_NEXT: u32 = INTENT_FORMAT + 1;

pub(in super::super) fn tree() -> TreeRecord {
    TreeRecord {
        root: Some(ROOT),
        init: Some(INIT),
        members: vec![ROOT, INIT, INNER],
    }
}

fn text(role: Role, text: &str) -> Message {
    Message {
        role,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

fn key_over(before: &[Message], after: &[Message]) -> IntentKey {
    let before: Vec<&Message> = before.iter().collect();
    let after: Vec<&Message> = after.iter().collect();
    IntentKey::of("checkpoint-1", &before, &after)
}

fn conversations() -> (Vec<Message>, Vec<Message>) {
    (
        vec![text(Role::User, "goal"), text(Role::Assistant, "answer")],
        vec![text(Role::User, "checkpoint and the latest input")],
    )
}

fn intent(resumable: bool, tree: TreeRecord) -> Intent {
    let (before, after) = conversations();
    Intent::new(
        "run-1",
        "boundary-1",
        key_over(&before, &after),
        Some(("old-session", &["call-1".to_owned()], resumable)),
        tree,
        false,
    )
}

fn dir() -> (tempfile::TempDir, RunDir) {
    let temp = tempfile::tempdir().unwrap();
    let run = RunDir(temp.path().join("run"));
    std::fs::create_dir_all(&run.0).unwrap();
    (temp, run)
}

fn binding(session: &str, pending: &[&str]) -> Binding {
    Binding {
        awaiting: None,
        in_flight: None,
        catalog_evidence: None,
        format: store::BINDING_FORMAT,
        run_id: "run-1".into(),
        profile: "sdk".into(),
        account: "acct".into(),
        session_id: session.into(),
        versions: store::Versions {
            protocol: 1,
            sdk: "sdk".into(),
            claude_code: "cc".into(),
            node: "node".into(),
        },
        model: "m".into(),
        system_digest: "sys".into(),
        catalog_digest: "cat".into(),
        max_output_tokens: None,
        effort: None,
        host: store::HostPosition {
            messages: 2,
            fingerprint: "fp".into(),
        },
        sdk: None,
        pending: pending.iter().map(|call| (*call).to_owned()).collect(),
        turns: 1,
        holder: 0,
        transition: None,
        home: None,
    }
}

fn restage<'a>(
    before: &'a [&'a Message],
    after: &'a [&'a Message],
    checkpoint: &'a str,
) -> Purpose<'a> {
    Purpose::Restage {
        checkpoint,
        before,
        after,
    }
}

// Given: a record whose processes are all absent, one whose PID is another process now (its
//        start time differs), and one whose process is a zombie
// When: the tree is confirmed gone
// Then: each of them counts as not running
#[test]
fn an_absent_a_reused_and_a_zombie_process_are_not_running() {
    let reused = Table::default()
        .running(ROOT.pid, ROOT.start + 1000)
        .running(INIT.pid, INIT.start + 1000)
        .running(INNER.pid, INNER.start + 1000);
    let zombies = Table::default()
        .zombie(ROOT.pid, ROOT.start)
        .zombie(INIT.pid, INIT.start)
        .zombie(INNER.pid, INNER.start);
    for table in [Table::default(), reused, zombies] {
        assert_eq!(confirm_gone(&table, &tree()), Ok(()));
    }
}

// Given: a recorded tree of which exactly one process still runs, at the same start time
// When: the tree is confirmed gone
// Then: it is refused, naming that process, whichever of root, init or an inner member runs
#[test]
fn any_recorded_process_that_still_runs_refuses_the_launch() {
    for survivor in [ROOT, INIT, INNER] {
        let table = Table::default().running(survivor.pid, survivor.start);
        assert_eq!(
            confirm_gone(&table, &tree()),
            Err(IntentRefusal::TreeStillRunning(vec![survivor])),
            "{survivor:?} survives"
        );
    }
}

// Given: a process table that cannot be listed, one whose entry cannot be read, and one that
//        does not even list this process
// When: the tree is confirmed gone
// Then: each is "cannot be observed", which is not "gone" and is not "runs" either
#[test]
fn a_table_that_cannot_be_observed_is_never_read_as_gone() {
    let unlistable = Table {
        unlistable: Some("cannot list /proc".into()),
        ..Table::default()
    };
    let unreadable = Table {
        unreadable: vec![INNER.pid],
        ..Table::default()
    };
    let foreign = Table {
        own_missing: true,
        ..Table::default()
    };
    // A recorded PID that cannot be opened is not shown to be another process.
    let refused = Table {
        foreign: vec![INNER.pid],
        ..Table::default()
    };
    for table in [unlistable, unreadable, foreign, refused] {
        assert!(
            matches!(
                confirm_gone(&table, &tree()),
                Err(IntentRefusal::TreeUnobservable(_))
            ),
            "{:?}",
            confirm_gone(&table, &tree())
        );
    }
    // A process that runs is certain, even next to one that cannot be seen.
    let both = Table {
        unreadable: vec![INNER.pid],
        ..Table::default().running(ROOT.pid, ROOT.start)
    };
    assert_eq!(
        confirm_gone(&both, &tree()),
        Err(IntentRefusal::TreeStillRunning(vec![ROOT]))
    );
}

// Given: a record with no init (the namespace was never pinned), one with no root (the bridge's
//        own process) though the init and the members are there, or no tree at all
// When: the tree is confirmed gone against an empty table
// Then: nothing proves the end, so it is refused
#[test]
fn a_record_without_a_pinned_init_or_a_root_proves_nothing() {
    let mut trees = vec![
        TreeRecord::default(),
        TreeRecord {
            root: None,
            members: vec![INIT, INNER],
            ..tree()
        },
        TreeRecord {
            root: None,
            members: Vec::new(),
            ..tree()
        },
    ];
    // macOS has no namespace init: its record is judged by the launcher's group instead.
    if !cfg!(target_os = "macos") {
        trees.push(TreeRecord {
            init: None,
            ..tree()
        });
    }
    for tree in trees {
        assert_eq!(
            confirm_gone(&Table::default(), &tree),
            Err(IntentRefusal::TreeUnrecorded)
        );
    }
}

// Given: a record that is unreadable, one that is not JSON and one of another format, next to a
//        neighbouring run with a sound one
// When: each run's record is settled
// Then: each broken one refuses its own run with its own typed error, and the neighbour's is
//       read as usual
#[test]
fn a_broken_record_refuses_its_own_run_alone() {
    let (_a, unparsable) = dir();
    std::fs::write(unparsable.0.join(INTENT_FILE), b"{not json").unwrap();
    let (_b, other_format) = dir();
    let mut stale = intent(true, tree());
    stale.format = INTENT_FORMAT_NEXT;
    std::fs::write(
        other_format.0.join(INTENT_FILE),
        serde_json::to_vec(&stale).unwrap(),
    )
    .unwrap();
    let (_c, unreadable) = dir();
    std::fs::create_dir(unreadable.0.join(INTENT_FILE)).unwrap();
    let (_d, neighbour) = dir();
    neighbour.write_intent(&intent(false, tree())).unwrap();

    let table = Table::default();
    let settle_request = |run: &RunDir| {
        settle(run, None, &table, &Purpose::Request { after: &[] })
            .map(|settled| format!("{settled:?}"))
    };
    assert!(matches!(
        settle_request(&unparsable),
        Err(IntentRefusal::Unparsable { .. })
    ));
    assert!(matches!(
        settle_request(&other_format),
        Err(IntentRefusal::OtherFormat {
            found: INTENT_FORMAT_NEXT,
            expected: INTENT_FORMAT,
            ..
        })
    ));
    assert!(matches!(
        settle_request(&unreadable),
        Err(IntentRefusal::Unreadable { .. })
    ));
    assert!(matches!(
        settle_request(&neighbour),
        Err(IntentRefusal::Held { .. })
    ));
    // The broken records are left as they are.
    assert!(unparsable.0.join(INTENT_FILE).exists());
    assert!(other_format.0.join(INTENT_FILE).exists());
}

// Given: a run that was killed with its copy completed (it resumes under its own ID)
// When: the next request settles the record
// Then: with the old tree gone the record is dropped and the request goes on; while a recorded
//       process runs, or cannot be seen, the record is kept and nothing launches
#[test]
fn a_completed_copy_resumes_once_the_old_tree_is_seen_gone() {
    let (_temp, run) = dir();
    run.write_intent(&intent(true, tree())).unwrap();
    let running = Table::default().running(INNER.pid, INNER.start);
    assert!(matches!(
        settle(&run, None, &running, &Purpose::Request { after: &[] }),
        Err(IntentRefusal::TreeStillRunning(_))
    ));
    let blind = Table {
        unlistable: Some("no /proc".into()),
        ..Table::default()
    };
    assert!(matches!(
        settle(&run, None, &blind, &Purpose::Request { after: &[] }),
        Err(IntentRefusal::TreeUnobservable(_))
    ));
    assert!(
        run.read_intent().unwrap().is_some(),
        "kept while not proven"
    );

    let settled = settle(
        &run,
        None,
        &Table::default(),
        &Purpose::Request { after: &[] },
    )
    .unwrap();
    assert!(matches!(settled, Settled::Dropped));
    assert_eq!(run.read_intent().unwrap(), None);
}

// Given: a run killed with a tool call waiting (its copy cannot resume)
// When: an ordinary request settles the record
// Then: it is refused with the held boundary named, however long ago the tree ended, and the
//       record stays
#[test]
fn a_session_killed_with_a_call_waiting_is_never_resumed_by_a_request() {
    let (_temp, run) = dir();
    run.write_intent(&intent(false, tree())).unwrap();
    for _ in 0..2 {
        assert_eq!(
            settle(
                &run,
                None,
                &Table::default(),
                &Purpose::Request { after: &[] }
            )
            .map(drop),
            Err(IntentRefusal::Held {
                boundary_id: "boundary-1".into(),
                checkpoint: "checkpoint-1".into(),
            })
        );
    }
    assert!(run.read_intent().unwrap().is_some());
}

// Given: a held boundary and the run's record of the session it stopped
// When: a restage names the same checkpoint over the same cut and projection, with input
//       confirmed after both
// Then: it is the held boundary; and changing any one of the checkpoint, a cut message, the
//       projection, the session or the calls it waited on makes it another
#[test]
fn only_the_same_boundary_completes_a_held_one() {
    let (_temp, run) = dir();
    run.write_intent(&intent(false, tree())).unwrap();
    let (before, after) = conversations();
    let recorded = binding("old-session", &["call-1"]);
    let table = Table::default();
    let settle_with =
        |before: &[Message], after: &[Message], checkpoint: &str, record: &Binding| {
            let before: Vec<&Message> = before.iter().collect();
            let after: Vec<&Message> = after.iter().collect();
            settle(
                &run,
                Some(record),
                &table,
                &restage(&before, &after, checkpoint),
            )
            .map(drop)
        };
    // Input confirmed since: after both, once.
    let mut before_later = before.clone();
    before_later.push(text(Role::User, "typed while the run was stopped"));
    let mut after_later = after.clone();
    after_later.push(text(Role::User, "typed while the run was stopped"));
    assert_eq!(
        settle_with(&before_later, &after_later, "checkpoint-1", &recorded),
        Ok(())
    );

    let mut cut_changed = before.clone();
    cut_changed[1] = text(Role::Assistant, "another answer");
    let mut shorter = before.clone();
    shorter.pop();
    let mut projection_changed = after.clone();
    projection_changed[0] = text(Role::User, "checkpoint and another input");
    let mut empty_projection = after.clone();
    empty_projection.clear();
    let mut cases: Vec<(&str, Result<(), IntentRefusal>)> = vec![
        (
            "checkpoint",
            settle_with(&before, &after, "checkpoint-2", &recorded),
        ),
        (
            "cut message",
            settle_with(&cut_changed, &after, "checkpoint-1", &recorded),
        ),
        (
            "cut shorter",
            settle_with(&shorter, &after, "checkpoint-1", &recorded),
        ),
        (
            "projection",
            settle_with(&before, &projection_changed, "checkpoint-1", &recorded),
        ),
        (
            "projection emptied",
            settle_with(&before, &empty_projection, "checkpoint-1", &recorded),
        ),
        (
            "session",
            settle_with(
                &before,
                &after,
                "checkpoint-1",
                &binding("other", &["call-1"]),
            ),
        ),
        (
            "calls",
            settle_with(
                &before,
                &after,
                "checkpoint-1",
                &binding("old-session", &["call-2"]),
            ),
        ),
    ];
    for (changed, result) in cases.drain(..) {
        assert!(
            matches!(result, Err(IntentRefusal::Mismatch { .. })),
            "{changed}: {result:?}"
        );
    }
    // No record of the run at all is not the stopped session either.
    let before_refs: Vec<&Message> = before.iter().collect();
    let after_refs: Vec<&Message> = after.iter().collect();
    assert!(matches!(
        settle(
            &run,
            None,
            &table,
            &restage(&before_refs, &after_refs, "checkpoint-1")
        ),
        Err(IntentRefusal::Mismatch { .. })
    ));
}

// Given: a record left over after the run's binding already names its boundary (the removal
//        was lost to a crash)
// When: the next request settles it, with the recorded tree gone; and again with the tree
//       missing from the record (no root, no init, nothing), alive, or not observable
// Then: with the tree seen gone it is complete: the record goes and the launch is judged as
//       before; in every other case the binding's agreement spares nothing: the launch is
//       refused with its own typed reason and the record stays
#[test]
fn a_record_of_a_boundary_the_binding_already_names_is_removed_only_over_a_tree_seen_gone() {
    let adopted = {
        let mut adopted = binding("new-session", &[]);
        adopted.transition = Some(store::Transition {
            boundary_id: "boundary-1".into(),
            method: store::Method::HostSummary,
            reasons: vec!["compaction".into()],
            old_build: None,
            new_build: None,
            old_catalog: None,
            new_catalog: None,
            old_catalog_digest: "cat".into(),
            new_catalog_digest: "cat".into(),
            session_id: "new-session".into(),
            host_messages: 0,
            sdk_entries: None,
            member: None,
            old_model: None,
            new_model: None,
            old_system_digest: None,
            new_system_digest: None,
            replaced: Some("old-session".into()),
            checkpoint: Some("checkpoint-1".into()),
            finding: None,
        });
        adopted
    };
    let refused = |tree: TreeRecord, table: &Table| {
        let (_temp, run) = dir();
        run.write_intent(&intent(false, tree)).unwrap();
        let result = settle(
            &run,
            Some(&adopted),
            table,
            &Purpose::Request { after: &[] },
        )
        .map(drop);
        assert!(run.read_intent().unwrap().is_some(), "the record stays");
        result
    };
    let mut trees = vec![
        TreeRecord::default(),
        TreeRecord {
            root: None,
            ..tree()
        },
    ];
    if !cfg!(target_os = "macos") {
        trees.push(TreeRecord {
            init: None,
            ..tree()
        });
    }
    for tree in trees {
        assert_eq!(
            refused(tree.clone(), &Table::default()),
            Err(IntentRefusal::TreeUnrecorded),
            "{tree:?}"
        );
    }
    for survivor in [ROOT, INIT, INNER] {
        assert_eq!(
            refused(
                tree(),
                &Table::default().running(survivor.pid, survivor.start)
            ),
            Err(IntentRefusal::TreeStillRunning(vec![survivor])),
        );
    }
    let blind = Table {
        unlistable: Some("no /proc".into()),
        ..Table::default()
    };
    assert!(matches!(
        refused(tree(), &blind),
        Err(IntentRefusal::TreeUnobservable(_))
    ));
    let denied = Table {
        foreign: vec![ROOT.pid],
        ..Table::default()
    };
    assert!(matches!(
        refused(tree(), &denied),
        Err(IntentRefusal::TreeUnobservable(_))
    ));

    let (_temp, run) = dir();
    run.write_intent(&intent(false, tree())).unwrap();
    let settled = settle(
        &run,
        Some(&adopted),
        &Table::default(),
        &Purpose::Request { after: &[] },
    )
    .unwrap();
    assert!(matches!(settled, Settled::Clear));
    assert_eq!(run.read_intent().unwrap(), None);
}

// Given: a record whose stored key is over nothing: no checkpoint, no replaced host messages,
//        or an empty projection (the digest of an empty list is one value like any other)
// When: it is read, and settled by an ordinary request and by a restage whose own conversations
//       are empty on that side too
// Then: it is refused with its own typed reason each time, never taken to be the boundary asked
//       for, and it stays on disk
#[test]
fn a_record_whose_key_covers_nothing_is_never_the_boundary_asked_for() {
    let (before, after) = conversations();
    let none: Vec<Message> = Vec::new();
    let key_of = |checkpoint: &str, before: &[Message], after: &[Message]| {
        let before: Vec<&Message> = before.iter().collect();
        let after: Vec<&Message> = after.iter().collect();
        IntentKey::of(checkpoint, &before, &after)
    };
    let cases = [
        ("checkpoint", key_of("", &before, &after)),
        ("cut", key_of("checkpoint-1", &none, &after)),
        ("projection", key_of("checkpoint-1", &before, &none)),
    ];
    for (what, key) in cases {
        let mut broken = intent(false, tree());
        broken.key = key.clone();
        let (_temp, run) = dir();
        run.write_intent(&broken).unwrap();
        let named = |result: Result<Option<Intent>, IntentRefusal>| match result {
            Err(IntentRefusal::Incomplete { what: found, .. }) => found.to_owned(),
            other => panic!("{what}: {other:?}"),
        };
        assert!(named(run.read_intent()).starts_with(what), "{what}");
        let table = Table::default();
        let before_refs: Vec<&Message> = if what == "cut" {
            Vec::new()
        } else {
            before.iter().collect()
        };
        let after_refs: Vec<&Message> = if what == "projection" {
            Vec::new()
        } else {
            after.iter().collect()
        };
        let checkpoint = if what == "checkpoint" {
            ""
        } else {
            "checkpoint-1"
        };
        let held = binding("old-session", &["call-1"]);
        for purpose in [
            Purpose::Request { after: &[] },
            restage(&before_refs, &after_refs, checkpoint),
        ] {
            let result = settle(&run, Some(&held), &table, &purpose).map(drop);
            assert!(
                matches!(result, Err(IntentRefusal::Incomplete { .. })),
                "{what}: {result:?}"
            );
        }
        assert!(run.0.join(INTENT_FILE).exists(), "{what}: the record stays");
        assert!(!key.covers(checkpoint, &before_refs, &after_refs), "{what}");
    }
}

// Given: a guard over a record
// When: it is dropped without the candidate having taken the run over
// Then: the record goes only when the old tree is confirmed gone and its copy is a completed
//       one; adoption removes it in every case
#[test]
fn the_guard_keeps_the_record_unless_the_old_copy_resumes_and_its_tree_is_gone() {
    let cases = [
        // (resumable, gone, kept after a drop)
        (true, true, false),
        (true, false, true),
        (false, true, true),
        (false, false, true),
    ];
    for (resumable, gone, kept) in cases {
        let (_temp, run) = dir();
        let record = intent(resumable, tree());
        run.write_intent(&record).unwrap();
        let mut guard = IntentGuard::new(run.clone(), record, false);
        if gone {
            guard.old_tree_gone();
        }
        drop(guard);
        assert_eq!(
            run.read_intent().unwrap().is_some(),
            kept,
            "resumable {resumable}, gone {gone}"
        );
    }
    let (_temp, run) = dir();
    let record = intent(false, tree());
    run.write_intent(&record).unwrap();
    IntentGuard::new(run.clone(), record, true).settle_adopted();
    assert_eq!(run.read_intent().unwrap(), None);
}

// Given: a kill that could not be confirmed, so the tree is seen again
// When: the guard refreshes the record
// Then: the freshest members are on disk, and a refresh that saw no init does not erase the
//       init recorded before the kill
#[test]
fn a_refresh_keeps_the_pinned_init() {
    let (_temp, run) = dir();
    let record = intent(true, tree());
    run.write_intent(&record).unwrap();
    let mut guard = IntentGuard::new(run.clone(), record, false);
    let extended = TreeRecord {
        members: vec![
            ROOT,
            INIT,
            INNER,
            Proc {
                pid: 403,
                start: 43,
            },
        ],
        ..tree()
    };
    guard.refresh_tree(extended.clone());
    assert_eq!(run.read_intent().unwrap().unwrap().tree, extended);
    guard.refresh_tree(TreeRecord::default());
    assert_eq!(
        run.read_intent().unwrap().unwrap().tree,
        extended,
        "a look that found nothing does not erase what was pinned"
    );
}

fn unsent_intent(tree: TreeRecord) -> Intent {
    let (before, after) = conversations();
    Intent::new(
        "run-1",
        "boundary-1",
        key_over(&before, &after),
        Some(("old-session", &[], false)),
        tree,
        true,
    )
}

fn refs(messages: &[Message]) -> Vec<&Message> {
    messages.iter().collect()
}

// Given: the record of a boundary whose session took the run over and was reclaimed before its
//        first request (the binding still names that session), the old tree gone
// When: the run's next request, whose conversation starts from the projection, settles it
// Then: the boundary is held for a new session, whatever follows the projection, and the record
//       stays until that session takes over
#[test]
fn a_reclaimed_unsent_boundary_is_completed_by_a_request_over_its_projection() {
    let (_temp, run) = dir();
    run.write_intent(&unsent_intent(tree())).unwrap();
    let (_, after) = conversations();
    let mut later = after.clone();
    later.push(text(Role::Assistant, "an answer"));
    later.push(text(Role::User, "typed since"));
    let reclaimed = binding("old-session", &[]);
    for conversation in [&after, &later] {
        let settled = settle(
            &run,
            Some(&reclaimed),
            &Table::default(),
            &Purpose::Request {
                after: &refs(conversation),
            },
        )
        .unwrap();
        let Settled::Held(held) = settled else {
            panic!("a reclaimed unsent boundary is held, not dropped: {settled:?}");
        };
        assert_eq!(*held, unsent_intent(tree()));
        assert_eq!(run.read_intent().unwrap(), Some(unsent_intent(tree())));
    }
}

// Given: the same record
// When: the request differs by one thing: its projection (a changed, a missing or an empty
//       first message), the run's session record (another session, one that waits on a call, or
//       none), a tree still running or not observable, or the record is not an unsent one
// Then: each is refused with its own typed reason and the record stays; a restage of an unsent
//       boundary is refused too
#[test]
fn a_reclaimed_unsent_boundary_is_refused_for_every_single_difference() {
    let (_, after) = conversations();
    let changed = vec![text(Role::User, "checkpoint and another input")];
    let reclaimed = binding("old-session", &[]);
    let waiting = binding("old-session", &["call-1"]);
    let other = binding("another-session", &[]);
    let running = Table::default().running(INNER.pid, INNER.start);
    let blind = Table {
        unlistable: Some("no /proc".into()),
        ..Table::default()
    };
    let none: Vec<Message> = Vec::new();
    type Case<'a> = (&'a str, &'a [Message], Option<&'a Binding>, &'a Table, bool);
    let cases: [Case<'_>; 8] = [
        (
            "changed projection",
            &changed,
            Some(&reclaimed),
            &Table::default(),
            false,
        ),
        (
            "empty projection",
            &none,
            Some(&reclaimed),
            &Table::default(),
            false,
        ),
        (
            "other session",
            &after,
            Some(&other),
            &Table::default(),
            false,
        ),
        (
            "session waiting on a call",
            &after,
            Some(&waiting),
            &Table::default(),
            false,
        ),
        ("no record", &after, None, &Table::default(), false),
        ("tree running", &after, Some(&reclaimed), &running, false),
        ("tree unobservable", &after, Some(&reclaimed), &blind, false),
        (
            "not unsent",
            &after,
            Some(&reclaimed),
            &Table::default(),
            true,
        ),
    ];
    for (name, conversation, record, table, held_for_a_call) in cases {
        let (_temp, run) = dir();
        let stored = if held_for_a_call {
            intent(false, tree())
        } else {
            unsent_intent(tree())
        };
        run.write_intent(&stored).unwrap();
        let result = settle(
            &run,
            record,
            table,
            &Purpose::Request {
                after: &refs(conversation),
            },
        )
        .map(drop);
        let expected = match name {
            "tree running" => Err(IntentRefusal::TreeStillRunning(vec![INNER])),
            "tree unobservable" => {
                assert!(
                    matches!(result, Err(IntentRefusal::TreeUnobservable(_))),
                    "{name}: {result:?}"
                );
                assert_eq!(run.read_intent().unwrap(), Some(stored));
                continue;
            }
            "not unsent" => Err(IntentRefusal::Held {
                boundary_id: "boundary-1".into(),
                checkpoint: "checkpoint-1".into(),
            }),
            _ => {
                assert!(
                    matches!(result, Err(IntentRefusal::Mismatch { .. })),
                    "{name}: {result:?}"
                );
                assert_eq!(run.read_intent().unwrap(), Some(stored));
                continue;
            }
        };
        assert_eq!(result, expected, "{name}");
        assert_eq!(run.read_intent().unwrap(), Some(stored), "{name}");
    }
    let (_temp, run) = dir();
    run.write_intent(&unsent_intent(tree())).unwrap();
    let (before, after) = conversations();
    let (before, after) = (refs(&before), refs(&after));
    assert!(matches!(
        settle(
            &run,
            Some(&reclaimed),
            &Table::default(),
            &restage(&before, &after, "checkpoint-1")
        )
        .map(drop),
        Err(IntentRefusal::Mismatch { .. })
    ));
}

/// The run's session record as a boundary leaves it: naming `session`, the boundary and its
/// checkpoint.
fn named(session: &str, boundary: &str, checkpoint: &str) -> Binding {
    let mut record = binding(session, &[]);
    record.transition = Some(store::Transition {
        boundary_id: boundary.into(),
        method: store::Method::HostSummary,
        reasons: vec!["compaction".into()],
        old_build: None,
        new_build: None,
        old_catalog: None,
        new_catalog: None,
        old_catalog_digest: "cat".into(),
        new_catalog_digest: "cat".into(),
        session_id: session.into(),
        host_messages: 0,
        sdk_entries: None,
        member: None,
        old_model: None,
        new_model: None,
        old_system_digest: None,
        new_system_digest: None,
        replaced: None,
        checkpoint: Some(checkpoint.into()),
        finding: None,
    });
    record
}

// Given: the record of an unsent boundary, the run's session record that names the session it
//        reclaimed, and a run directory
// When: the run's next request goes to a destination that is not the SDK backend
// Then: with the tree seen gone the directory and the record are removed and the record is
//       returned; while a recorded process runs, or the table cannot be read, nothing is removed;
//       a record of any other kind, or none, is left as it is
#[test]
fn closing_an_unsent_boundary_removes_the_records_only_over_a_tree_seen_gone() {
    let blind = Table {
        unlistable: Some("no /proc".into()),
        ..Table::default()
    };
    let running = Table::default().running(ROOT.pid, ROOT.start);
    let reclaimed = named("old-session", "boundary-1", "checkpoint-1");
    for (name, table) in [("running", &running), ("unobservable", &blind)] {
        let (_temp, run) = dir();
        run.write_intent(&unsent_intent(tree())).unwrap();
        run.write(&reclaimed).unwrap();
        assert!(close_unsent(&run, table).is_err(), "{name}");
        assert_eq!(
            run.read_intent().unwrap(),
            Some(unsent_intent(tree())),
            "{name}: nothing was removed"
        );
        assert!(run.read().unwrap().is_some(), "{name}: the binding stays");
    }
    let (_temp, run) = dir();
    run.write_intent(&unsent_intent(tree())).unwrap();
    run.write(&reclaimed).unwrap();
    assert_eq!(
        close_unsent(&run, &Table::default()).unwrap(),
        Some(unsent_intent(tree()))
    );
    assert!(!run.0.exists(), "the run's directory is gone");

    let (_temp, run) = dir();
    assert_eq!(close_unsent(&run, &Table::default()).unwrap(), None);
    run.write_intent(&intent(false, tree())).unwrap();
    assert_eq!(close_unsent(&run, &Table::default()).unwrap(), None);
    assert_eq!(
        run.read_intent().unwrap(),
        Some(intent(false, tree())),
        "a held boundary of a stopped session is not an unsent one"
    );
}

// Given: the record of an unsent boundary (its tree seen gone) beside a run's session record that
//        is, in turn: the reclaimed session's; another session's of the same boundary (it took
//        over and its first request was answered, and only the stale record was left); one of
//        another boundary, another checkpoint, no boundary, another run; none; and one that
//        cannot be read
// When: the run's next request goes to a destination that is not the SDK backend
// Then: only the reclaimed session's record is removed with the directory; the session of the
//       same boundary that took over keeps its record and directory and loses only the stale
//       record; every other case is refused with its own typed reason and nothing is removed
#[test]
fn closing_an_unsent_boundary_never_removes_a_record_the_boundary_did_not_reclaim() {
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Outcome {
        Removed,
        OnlyTheRecord,
        Mismatch,
        Unreadable,
    }
    let mut other_run = named("old-session", "boundary-1", "checkpoint-1");
    other_run.run_id = "run-2".into();
    let mut no_boundary = named("old-session", "boundary-1", "checkpoint-1");
    no_boundary.transition = None;
    let cases: [(&str, Option<Binding>, Outcome); 8] = [
        (
            "the reclaimed session's",
            Some(named("old-session", "boundary-1", "checkpoint-1")),
            Outcome::Removed,
        ),
        (
            "another session of the same boundary",
            Some(named("new-session", "boundary-1", "checkpoint-1")),
            Outcome::OnlyTheRecord,
        ),
        (
            "another boundary",
            Some(named("old-session", "boundary-9", "checkpoint-1")),
            Outcome::Mismatch,
        ),
        (
            "another checkpoint",
            Some(named("old-session", "boundary-1", "checkpoint-9")),
            Outcome::Mismatch,
        ),
        ("no boundary", Some(no_boundary), Outcome::Mismatch),
        ("another run", Some(other_run), Outcome::Mismatch),
        ("none", None, Outcome::Mismatch),
        ("unreadable", None, Outcome::Unreadable),
    ];
    for (name, record, expected) in cases {
        let (_temp, run) = dir();
        run.write_intent(&unsent_intent(tree())).unwrap();
        if let Some(record) = &record {
            run.write(record).unwrap();
        }
        if name == "unreadable" {
            std::fs::write(run.0.join("binding.json"), b"{not json").unwrap();
        }
        let before = std::fs::read(run.0.join("binding.json")).ok();
        let result = close_unsent(&run, &Table::default());
        let seen = match &result {
            Ok(Some(_)) => Outcome::Removed,
            Ok(None) => Outcome::OnlyTheRecord,
            Err(IntentRefusal::Mismatch { .. }) => Outcome::Mismatch,
            Err(IntentRefusal::BindingUnreadable(_)) => Outcome::Unreadable,
            Err(other) => panic!("{name}: {other:?}"),
        };
        assert_eq!(seen, expected, "{name}: {result:?}");
        match expected {
            Outcome::Removed => assert!(!run.0.exists(), "{name}"),
            Outcome::OnlyTheRecord => {
                assert_eq!(run.read_intent().unwrap(), None, "{name}");
                assert_eq!(
                    std::fs::read(run.0.join("binding.json")).ok(),
                    before,
                    "{name}: the binding is as it was"
                );
            }
            Outcome::Mismatch | Outcome::Unreadable => {
                assert_eq!(
                    run.read_intent().unwrap(),
                    Some(unsent_intent(tree())),
                    "{name}: the record stays"
                );
                assert_eq!(
                    std::fs::read(run.0.join("binding.json")).ok(),
                    before,
                    "{name}: the binding is as it was"
                );
            }
        }
    }
}

// Given: the record of an unsent boundary beside a run's session record that is, in turn: the
//        reclaimed session's; another session's of the same boundary (it took over and only the
//        stale record was left); one of another boundary, another checkpoint, no boundary,
//        another run; none; and one that cannot be read
// When: the run is asked whether it holds a boundary that was not sent its first request
// Then: the reclaimed session's record holds it; the stale record of a boundary another session
//       took over holds none, and nothing is removed or changed; every other case is refused
//       with its own typed reason, and nothing is changed either
#[test]
fn a_stale_record_is_not_a_boundary_the_run_holds() {
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Outcome {
        Held,
        None,
        Mismatch,
        Unreadable,
    }
    let mut other_run = named("old-session", "boundary-1", "checkpoint-1");
    other_run.run_id = "run-2".into();
    let mut no_boundary = named("old-session", "boundary-1", "checkpoint-1");
    no_boundary.transition = None;
    let cases: [(&str, Option<Binding>, Outcome); 8] = [
        (
            "the reclaimed session's",
            Some(named("old-session", "boundary-1", "checkpoint-1")),
            Outcome::Held,
        ),
        (
            "another session of the same boundary",
            Some(named("new-session", "boundary-1", "checkpoint-1")),
            Outcome::None,
        ),
        (
            "another boundary",
            Some(named("old-session", "boundary-9", "checkpoint-1")),
            Outcome::Mismatch,
        ),
        (
            "another checkpoint",
            Some(named("old-session", "boundary-1", "checkpoint-9")),
            Outcome::Mismatch,
        ),
        ("no boundary", Some(no_boundary), Outcome::Mismatch),
        ("another run", Some(other_run), Outcome::Mismatch),
        ("none", None, Outcome::Mismatch),
        ("unreadable", None, Outcome::Unreadable),
    ];
    for (name, record, expected) in cases {
        let (_temp, run) = dir();
        run.write_intent(&unsent_intent(tree())).unwrap();
        if let Some(record) = &record {
            run.write(record).unwrap();
        }
        if name == "unreadable" {
            std::fs::write(run.0.join("binding.json"), b"{not json").unwrap();
        }
        let before = std::fs::read(run.0.join("binding.json")).ok();
        let result = pending_unsent(&run);
        let seen = match &result {
            Ok(Some(held)) => {
                assert_eq!(held, &unsent_intent(tree()), "{name}");
                Outcome::Held
            }
            Ok(None) => Outcome::None,
            Err(IntentRefusal::Mismatch { .. }) => Outcome::Mismatch,
            Err(IntentRefusal::BindingUnreadable(_)) => Outcome::Unreadable,
            Err(other) => panic!("{name}: {other:?}"),
        };
        assert_eq!(seen, expected, "{name}: {result:?}");
        assert_eq!(
            run.read_intent().unwrap(),
            Some(unsent_intent(tree())),
            "{name}: the record is as it was"
        );
        assert_eq!(
            std::fs::read(run.0.join("binding.json")).ok(),
            before,
            "{name}: the binding is as it was"
        );
    }
    let (_temp, run) = dir();
    assert_eq!(
        pending_unsent(&run).unwrap(),
        None,
        "no record, no boundary"
    );
    run.write_intent(&intent(false, tree())).unwrap();
    assert_eq!(
        pending_unsent(&run).unwrap(),
        None,
        "a held boundary of a stopped session is not an unsent one"
    );
}

// Given: a record of format 1 as the previous build wrote it (it has no `unsent`), a record of
//        the current format, and a neighbour run's directory
// When: each is read
// Then: the old one is refused as another format, not as a broken one, naming both formats; the
//       neighbour's current record reads
#[test]
fn a_record_of_the_previous_format_is_another_format_not_a_broken_one() {
    let (_a, old) = dir();
    let mut value = serde_json::to_value(intent(true, tree())).unwrap();
    value["format"] = serde_json::json!(1);
    value.as_object_mut().unwrap().remove("unsent");
    std::fs::write(old.0.join(INTENT_FILE), serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(matches!(
        old.read_intent(),
        Err(IntentRefusal::OtherFormat {
            found: 1,
            expected: INTENT_FORMAT,
            ..
        })
    ));
    let (_b, neighbour) = dir();
    neighbour.write_intent(&intent(false, tree())).unwrap();
    assert_eq!(
        neighbour.read_intent().unwrap(),
        Some(intent(false, tree()))
    );
}

fn awaiting(sent: bool) -> Awaiting {
    let (before, after) = conversations();
    Awaiting {
        key: key_over(&before, &after),
        tree: tree(),
        sent,
    }
}

fn awaiting_binding(session: &str, awaiting: Option<Awaiting>) -> Binding {
    let mut record = named(session, "boundary-1", "checkpoint-1");
    record.awaiting = awaiting;
    record
}

fn committed_intent(old_pending: &[String], resumable: bool, unsent: bool) -> Intent {
    let (before, after) = conversations();
    Intent::new(
        "run-1",
        "boundary-1",
        key_over(&before, &after),
        Some(("old-session", old_pending, resumable)),
        tree(),
        unsent,
    )
}

// Given: the record of a boundary whose old session was stopped (with a call waiting, or
//        resumable after a completed turn) and a request whose conversation starts from the
//        boundary's projection, i.e. after the host committed the checkpoint
// When: the request is settled, once for the agreeing facts and once for each single difference
// Then: only the agreeing facts complete the boundary as committed, and the expected results are
//       written out from the fixture: a changed projection, another session, other pending
//       calls and an unsent record are not committed; a running tree refuses; the record is
//       never removed by the settling
#[test]
fn a_committed_boundary_is_completed_only_when_every_fact_agrees() {
    let gone = Table::default();
    let (_, after) = conversations();
    let changed = vec![text(Role::User, "checkpoint and another input")];
    let waiting_record = binding("old-session", &["call-1"]);
    let completed_record = binding("old-session", &[]);
    let other_session = binding("another-session", &["call-1"]);
    let other_pending = binding("old-session", &["call-2"]);
    let running = Table::default().running(INNER.pid, INNER.start);
    let waiting = ["call-1".to_owned()];
    #[derive(Debug, PartialEq)]
    enum Out {
        Committed,
        Held,
        Dropped,
        Refused,
    }
    type Case<'a> = (&'a str, Intent, &'a [Message], &'a Binding, &'a Table, Out);
    let cases: Vec<Case<'_>> = vec![
        (
            "a killed session with a call waiting",
            committed_intent(&waiting, false, false),
            &after,
            &waiting_record,
            &gone,
            Out::Committed,
        ),
        (
            "a completed session that could have been resumed",
            committed_intent(&[], true, false),
            &after,
            &completed_record,
            &gone,
            Out::Committed,
        ),
        (
            "changed projection, killed",
            committed_intent(&waiting, false, false),
            &changed,
            &waiting_record,
            &gone,
            Out::Held,
        ),
        (
            "changed projection, completed",
            committed_intent(&[], true, false),
            &changed,
            &completed_record,
            &gone,
            Out::Dropped,
        ),
        (
            "another session",
            committed_intent(&waiting, false, false),
            &after,
            &other_session,
            &gone,
            Out::Held,
        ),
        (
            "other pending calls",
            committed_intent(&waiting, false, false),
            &after,
            &other_pending,
            &gone,
            Out::Held,
        ),
        (
            "a boundary reclaimed unsent",
            committed_intent(&[], false, true),
            &after,
            &completed_record,
            &gone,
            Out::Held,
        ),
        (
            "tree running",
            committed_intent(&waiting, false, false),
            &after,
            &waiting_record,
            &running,
            Out::Refused,
        ),
    ];
    for (name, stored, conversation, record, table, expected) in cases {
        let (_temp, run) = dir();
        run.write_intent(&stored).unwrap();
        let settled = settle(
            &run,
            Some(record),
            table,
            &Purpose::Request {
                after: &refs(conversation),
            },
        );
        let seen = match &settled {
            Ok(Settled::Committed(intent)) => {
                assert_eq!(**intent, stored, "{name}: the record itself");
                Out::Committed
            }
            Ok(Settled::Dropped) => Out::Dropped,
            Ok(Settled::Held(_) | Settled::Clear) => Out::Held,
            Err(IntentRefusal::Held { .. } | IntentRefusal::Mismatch { .. }) => Out::Held,
            Err(IntentRefusal::TreeStillRunning(_)) => Out::Refused,
            Err(other) => panic!("{name}: {other:?}"),
        };
        assert_eq!(seen, expected, "{name}");
        let left = run.read_intent().unwrap();
        if matches!(expected, Out::Dropped) {
            assert_eq!(left, None, "{name}: a record not committed is dropped");
        } else {
            assert_eq!(left, Some(stored), "{name}: the record stays");
        }
    }
}

// Given: a run's session record that names a session awaiting the boundary's first request,
//        and, in turn, one difference at a time: no record, another session, another awaited
//        boundary, an awaited tree that differs, a send already started, a record that awaits
//        nothing, and a directory in the way of the write
// When: the start of B's send is recorded
// Then: only the agreeing record is rewritten, with the same fields and the send marked as
//       started (the expectation built from the fixture, whole); every other case is refused
//       with its own typed reason and the record on disk is exactly what it was
#[test]
fn the_start_of_b_is_recorded_before_anything_is_sent_and_only_over_the_agreeing_record() {
    let expected_record = |sent: bool| awaiting_binding("session-b", Some(awaiting(sent)));
    let (_temp, run) = dir();
    run.write(&expected_record(false)).unwrap();
    begin_first_request(&run, "session-b", &awaiting(false)).unwrap();
    assert_eq!(run.read().unwrap(), Some(expected_record(true)));
    assert!(
        !run.0.join("binding.json.tmp").exists(),
        "no temporary file is left"
    );

    let mut other_tree = awaiting(false);
    other_tree.tree.members.push(Proc { pid: 999, start: 9 });
    let mut other_key = awaiting(false);
    other_key.key = {
        let (before, _) = conversations();
        key_over(&before, &[text(Role::User, "another projection")])
    };
    enum Disk {
        None,
        Record(Binding),
        Blocked(Binding),
    }
    type Case = (&'static str, Disk, &'static str, Awaiting);
    let cases: Vec<Case> = vec![
        ("no record", Disk::None, "session-b", awaiting(false)),
        (
            "another session",
            Disk::Record(expected_record(false)),
            "session-c",
            awaiting(false),
        ),
        (
            "another boundary",
            Disk::Record(expected_record(false)),
            "session-b",
            other_key,
        ),
        (
            "another tree",
            Disk::Record(expected_record(false)),
            "session-b",
            other_tree,
        ),
        (
            "already started",
            Disk::Record(expected_record(true)),
            "session-b",
            awaiting(false),
        ),
        (
            "awaits nothing",
            Disk::Record(awaiting_binding("session-b", None)),
            "session-b",
            awaiting(false),
        ),
        (
            "a directory in the way",
            Disk::Blocked(expected_record(false)),
            "session-b",
            awaiting(false),
        ),
    ];
    for (name, disk, session, wanted) in cases {
        let (_temp, run) = dir();
        let before = match &disk {
            Disk::None => None,
            Disk::Record(record) | Disk::Blocked(record) => {
                run.write(record).unwrap();
                Some(record.clone())
            }
        };
        if matches!(disk, Disk::Blocked(_)) {
            std::fs::create_dir(run.0.join("binding.json.tmp")).unwrap();
        }
        let result = begin_first_request(&run, session, &wanted);
        match name {
            "a directory in the way" => {
                assert!(matches!(result, Err(IntentRefusal::NotSaved(_))), "{name}");
            }
            _ => assert!(
                matches!(result, Err(IntentRefusal::Mismatch { .. })),
                "{name}"
            ),
        }
        assert_eq!(
            run.read().unwrap(),
            before,
            "{name}: the record is as it was"
        );
    }
}

// Given: a session that awaited the boundary's first request and was found again after a restart
// When: it is decided whether a new session may be started for the same boundary
// Then: only a tree seen gone and a conversation that starts from the recorded projection allow
//       it; a running or unobservable tree, an unrecorded tree and another projection are each
//       refused with their own typed reason
#[test]
fn an_awaiting_session_is_started_again_only_over_a_tree_seen_gone_for_the_same_projection() {
    let gone = Table::default();
    let (_, after) = conversations();
    let changed = vec![text(Role::User, "checkpoint and another input")];
    let running = Table::default().running(INIT.pid, INIT.start);
    let blind = Table {
        unlistable: Some("no /proc".into()),
        ..Table::default()
    };
    assert_eq!(
        restart_awaiting(&awaiting(false), &gone, &refs(&after)),
        Ok(())
    );
    assert_eq!(
        restart_awaiting(&awaiting(false), &running, &refs(&after)),
        Err(IntentRefusal::TreeStillRunning(vec![INIT]))
    );
    assert!(matches!(
        restart_awaiting(&awaiting(false), &blind, &refs(&after)),
        Err(IntentRefusal::TreeUnobservable(_))
    ));
    let mut unrecorded = awaiting(false);
    unrecorded.tree = TreeRecord::of(None);
    assert_eq!(
        restart_awaiting(&unrecorded, &gone, &refs(&after)),
        Err(IntentRefusal::TreeUnrecorded)
    );
    assert!(matches!(
        restart_awaiting(&awaiting(false), &gone, &refs(&changed)),
        Err(IntentRefusal::Mismatch { .. })
    ));
}

// Given: a run whose session record names a session that awaits the boundary's first request
//        (not started, and started), and a run directory
// When: the run's next request goes to a destination that is not the SDK backend
// Then: with the tree seen gone and B not started, the directory is removed and the record of
//       the boundary is returned (built from the fixture); while the tree runs or cannot be
//       observed nothing is removed; with B started the run is refused as an unknown outcome
//       and nothing is removed
#[test]
fn closing_a_session_that_awaits_its_first_request_never_closes_over_a_started_send() {
    let blind = Table {
        unlistable: Some("no /proc".into()),
        ..Table::default()
    };
    let running = Table::default().running(INIT.pid, INIT.start);
    for (name, table) in [("running", &running), ("unobservable", &blind)] {
        let (_temp, run) = dir();
        let record = awaiting_binding("session-b", Some(awaiting(false)));
        run.write(&record).unwrap();
        assert!(close_unsent(&run, table).is_err(), "{name}");
        assert_eq!(run.read().unwrap(), Some(record), "{name}: nothing removed");
    }
    let (_temp, run) = dir();
    let record = awaiting_binding("session-b", Some(awaiting(true)));
    run.write(&record).unwrap();
    assert_eq!(
        close_unsent(&run, &Table::default()),
        Err(IntentRefusal::FirstRequestUnknown {
            boundary_id: "boundary-1".into(),
            checkpoint: "checkpoint-1".into(),
        })
    );
    assert_eq!(run.read().unwrap(), Some(record), "a started send is kept");

    let (_temp, run) = dir();
    run.write(&awaiting_binding("session-b", Some(awaiting(false))))
        .unwrap();
    let (before, after) = conversations();
    let expected = Intent::new(
        "run-1",
        "boundary-1",
        key_over(&before, &after),
        Some(("session-b", &[], false)),
        tree(),
        true,
    );
    assert_eq!(
        close_unsent(&run, &Table::default()).unwrap(),
        Some(expected)
    );
    assert!(!run.0.exists(), "the run's directory is gone");
}

fn stopped_refusal(run: &RunDir) -> Option<&'static str> {
    stopped(run)
        .expect("the records are readable")
        .expect("a stopped boundary")
        .refusal
}

// Given: a run directory and the record of a boundary that stopped the run's session
// When: the boundary is looked for, over each state of the run's session record and of the record
// Then: only a record of a boundary nobody completed is reported: none, an unsent, a resumable
//       and a taken-over one are not; one over the session and calls it stopped is reported with
//       no refusal, one over no record, another session or other pending calls with the reason it
//       cannot be completed, and unreadable ones are errors; no file changes
#[test]
fn a_stopped_boundary_is_reported_until_a_session_took_the_run_over() {
    let (_temp, run) = dir();
    assert!(stopped(&run).unwrap().is_none(), "no record");

    let mut unsent = intent(false, tree());
    unsent.unsent = true;
    run.write_intent(&unsent).unwrap();
    assert!(stopped(&run).unwrap().is_none(), "unsent");
    run.write_intent(&intent(true, tree())).unwrap();
    assert!(stopped(&run).unwrap().is_none(), "resumable");

    run.write_intent(&intent(false, tree())).unwrap();
    assert_eq!(
        stopped_refusal(&run),
        Some("the run's session record is gone"),
        "no session record"
    );
    run.write(&binding("old-session", &["call-1"])).unwrap();
    assert_eq!(stopped_refusal(&run), None, "the session it stopped");
    run.write(&binding("another-session", &["call-1"])).unwrap();
    assert_eq!(
        stopped_refusal(&run),
        Some("the run's session record is not the one the boundary stopped")
    );
    run.write(&binding("old-session", &["call-2"])).unwrap();
    assert_eq!(
        stopped_refusal(&run),
        Some("the run's session record is not the one the boundary stopped"),
        "other calls waited"
    );
    run.write(&named("new-session", "boundary-1", "checkpoint-1"))
        .unwrap();
    assert!(
        stopped(&run).unwrap().is_none(),
        "a session took the run over"
    );

    run.write(&binding("old-session", &["call-1"])).unwrap();
    let files = |run: &RunDir| {
        (
            std::fs::read(run.0.join("intent.json")).unwrap(),
            std::fs::read(run.0.join("binding.json")).unwrap(),
        )
    };
    let before = files(&run);
    let _ = stopped(&run).unwrap();
    assert_eq!(files(&run), before, "nothing was written");

    std::fs::write(run.0.join("binding.json"), b"not a record").unwrap();
    assert!(matches!(
        stopped(&run),
        Err(IntentRefusal::BindingUnreadable(_))
    ));
    std::fs::write(run.0.join("intent.json"), b"not a record").unwrap();
    assert!(stopped(&run).is_err(), "an unreadable boundary record");
}

// Given: the identity a stopped session was started under
// When: a restage is asked under the same identity, a build's other version, and then under each
//       single difference
// Then: the same identity and another version differ in nothing; every other difference is
//       named alone
#[test]
fn a_stopped_boundary_is_restaged_only_under_the_run_and_settings_its_session_was_started_with() {
    let record = binding("old-session", &["call-1"]);
    let held = intent(false, tree());
    let same = || StoppedIdentity {
        run_id: "run-1",
        profile: "sdk",
        account: "acct",
        model: "m",
        system_digest: "sys",
        catalog_digest: "cat",
        max_output_tokens: None,
        effort: None,
    };
    assert!(identity_differences(&record, &held, &same()).is_empty());
    let mut other_build = record.clone();
    other_build.versions.sdk = "another sdk".into();
    assert!(identity_differences(&other_build, &held, &same()).is_empty());

    let cases: Vec<(StoppedIdentity<'_>, &str)> = vec![
        (
            StoppedIdentity {
                run_id: "run-2",
                ..same()
            },
            "the run of the boundary record",
        ),
        (
            StoppedIdentity {
                profile: "other",
                ..same()
            },
            "profile",
        ),
        (
            StoppedIdentity {
                account: "other",
                ..same()
            },
            "account",
        ),
        (
            StoppedIdentity {
                model: "other",
                ..same()
            },
            "model",
        ),
        (
            StoppedIdentity {
                system_digest: "other",
                ..same()
            },
            "instructions",
        ),
        (
            StoppedIdentity {
                catalog_digest: "other",
                ..same()
            },
            "tool catalog",
        ),
        (
            StoppedIdentity {
                max_output_tokens: Some(1),
                ..same()
            },
            "output limit",
        ),
        (
            StoppedIdentity {
                effort: Some("high"),
                ..same()
            },
            "reasoning effort",
        ),
    ];
    for (now, what) in cases {
        let mut found = identity_differences(&record, &held, &now);
        if what == "the run of the boundary record" {
            assert_eq!(found.len(), 2, "{found:?}: the run of both records");
            found.truncate(1);
        }
        assert_eq!(found, [what], "{what}");
    }
    let mut another_run = record.clone();
    another_run.run_id = "run-2".into();
    assert_eq!(
        identity_differences(&another_run, &held, &same()),
        ["the run of the session record"]
    );
}

// Given: the launcher's group judged from a table that scripts it (as on macOS, whatever the
//        host kernel holds under the synthetic PID)
// When: the leader runs, is another process now, is absent, or is refused (EPERM)
// Then: only the table is read: running is refused as such, the rest is gone, and a refused
//       leader stays "cannot be observed", never "gone"
#[test]
fn the_launchers_group_is_judged_from_the_given_source_only() {
    let running = Table::default().running(ROOT.pid, ROOT.start);
    assert_eq!(
        confirm_group_gone(running.group_source(), ROOT),
        Err(IntentRefusal::TreeStillRunning(vec![ROOT]))
    );
    let reused = Table::default().running(ROOT.pid, ROOT.start + 1000);
    for table in [Table::default(), reused] {
        assert_eq!(confirm_group_gone(table.group_source(), ROOT), Ok(()));
    }
    let refused = Table {
        foreign: vec![ROOT.pid],
        ..Table::default()
    };
    assert!(
        matches!(
            confirm_group_gone(refused.group_source(), ROOT),
            Err(IntentRefusal::TreeUnobservable(why)) if why.contains("Operation not permitted")
        ),
        "{:?}",
        confirm_group_gone(refused.group_source(), ROOT)
    );
}

// Given: a source that does not name its own groups (the host's table)
// When: the launcher's group is judged from it away from macOS, where the kernel cannot be read
// Then: it is the kernel that was asked: "cannot be observed", not "gone"
#[cfg(not(target_os = "macos"))]
#[test]
fn a_source_without_its_own_groups_is_judged_by_the_kernel() {
    assert!(matches!(
        confirm_group_gone(
            crate::provider::claude_agent_sdk::session::LinuxProc.group_source(),
            ROOT
        ),
        Err(IntentRefusal::TreeUnobservable(_))
    ));
}

// Given: on macOS, a record whose root is a running process group's leader, with no init
// When: its tree is confirmed gone while the leader runs, and again once it was killed and reaped
// Then: the running group is refused as still running, and the ended one is confirmed gone
#[cfg(target_os = "macos")]
#[test]
fn a_macos_record_is_judged_by_its_launchers_group() {
    use crate::provider::claude_agent_sdk::session::{DarwinProc, TreeWatch};
    use std::os::unix::process::CommandExt as _;
    let mut leader = std::process::Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let root = TreeWatch::identify(&DarwinProc, leader.id()).unwrap();
    let record = TreeRecord::of(Some((root, None, vec![root])));

    let running = confirm_gone(&DarwinProc, &record);
    leader.kill().unwrap();
    leader.wait().unwrap();
    let ended = confirm_gone(&DarwinProc, &record);

    assert_eq!(
        running,
        Err(IntentRefusal::TreeStillRunning(
            record.root.into_iter().collect()
        ))
    );
    assert_eq!(ended, Ok(()));
}

// ---------------------------------------------------------------------------------------------
// The mark of a finished run's continuation
// ---------------------------------------------------------------------------------------------

fn accepted() -> AcceptedInput {
    AcceptedInput {
        prompt_id: "prompt-1".into(),
        position: 3,
        text_digest: AcceptedInput::digest_of("continue please"),
    }
}

fn pending_mark() -> FinishedMark {
    FinishedMark {
        stage: FinishedStage::Pending,
        input: accepted(),
        refusal: Some(7),
        unknown: true,
        completed: Some(2),
        redo_of: None,
    }
}

fn pending_record() -> Intent {
    Intent::finished_pending(TEST_RUN, pending_mark())
}

fn staged_record() -> Intent {
    let (before, after) = conversations();
    pending_record()
        .finished_staged("boundary-1", key_over(&before, &after))
        .unwrap()
}

/// The session record of the session that took the run over at the staged boundary.
fn finished_takeover() -> Binding {
    let mut record = named("new-session", "boundary-1", "checkpoint-1");
    let (before, after) = conversations();
    record.awaiting = Some(Awaiting {
        key: key_over(&before, &after),
        tree: tree(),
        sent: false,
    });
    record
}

fn refused_with(stage: FinishedStage) -> impl Fn(&IntentRefusal) -> bool {
    move |refusal| matches!(refusal, IntentRefusal::FinishedUnsettled { stage: found, .. } if *found == stage)
}

// Given: the pending and the staged mark of a finished run, and a record of any other boundary
// When: they are read by the general reader and by the raw one
// Then: the general reader refuses a mark before any other check, in the stage's own words, and
//       reads every other record as before; the raw reader gives the mark back, and checks a
//       record with no mark exactly as before (an empty key is still incomplete)
#[test]
fn a_mark_refuses_every_general_reader_and_is_given_back_only_to_the_raw_one() {
    for (name, record, stage) in [
        ("pending", pending_record(), FinishedStage::Pending),
        ("staged", staged_record(), FinishedStage::Staged),
    ] {
        let (_temp, run) = dir();
        run.write_intent(&record).unwrap();
        assert!(
            refused_with(stage)(&run.read_intent().unwrap_err()),
            "{name}: {:?}",
            run.read_intent()
        );
        assert_eq!(run.read_intent_raw().unwrap(), Some(record), "{name}");
    }
    let (_temp, run) = dir();
    run.write_intent(&intent(false, tree())).unwrap();
    assert_eq!(run.read_intent().unwrap(), Some(intent(false, tree())));
    assert_eq!(run.read_intent_raw().unwrap(), Some(intent(false, tree())));
    let mut empty_key = intent(false, tree());
    empty_key.key.checkpoint.clear();
    run.write_intent(&empty_key).unwrap();
    assert!(matches!(
        run.read_intent_raw(),
        Err(IntentRefusal::Incomplete { .. })
    ));
}

// Given: marks that do not have the shape they are written in: a pending one that keeps a staged
//        key, a boundary, an old session, an old call, a resumable or unsent flag or a tree, and a
//        staged one with no boundary or checkpoint, or with an old session or a tree
// When: each is read raw
// Then: each is refused as incomplete (a mark is never given back in another shape), and the
//       general reader still names the mark
#[test]
fn a_mark_in_any_shape_but_its_own_is_incomplete() {
    let staged = |change: &dyn Fn(&mut Intent)| {
        let mut record = staged_record();
        change(&mut record);
        record
    };
    let pending = |change: &dyn Fn(&mut Intent)| {
        let mut record = pending_record();
        change(&mut record);
        record
    };
    let (before, after) = conversations();
    let cases = [
        (
            "pending with a key",
            pending(&|record| record.key = key_over(&before, &after)),
        ),
        (
            "pending with a boundary",
            pending(&|record| record.boundary_id = "boundary-1".into()),
        ),
        (
            "pending with an old session",
            pending(&|record| record.old_session = Some("old".into())),
        ),
        (
            "pending with an old call",
            pending(&|record| record.old_pending = vec!["call-1".into()]),
        ),
        (
            "pending resumable",
            pending(&|record| record.resumable = true),
        ),
        ("pending unsent", pending(&|record| record.unsent = true)),
        (
            "pending with a tree",
            pending(&|record| record.tree = tree()),
        ),
        (
            "staged with no boundary",
            staged(&|record| record.boundary_id.clear()),
        ),
        (
            "staged with no checkpoint",
            staged(&|record| record.key.checkpoint.clear()),
        ),
        (
            "staged with an old session",
            staged(&|record| record.old_session = Some("old".into())),
        ),
        ("staged with a tree", staged(&|record| record.tree = tree())),
        ("staged unsent", staged(&|record| record.unsent = true)),
    ];
    for (name, record) in cases {
        let (_temp, run) = dir();
        run.write_intent(&record).unwrap();
        assert!(
            matches!(run.read_intent_raw(), Err(IntentRefusal::Incomplete { .. })),
            "{name}: {:?}",
            run.read_intent_raw()
        );
        assert!(
            matches!(
                run.read_intent(),
                Err(IntentRefusal::FinishedUnsettled { .. })
            ),
            "{name}"
        );
    }
}

// Given: a record written by this build with no mark, and one with a mark
// When: they are serialized
// Then: the first has no `finished` key at all (it is byte for byte the old format), and an old
//       reader's view of the second (no `finished` field known) is a boundary with an empty key
#[test]
fn a_record_with_no_mark_is_the_old_format_byte_for_byte() {
    let plain = serde_json::to_value(intent(false, tree())).unwrap();
    assert!(plain.get("finished").is_none());
    let marked = serde_json::to_value(pending_record()).unwrap();
    assert_eq!(marked["finished"]["stage"], "pending");
    assert_eq!(marked["key"]["checkpoint"], "");
    assert_eq!(marked["key"]["cut"], 0);
    // The mark holds no text of the input.
    assert!(!marked.to_string().contains("continue please"));
}

// Given: a staged mark and the run's session record in each state: the session that took the
//        run over (all facts agree), and one that differs in the run, the boundary, the
//        checkpoint, the awaited key, or that is gone; and a pending mark with the right record
// When: the request settles the record, for the run asked about and for another run
// Then: only the agreeing record of the run asked about completes it (the mark is removed and
//       the launch is judged as before); every other case refuses and leaves the mark, and a
//       pending mark never settles
#[test]
fn a_staged_mark_is_settled_only_by_the_session_that_took_the_run_over() {
    let agree = finished_takeover();
    let other_run = {
        let mut record = finished_takeover();
        record.run_id = "run-2".into();
        record
    };
    let other_boundary = named("new-session", "boundary-9", "checkpoint-1");
    let other_checkpoint = named("new-session", "boundary-1", "checkpoint-9");
    let other_key = {
        let mut record = finished_takeover();
        record.awaiting.as_mut().unwrap().key.after_digest = "other".into();
        record
    };
    let no_awaiting = {
        let mut record = finished_takeover();
        record.awaiting = None;
        record
    };
    let cases = [
        ("agree", Some(&agree), TEST_RUN, true),
        ("another run's record", Some(&other_run), TEST_RUN, false),
        ("another boundary", Some(&other_boundary), TEST_RUN, false),
        (
            "another checkpoint",
            Some(&other_checkpoint),
            TEST_RUN,
            false,
        ),
        ("another awaited key", Some(&other_key), TEST_RUN, false),
        ("awaiting nothing", Some(&no_awaiting), TEST_RUN, false),
        ("no record", None, TEST_RUN, false),
        ("asked as another run", Some(&agree), "run-2", false),
    ];
    for (name, binding, asked, settles) in cases {
        let (_temp, run) = dir();
        run.write_intent(&staged_record()).unwrap();
        let result = super::settle(
            &run,
            asked,
            binding,
            &Table::default(),
            &Purpose::Request { after: &[] },
        );
        if settles {
            assert!(matches!(result, Ok(Settled::Clear)), "{name}: {result:?}");
            assert_eq!(run.read_intent_raw().unwrap(), None, "{name}: removed");
        } else {
            assert!(
                refused_with(FinishedStage::Staged)(result.as_ref().unwrap_err()),
                "{name}: {result:?}"
            );
            assert_eq!(
                run.read_intent_raw().unwrap(),
                Some(staged_record()),
                "{name}: the mark stays"
            );
        }
    }
    let (_temp, run) = dir();
    run.write_intent(&pending_record()).unwrap();
    let result = super::settle(
        &run,
        TEST_RUN,
        Some(&agree),
        &Table::default(),
        &Purpose::Request { after: &[] },
    );
    assert!(refused_with(FinishedStage::Pending)(&result.unwrap_err()));
    assert_eq!(run.read_intent_raw().unwrap(), Some(pending_record()));
}

// Given: a mark of each stage and the run's session record in each state
// When: `stopped` and `pending_unsent` look at it, for the run and for another run
// Then: they only read: the files are byte for byte what they were. A mark that nothing took
//       over is a refusal, in its stage's words; the takeover of the staged boundary by the
//       session record of the run asked about is "no unfinished boundary" (and removes nothing)
#[test]
fn the_readers_that_only_look_never_remove_a_mark() {
    let agree = finished_takeover();
    for (name, record, binding, asked, expected) in [
        (
            "pending",
            pending_record(),
            None,
            TEST_RUN,
            Some(FinishedStage::Pending),
        ),
        (
            "pending, with a record",
            pending_record(),
            Some(&agree),
            TEST_RUN,
            Some(FinishedStage::Pending),
        ),
        (
            "staged",
            staged_record(),
            None,
            TEST_RUN,
            Some(FinishedStage::Staged),
        ),
        (
            "staged and taken over",
            staged_record(),
            Some(&agree),
            TEST_RUN,
            None,
        ),
        (
            "staged and taken over, asked as another run",
            staged_record(),
            Some(&agree),
            "run-2",
            Some(FinishedStage::Staged),
        ),
    ] {
        let (_temp, run) = dir();
        run.write_intent(&record).unwrap();
        if let Some(binding) = binding {
            run.write(binding).unwrap();
        }
        let files = |run: &RunDir| {
            (
                std::fs::read(run.0.join("intent.json")).unwrap(),
                std::fs::read(run.0.join("binding.json")).ok(),
            )
        };
        let before = files(&run);
        for (what, refused) in [
            (
                "stopped",
                super::stopped(&run, asked).map(|found| found.is_some()),
            ),
            (
                "pending_unsent",
                super::pending_unsent(&run, asked).map(|found| found.is_some()),
            ),
        ] {
            match (expected, refused) {
                (Some(stage), Err(refusal)) => {
                    assert!(refused_with(stage)(&refusal), "{name} {what}: {refusal:?}");
                }
                (None, Ok(false)) => {}
                (_, other) => panic!("{name} {what}: {other:?}"),
            }
        }
        assert_eq!(files(&run), before, "{name}: nothing was changed");
    }
}

// Given: the guard of a staged mark, dropped before it was armed, after it was armed, after the
//        candidate took the run over, and the guard of an ordinary resumable record, in each case
// When: it is dropped
// Then: an unarmed one writes the mark back as pending (its input, refusal, proof and flag kept),
//       an armed one leaves the staged mark, an adopted one removes it, and the ordinary guard
//       removes a resumable record exactly as before whether or not it is armed
#[test]
fn a_dropped_guard_of_a_staged_mark_goes_back_to_pending_only_before_it_is_armed() {
    let (_temp, run) = dir();
    run.write_intent(&staged_record()).unwrap();
    drop(IntentGuard::new(run.clone(), staged_record(), true));
    assert_eq!(run.read_intent_raw().unwrap(), Some(pending_record()));

    run.write_intent(&staged_record()).unwrap();
    let mut armed = IntentGuard::new(run.clone(), staged_record(), true);
    armed.arm();
    drop(armed);
    assert_eq!(run.read_intent_raw().unwrap(), Some(staged_record()));

    let mut adopted = IntentGuard::new(run.clone(), staged_record(), true);
    adopted.arm();
    adopted.settle_adopted();
    assert_eq!(run.read_intent_raw().unwrap(), None);

    let mut kept = IntentGuard::new(run.clone(), staged_record(), true);
    run.write_intent(&staged_record()).unwrap();
    kept.arm();
    kept.keep_committed();
    assert_eq!(run.read_intent_raw().unwrap(), Some(staged_record()));

    for armed in [false, true] {
        run.write_intent(&intent(true, tree())).unwrap();
        let mut guard = IntentGuard::new(run.clone(), intent(true, tree()), true);
        if armed {
            guard.arm();
        }
        drop(guard);
        assert_eq!(run.read_intent().unwrap(), None, "armed={armed}");
    }
}

// Given: the guard of a redo's staged mark, which replaced the started mark it redoes
// When: it is dropped before it was armed, and after
// Then: an unarmed one writes the started mark back byte for byte, never a pending one; an armed
//       one leaves the redone mark
#[test]
fn a_dropped_guard_of_a_redo_goes_back_to_the_started_mark_only_before_it_is_armed() {
    let (_temp, run) = dir();
    let started = staged_record();
    let redone = started
        .redo_staged("boundary-2", started.key.clone())
        .unwrap();
    run.write_intent(&started).unwrap();
    let bytes = std::fs::read(run.0.join("intent.json")).unwrap();

    run.write_intent(&redone).unwrap();
    drop(IntentGuard::new(run.clone(), redone.clone(), true).reverting_to(started.clone()));
    assert_eq!(std::fs::read(run.0.join("intent.json")).unwrap(), bytes);

    run.write_intent(&redone).unwrap();
    let mut armed = IntentGuard::new(run.clone(), redone.clone(), true).reverting_to(started);
    armed.arm();
    drop(armed);
    assert_eq!(run.read_intent_raw().unwrap(), Some(redone));
}

// Given: another run's pending mark, a staged mark, a record of an ordinary boundary and none
// When: the stage asks for the pending mark of the run it completes
// Then: only the run's own pending mark is given; every other is refused, the staged one in its
//       own words
#[test]
fn a_stage_completes_only_the_pending_mark_of_its_own_run() {
    let other = Intent::finished_pending("run-2", pending_mark());
    for (name, record, ok) in [
        ("own pending", Some(pending_record()), true),
        ("another run's pending", Some(other), false),
        ("staged", Some(staged_record()), false),
        ("ordinary", Some(intent(false, tree())), false),
        ("none", None, false),
    ] {
        let (_temp, run) = dir();
        if let Some(record) = &record {
            run.write_intent(record).unwrap();
        }
        let result = owned_pending(&run, TEST_RUN);
        assert_eq!(result.is_ok(), ok, "{name}: {result:?}");
        if name == "staged" {
            assert!(refused_with(FinishedStage::Staged)(&result.unwrap_err()));
        }
    }
}

// Given: a run that holds a mark, in either stage, and one that holds none or an ordinary record
// When: a candidate with no boundary of its own asks whether it may go on
// Then: the mark refuses it in its own words; an ordinary record or none does not
#[test]
fn a_candidate_with_no_boundary_is_refused_over_a_mark_only() {
    for (name, record, stage) in [
        (
            "pending",
            Some(pending_record()),
            Some(FinishedStage::Pending),
        ),
        ("staged", Some(staged_record()), Some(FinishedStage::Staged)),
        ("ordinary", Some(intent(false, tree())), None),
        ("none", None, None),
    ] {
        let (_temp, run) = dir();
        if let Some(record) = &record {
            run.write_intent(record).unwrap();
        }
        match (refuse_finished(&run), stage) {
            (Err(refusal), Some(stage)) => assert!(refused_with(stage)(&refusal), "{name}"),
            (Ok(()), None) => {}
            (other, _) => panic!("{name}: {other:?}"),
        }
    }
    let (_temp, run) = dir();
    std::fs::write(run.0.join("intent.json"), b"{not json").unwrap();
    assert!(refuse_finished(&run).is_err(), "an unparsable record");
}
