//! The boundary record: what it keeps, and when a launch of the run may go on. Every look at
//! the process table is scripted, so that "gone", "a reused PID" and "cannot be observed" are
//! told apart without any real process.

use std::collections::BTreeMap;

use super::*;
use crate::{ContentBlock, Message, Role, provider::claude_agent_sdk::session::ProcStat};

#[derive(Default)]
struct Table {
    procs: BTreeMap<u32, ProcStat>,
    /// Every listing of the table fails.
    unlistable: Option<String>,
    /// A look at one of these fails (permission, I/O).
    unreadable: Vec<u32>,
    /// This very process is missing from the listing, as when `/proc` is not the host's.
    own_missing: bool,
    /// Another user's process by a general look (not ours to consider), but refused to a look
    /// at a recorded PID, as `hidepid` does.
    foreign: Vec<u32>,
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
    fn running(mut self, pid: u32, start: u64) -> Self {
        self.procs.insert(pid, proc('S', start));
        self
    }

    fn zombie(mut self, pid: u32, start: u64) -> Self {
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
}

const ROOT: Proc = Proc {
    pid: 400,
    start: 40,
};
const INIT: Proc = Proc {
    pid: 401,
    start: 41,
};
const INNER: Proc = Proc {
    pid: 402,
    start: 42,
};

const INTENT_FORMAT_NEXT: u32 = INTENT_FORMAT + 1;

fn tree() -> TreeRecord {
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
    for tree in [
        TreeRecord::default(),
        TreeRecord {
            init: None,
            ..tree()
        },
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
    ] {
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
    for tree in [
        TreeRecord::default(),
        TreeRecord {
            root: None,
            ..tree()
        },
        TreeRecord {
            init: None,
            ..tree()
        },
    ] {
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
