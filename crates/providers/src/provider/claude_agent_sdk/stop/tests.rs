//! The record of a run's last launch: what is written and when, whose record a check may touch,
//! and when a record is evidence. Every look at the process table is scripted, so that a tree
//! that is gone, one that runs and one that cannot be observed are told apart without a real
//! process. Nothing here waits: the operations are synchronous.

use std::collections::BTreeMap;

use super::*;
use crate::provider::claude_agent_sdk::{
    intent::tests::{INIT, INNER, ROOT, Table, tree},
    session::{ProcId, ProcStat, TreeWatch},
};

/// A launch ID of the form the writer produces (version 4, variant 8).
const L: &str = "0123456789ab4def8123456789abcdef";

struct Rig {
    _temp: tempfile::TempDir,
    dir: RunDir,
    run: String,
}

impl Rig {
    /// A run directory and a run ID of its own: the lock's table is the process's, so two tests
    /// never share an ID.
    fn new(name: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let dir = RunDir(temp.path().join("run"));
        std::fs::create_dir_all(&dir.0).unwrap();
        Self {
            _temp: temp,
            dir,
            run: format!("stop-{name}"),
        }
    }

    fn path(&self) -> PathBuf {
        self.dir.0.join(LAUNCH_FILE)
    }

    fn bytes(&self) -> Option<Vec<u8>> {
        std::fs::read(self.path()).ok()
    }

    fn put(&self, bytes: &[u8]) {
        std::fs::write(self.path(), bytes).unwrap();
    }

    fn put_record(&self, launch: &str, state: State, tree: Option<&TreeRecord>) {
        self.put(&record_bytes(&self.run, launch, state, tree));
    }

    /// Scripts the faults of this run's next writes and removals.
    fn script(&self, faults: Vec<RecordFault>) {
        hooks::script(&self.run, faults);
    }

    /// What `confirm_stopped` would say with no process of the table running.
    fn judged(&self) -> Result<(), StopCause> {
        self.judged_by(&Table::default())
    }

    fn judged_by(&self, table: &Table) -> Result<(), StopCause> {
        judge(&self.dir, &self.run, table)
            .map(|_| ())
            .map_err(|refusal| refusal.cause())
    }

    /// The listing of the directory: nothing but the record may be in it.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn launched(&self, id: &str, pin: Option<TreeRecord>) -> Launched {
        Launched {
            run_id: self.run.clone(),
            dir: self.dir.0.clone(),
            id: id.to_owned(),
            pin,
        }
    }

    fn stored(&self) -> Stored {
        read_stored(&self.bytes().expect("a record")).expect("a record that reads")
    }

    fn open_id(&self) -> Option<String> {
        records()
            .as_ref()
            .and_then(|open| open.get(&self.run))
            .cloned()
    }
}

fn record_bytes(run: &str, launch: &str, state: State, tree: Option<&TreeRecord>) -> Vec<u8> {
    serde_json::to_vec_pretty(&StoredRecord {
        format: FORMAT,
        run_id: run.to_owned(),
        launch: launch.to_owned(),
        state,
        tree: tree.and_then(stored_tree),
    })
    .unwrap()
}

fn proc(pid: u32, start: u64) -> Proc {
    Proc { pid, start }
}

const fn linux_only() -> bool {
    !cfg!(target_os = "macos")
}

// ---------------------------------------------------------------------------------------------
// The shapes
// ---------------------------------------------------------------------------------------------

const TREE_OK: &str = r#"{"root":{"pid":400,"start":40},"init":{"pid":401,"start":41},"members":[{"pid":400,"start":40},{"pid":401,"start":41},{"pid":402,"start":42}]}"#;

fn doc(state: &str, tree: Option<&str>) -> String {
    let tree = tree.map_or_else(String::new, |tree| format!(r#","tree":{tree}"#));
    format!(r#"{{"format":1,"run_id":"run-1","launch":"{L}","state":{state}{tree}}}"#)
}

/// Bytes the writer cannot produce, with whether the typed parse alone takes them: the rows that
/// it takes are the ones only the shape check refuses (a serde derive reads a struct from an
/// array, an optional field from `null` and a unit variant from a one-key map).
fn shape_violations() -> Vec<(&'static str, String, bool)> {
    let ok = |name, json: String| (name, json, true);
    let no = |name, json: String| (name, json, false);
    vec![
        ok(
            "the record is an array",
            format!(r#"[1,"run-1","{L}","recorded",{TREE_OK}]"#),
        ),
        ok(
            "the tree is an array",
            doc(
                r#""recorded""#,
                Some(
                    r#"[{"pid":400,"start":40},{"pid":401,"start":41},[{"pid":400,"start":40},{"pid":401,"start":41},{"pid":402,"start":42}]]"#,
                ),
            ),
        ),
        ok(
            "the root is an array",
            doc(
                r#""recorded""#,
                Some(
                    r#"{"root":[400,40],"init":{"pid":401,"start":41},"members":[{"pid":400,"start":40},{"pid":401,"start":41},{"pid":402,"start":42}]}"#,
                ),
            ),
        ),
        ok(
            "the init is an array",
            doc(
                r#""recorded""#,
                Some(
                    r#"{"root":{"pid":400,"start":40},"init":[401,41],"members":[{"pid":400,"start":40},{"pid":401,"start":41},{"pid":402,"start":42}]}"#,
                ),
            ),
        ),
        ok(
            "a member is an array",
            doc(
                r#""recorded""#,
                Some(
                    r#"{"root":{"pid":400,"start":40},"init":{"pid":401,"start":41},"members":[[400,40],[401,41],[402,42]]}"#,
                ),
            ),
        ),
        no(
            "the members are an object",
            doc(
                r#""recorded""#,
                Some(
                    r#"{"root":{"pid":400,"start":40},"init":{"pid":401,"start":41},"members":{}}"#,
                ),
            ),
        ),
        ok("the tree is null", doc(r#""launching""#, Some("null"))),
        ok(
            "the init is null",
            doc(
                r#""recorded""#,
                Some(
                    r#"{"root":{"pid":400,"start":40},"init":null,"members":[{"pid":400,"start":40}]}"#,
                ),
            ),
        ),
        ok(
            "the state is a one-key map",
            doc(r#"{"recorded":null}"#, Some(TREE_OK)),
        ),
        no("the state is a number", doc("1", Some(TREE_OK))),
        no(
            "the launch is given twice",
            format!(
                r#"{{"format":1,"run_id":"run-1","launch":"{L}","launch":"{L}","state":"launching"}}"#
            ),
        ),
        no(
            "an unknown key on the record",
            format!(
                r#"{{"format":1,"run_id":"run-1","launch":"{L}","state":"launching","extra":1}}"#
            ),
        ),
        no(
            "an unknown key on the tree",
            doc(
                r#""recorded""#,
                Some(
                    r#"{"root":{"pid":400,"start":40},"init":{"pid":401,"start":41},"members":[{"pid":400,"start":40},{"pid":401,"start":41},{"pid":402,"start":42}],"extra":1}"#,
                ),
            ),
        ),
        no(
            "an unknown key on the root",
            doc(
                r#""recorded""#,
                Some(
                    r#"{"root":{"pid":400,"start":40,"extra":1},"init":{"pid":401,"start":41},"members":[{"pid":400,"start":40},{"pid":401,"start":41},{"pid":402,"start":42}]}"#,
                ),
            ),
        ),
        no(
            "an unknown key on a member",
            doc(
                r#""recorded""#,
                Some(
                    r#"{"root":{"pid":400,"start":40},"init":{"pid":401,"start":41},"members":[{"pid":400,"start":40},{"pid":401,"start":41,"extra":1},{"pid":402,"start":42}]}"#,
                ),
            ),
        ),
    ]
}

// Given: raw bytes
// When: they are read
// Then: only what the writer produces reads, each layer of the check refuses what it is for, and
//       the shape check refuses what a serde derive would take
#[test]
fn only_a_record_the_writer_produces_is_read() {
    for (name, json, typed_parse_takes_it) in shape_violations() {
        assert!(read_stored(json.as_bytes()).is_err(), "{name}");
        assert_eq!(
            serde_json::from_str::<StoredRecord>(&json).is_ok(),
            typed_parse_takes_it,
            "{name}: the layer that refuses it"
        );
    }
    let layered = |json: &str| read_stored(json.as_bytes()).unwrap_err();
    assert_eq!(
        layered(&doc(r#"{"recorded":null}"#, Some(TREE_OK))),
        Unreadable::Shape
    );
    assert_eq!(
        layered(&format!(
            r#"{{"format":1,"run_id":"run-1","launch":"{L}","launch":"{L}","state":"launching"}}"#
        )),
        Unreadable::Type
    );
    assert_eq!(layered("not json"), Unreadable::Shape);
    assert_eq!(
        layered(&format!(
            r#"{{"format":2,"run_id":"run-1","launch":"{L}","state":"launching"}}"#
        )),
        Unreadable::Format
    );
    // The genuine bytes of each shape the writer makes.
    let launching = record_bytes("run-1", L, State::Launching, None);
    let stored = read_stored(&launching).unwrap();
    assert_eq!((stored.state, stored.tree), (State::Launching, None));
    let failed = record_bytes("run-1", L, State::CaptureFailed, None);
    assert_eq!(read_stored(&failed).unwrap().state, State::CaptureFailed);
    #[cfg(not(target_os = "macos"))]
    {
        let recorded = record_bytes("run-1", L, State::Recorded, Some(&tree()));
        assert_eq!(read_stored(&recorded).unwrap().tree, Some(tree()));
    }
    #[cfg(target_os = "macos")]
    {
        let macos = TreeRecord {
            root: Some(ROOT),
            init: None,
            members: vec![ROOT],
        };
        let recorded = record_bytes("run-1", L, State::Recorded, Some(&macos));
        assert_eq!(read_stored(&recorded).unwrap().tree, Some(macos));
    }
    // The keys the writer produces, and no others.
    let value: serde_json::Value =
        serde_json::from_slice(&record_bytes("run-1", L, State::Recorded, Some(&tree()))).unwrap();
    let keys = |value: &serde_json::Value| -> Vec<String> {
        let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    assert_eq!(
        keys(&value),
        ["format", "launch", "run_id", "state", "tree"]
    );
    assert_eq!(keys(&value["tree"]), ["init", "members", "root"]);
    assert_eq!(keys(&value["tree"]["root"]), ["pid", "start"]);
}

// Given: launch IDs that no `new_launch_id` produces, and one that is another genuine launch's
// When: a recorded launch with that ID is judged, its processes all gone
// Then: only the genuine IDs give evidence
#[test]
fn a_launch_id_that_the_writer_cannot_have_produced_is_invalid() {
    if !linux_only() {
        return;
    }
    for (name, launch) in [
        ("uppercase hex", "0123456789AB4DEF8123456789ABCDEF"),
        ("31 digits", "0123456789ab4def8123456789abcde"),
        ("33 digits", "0123456789ab4def8123456789abcdef0"),
        ("hyphens", "01234567-89ab-4def-8123-456789abcdef"),
        ("version 1", "0123456789ab1def8123456789abcdef"),
        ("variant c", "0123456789ab4defc123456789abcdef"),
        ("not hex", "0123456789ab4def8123456789abcdeg"),
    ] {
        let rig = Rig::new("launch-id");
        rig.put_record(launch, State::Recorded, Some(&tree()));
        assert_eq!(rig.judged(), Err(StopCause::RecordInvalid), "{name}");
    }
    let rig = Rig::new("launch-id-genuine");
    rig.put_record(&new_launch_id(), State::Recorded, Some(&tree()));
    assert_eq!(rig.judged(), Ok(()), "another genuine launch's record");
}

// ---------------------------------------------------------------------------------------------
// The judgement
// ---------------------------------------------------------------------------------------------

// Given: records and process tables of each kind
// When: the record is judged
// Then: only a recorded tree that is observed gone is evidence, every other row is its own
//       cause, and the judgement changes nothing on the disk
#[test]
fn a_record_is_judged_by_its_tree_alone() {
    if !linux_only() {
        return;
    }
    type Row = (&'static str, Table, Result<(), StopCause>);
    let rows: Vec<Row> = vec![
        ("every process gone", Table::default(), Ok(())),
        (
            "a zombie and a reused PID",
            Table::default().zombie(400, 40).running(401, 99),
            Ok(()),
        ),
        (
            "the root runs",
            Table::default().running(400, 40),
            Err(StopCause::StillRunning),
        ),
        (
            "a member runs",
            Table::default().running(402, 42),
            Err(StopCause::StillRunning),
        ),
        (
            "the table cannot be listed",
            Table {
                unlistable: Some("no /proc".into()),
                ..Table::default()
            },
            Err(StopCause::Unobservable),
        ),
        (
            "this process is not listed",
            Table {
                own_missing: true,
                ..Table::default()
            },
            Err(StopCause::Unobservable),
        ),
        (
            "a recorded PID is refused to a look",
            Table {
                foreign: vec![401],
                ..Table::default()
            },
            Err(StopCause::Unobservable),
        ),
    ];
    for (name, table, expected) in rows {
        let rig = Rig::new("judged");
        rig.put_record(L, State::Recorded, Some(&tree()));
        let before = (rig.names(), rig.bytes());
        assert_eq!(rig.judged_by(&table), expected, "{name}");
        assert_eq!(
            (rig.names(), rig.bytes()),
            before,
            "{name}: nothing changed"
        );
    }
    let rig = Rig::new("judged-states");
    assert_eq!(rig.judged(), Err(StopCause::NotRecorded), "no file");
    rig.put_record(L, State::Launching, None);
    assert_eq!(rig.judged(), Err(StopCause::LaunchUnconfirmed));
    rig.put_record(L, State::CaptureFailed, None);
    assert_eq!(rig.judged(), Err(StopCause::CaptureFailed));
    // A record is invalid when it is another run's, another format, unreadable, no regular file.
    let invalid: Vec<(&str, Vec<u8>)> = vec![
        ("not json", b"not json".to_vec()),
        (
            "another run's",
            record_bytes("another-run", L, State::Launching, None),
        ),
        (
            "an init-less tree on Linux",
            record_bytes(
                &rig.run,
                L,
                State::Recorded,
                Some(&TreeRecord {
                    root: Some(ROOT),
                    init: None,
                    members: vec![ROOT],
                }),
            ),
        ),
        (
            "a tree beside `launching`",
            record_bytes(&rig.run, L, State::Launching, Some(&tree())),
        ),
        (
            "a recorded state with no tree",
            doc("\"recorded\"", None).into_bytes(),
        ),
    ];
    for (name, bytes) in invalid {
        rig.put(&bytes);
        assert_eq!(rig.judged(), Err(StopCause::RecordInvalid), "{name}");
    }
    std::fs::remove_file(rig.path()).unwrap();
    std::fs::create_dir(rig.path()).unwrap();
    assert_eq!(rig.judged(), Err(StopCause::RecordInvalid), "a directory");
    std::fs::remove_dir(rig.path()).unwrap();
    let outside = rig.dir.0.join("outside");
    std::fs::write(&outside, record_bytes(&rig.run, L, State::Launching, None)).unwrap();
    std::os::unix::fs::symlink(&outside, rig.path()).unwrap();
    assert_eq!(rig.judged(), Err(StopCause::RecordInvalid), "a link");
}

// Given: each cause
// When: its diagnostic is made
// Then: the code, the severity, the word and the fixed text, and nothing of the observation
#[test]
fn a_refusal_names_its_cause_in_a_fixed_text() {
    let causes = [
        StopCause::NotRecorded,
        StopCause::RecordInvalid,
        StopCause::LaunchUnconfirmed,
        StopCause::CaptureFailed,
        StopCause::StillRunning,
        StopCause::Unobservable,
    ];
    let words: std::collections::BTreeSet<_> = causes.iter().map(|cause| cause.word()).collect();
    assert_eq!(words.len(), causes.len(), "one word each");
    for cause in causes {
        let refusal = StopRefusal {
            cause,
            log_detail: "pid 4242 at /secret/path: Permission denied".to_owned(),
        };
        let diagnostic = refusal.diagnostic("run-1");
        assert_eq!(diagnostic.code, "ProviderStopUnconfirmed");
        assert_eq!(diagnostic.severity, event_bus::DiagnosticSeverity::Warning);
        assert_eq!(diagnostic.source, "providers.claude_agent_sdk");
        assert_eq!(diagnostic.run_id.as_deref(), Some("run-1"));
        assert_eq!(
            diagnostic.detail,
            format!(
                "cause={}: {} evorch cannot confirm that the old session stopped, so no new session is started for it.",
                cause.word(),
                cause.text()
            )
        );
        for leak in ["4242", "/secret", "Permission"] {
            assert!(!diagnostic.detail.contains(leak), "{leak}");
        }
        assert_eq!(
            refusal.detail_for_log(),
            "pid 4242 at /secret/path: Permission denied"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// The tree rules
// ---------------------------------------------------------------------------------------------

// Given: trees of each kind
// When: both platform rules are applied, on any platform
// Then: what no genuine pin can be is refused, and the boundaries of the PID range pass
#[test]
fn stored_trees_are_checked_by_both_platform_rules() {
    let linux = |root: Proc, init: Option<Proc>, members: &[Proc]| TreeRecord {
        root: Some(root),
        init,
        members: members.to_vec(),
    };
    let genuine = tree();
    assert!(valid(&genuine, false));
    let refused: Vec<(&str, TreeRecord)> = vec![
        ("no root", TreeRecord::default()),
        (
            "the root is PID 1",
            linux(proc(1, 40), Some(INIT), &[proc(1, 40), INIT]),
        ),
        (
            "the root is PID 0",
            linux(proc(0, 40), Some(INIT), &[proc(0, 40), INIT]),
        ),
        (
            "the root starts at 0",
            linux(proc(400, 0), Some(INIT), &[proc(400, 0), INIT]),
        ),
        (
            "the init starts at 0",
            linux(ROOT, Some(proc(401, 0)), &[ROOT, proc(401, 0)]),
        ),
        (
            "a member is PID 1",
            linux(ROOT, Some(INIT), &[proc(1, 5), ROOT, INIT]),
        ),
        (
            "a member starts at 0",
            linux(ROOT, Some(INIT), &[proc(300, 0), ROOT, INIT]),
        ),
        (
            "the PIDs of the review's example",
            linux(
                proc(4_294_967_294, 40),
                Some(proc(4_294_967_295, 41)),
                &[proc(4_294_967_294, 40), proc(4_294_967_295, 41)],
            ),
        ),
        (
            "one past the Linux range",
            linux(
                proc(4_194_304, 40),
                Some(INIT),
                &[INIT, proc(4_194_304, 40)],
            ),
        ),
        ("no init", linux(ROOT, None, &[ROOT])),
        ("the init is the root", linux(ROOT, Some(ROOT), &[ROOT])),
        (
            "the init started before the root",
            linux(proc(400, 50), Some(INIT), &[proc(400, 50), INIT]),
        ),
        (
            "members out of order",
            linux(ROOT, Some(INIT), &[INIT, ROOT]),
        ),
        (
            "a member twice",
            linux(ROOT, Some(INIT), &[ROOT, ROOT, INIT]),
        ),
        (
            "the root is no member",
            linux(ROOT, Some(INIT), &[INIT, INNER]),
        ),
        (
            "the init is no member",
            linux(ROOT, Some(INIT), &[ROOT, INNER]),
        ),
    ];
    for (name, tree) in refused {
        assert!(!valid(&tree, false), "Linux: {name}");
    }
    let edge = linux(
        proc(4_194_303, 40),
        Some(proc(4_194_303 - 1, 41)),
        &[proc(4_194_302, 41), proc(4_194_303, 40)],
    );
    // The init below the root's PID is only a PID order: the rules do not tie the two.
    assert!(valid(&edge, false), "the highest PID of Linux passes");

    let macos = |root: Proc, init: Option<Proc>, members: &[Proc]| TreeRecord {
        root: Some(root),
        init,
        members: members.to_vec(),
    };
    assert!(valid(&macos(ROOT, None, &[ROOT, INNER]), true));
    assert!(valid(
        &macos(proc(99_999, 40), None, &[proc(99_999, 40)]),
        true
    ));
    assert!(
        !valid(&macos(proc(100_000, 40), None, &[proc(100_000, 40)]), true),
        "past XNU's range"
    );
    assert!(
        !valid(&macos(ROOT, Some(INIT), &[ROOT, INIT]), true),
        "macOS has no init"
    );
    assert!(!valid(&macos(proc(400, 0), None, &[proc(400, 0)]), true));
    assert!(
        !valid(&macos(ROOT, None, &[INNER]), true),
        "the root is no member"
    );
}

// Given: records that no genuine pin produces, whatever the platform
// When: they are judged with every process of the table gone
// Then: they are invalid, not evidence
#[test]
fn a_record_no_genuine_pin_produces_is_invalid() {
    let rig = Rig::new("no-genuine-pin");
    let platform_refused: Vec<(&str, TreeRecord)> = vec![
        (
            "the review's example",
            TreeRecord {
                root: Some(proc(4_294_967_294, 40)),
                init: Some(proc(4_294_967_295, 41)),
                members: vec![proc(4_294_967_294, 40), proc(4_294_967_295, 41)],
            },
        ),
        (
            "a root that starts at 0",
            TreeRecord {
                root: Some(proc(400, 0)),
                init: if linux_only() { Some(INIT) } else { None },
                members: if linux_only() {
                    vec![proc(400, 0), INIT]
                } else {
                    vec![proc(400, 0)]
                },
            },
        ),
        (
            "a member that is PID 1",
            TreeRecord {
                root: Some(ROOT),
                init: if linux_only() { Some(INIT) } else { None },
                members: if linux_only() {
                    vec![proc(1, 5), ROOT, INIT]
                } else {
                    vec![proc(1, 5), ROOT]
                },
            },
        ),
        (
            "members out of order",
            TreeRecord {
                root: Some(ROOT),
                init: if linux_only() { Some(INIT) } else { None },
                members: if linux_only() {
                    vec![INIT, ROOT]
                } else {
                    vec![INNER, ROOT]
                },
            },
        ),
    ];
    for (name, tree) in platform_refused {
        assert!(
            !valid(&tree, cfg!(target_os = "macos")),
            "{name}: a premise"
        );
        rig.put_record(L, State::Recorded, Some(&tree));
        assert_eq!(rig.judged(), Err(StopCause::RecordInvalid), "{name}");
    }
    // What only the shape check refuses (a serde derive would read it as a genuine record).
    for (name, json, typed_parse_takes_it) in shape_violations() {
        if !typed_parse_takes_it {
            continue;
        }
        rig.put(json.replace("run-1", &rig.run).as_bytes());
        assert_eq!(rig.judged(), Err(StopCause::RecordInvalid), "{name}");
    }
}

/// A table of the shape the namespace rules need: a root that leads its group, its init (the
/// pid 1 of the namespace below it) and a process inside the namespace.
struct NsTable(BTreeMap<u32, (ProcStat, Vec<u32>)>);

impl NsTable {
    fn genuine() -> Self {
        let stat = |ppid, start| ProcStat {
            state: 'S',
            ppid,
            pgid: 400,
            sid: 400,
            start,
        };
        Self(BTreeMap::from([
            (400, (stat(400, 40), vec![400])),
            (401, (stat(400, 41), vec![401, 1])),
            (402, (stat(401, 42), vec![402, 2])),
        ]))
    }

    fn empty() -> Self {
        Self(BTreeMap::new())
    }
}

impl ProcSource for NsTable {
    fn pids(&self) -> Result<Vec<u32>, String> {
        let mut pids: Vec<u32> = self.0.keys().copied().collect();
        pids.push(std::process::id());
        Ok(pids)
    }

    fn stat(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        Ok(self.0.get(&pid).map(|(stat, _)| *stat))
    }

    fn ns_pids(&self, pid: u32) -> Result<Option<Vec<u32>>, String> {
        Ok(self.0.get(&pid).map(|(_, ns)| ns.clone()))
    }
}

// Given: a tree taken by the real capture from a table of the shape the namespace rules need
// When: it is recorded and the table empties
// Then: the genuine pin passes both platform rules and is evidence once its processes are gone,
//       and not before
#[cfg(not(target_os = "macos"))]
#[test]
fn a_captured_pin_is_valid_and_becomes_evidence_once_gone() {
    let table = NsTable::genuine();
    let root = ProcId {
        pid: 400,
        start: 40,
    };
    let captured = TreeWatch::capture(&table, root).unwrap();
    assert_eq!(
        captured.init(),
        Some(ProcId {
            pid: 401,
            start: 41
        })
    );
    let pin = TreeRecord::of(Some((captured.root(), captured.init(), captured.members())));
    assert_eq!(pin.members, [ROOT, INIT, INNER]);
    assert!(valid(&pin, false), "a pin of Linux");
    let followed = TreeWatch::follow(&table, root).unwrap();
    let pin_followed = TreeRecord::of(Some((followed.root(), followed.init(), followed.members())));
    assert!(valid(&pin_followed, true), "a pin of macOS");
    assert_eq!(
        launch_pin(
            "stop-captured-pin",
            Some((captured.root(), captured.init(), captured.members()))
        ),
        Some(pin.clone()),
        "the writer's snapshot is the pin"
    );

    let rig = Rig::new("captured-pin");
    let ticket = mark(&rig.dir, &rig.run).unwrap();
    assert_eq!(finish(ticket, Some(&pin)), Finished::Written(Done::Durable));
    let wanted =
        |table: &NsTable| judge(&rig.dir, &rig.run, table).map(|evidence| evidence.tree().clone());
    assert_eq!(wanted(&table).unwrap_err().cause(), StopCause::StillRunning);
    assert_eq!(wanted(&NsTable::empty()).unwrap(), pin);
}

// ---------------------------------------------------------------------------------------------
// The writer
// ---------------------------------------------------------------------------------------------

// Given: a run with a record from an earlier launch, and every sequence of faults of the marker
// When: a launch is marked
// Then: the marker is durable, or the file is durably removed, or the launch is refused; a launch
//       that is refused leaves the record as it was or in a state that is never evidence, and no
//       tmp file is left
#[test]
fn the_marker_is_durable_or_cleared_or_the_launch_is_refused() {
    use RecordFault::{DirSync, Io, None as Fine};
    enum Want {
        Marked,
        Cleared,
        /// Refused, the file as it was.
        RefusedSame,
        /// Refused, `launching` of the refused launch (the write went through, nothing removed).
        RefusedLaunching,
        /// Refused, the file removed but not durably.
        RefusedGone,
    }
    let rows = [
        (vec![], Want::Marked),
        (vec![Fine], Want::Marked),
        (vec![Io], Want::Cleared),
        (vec![DirSync], Want::Cleared),
        (vec![Io, Io], Want::RefusedSame),
        (vec![DirSync, Io], Want::RefusedLaunching),
        (vec![Io, DirSync], Want::RefusedGone),
        (vec![DirSync, DirSync], Want::RefusedGone),
    ];
    for (faults, want) in rows {
        let rig = Rig::new("marker");
        let earlier = new_launch_id();
        rig.put_record(&earlier, State::Recorded, Some(&tree()));
        let seed = rig.bytes();
        rig.script(faults.clone());
        let marked = mark(&rig.dir, &rig.run);
        let name = format!("{faults:?}");
        match want {
            Want::Marked => {
                let ticket = marked.unwrap();
                assert_eq!(ticket.expect(), Expect::Marked, "{name}");
                let stored = rig.stored();
                assert_eq!(
                    (stored.state, stored.launch.as_str()),
                    (State::Launching, ticket.id()),
                    "{name}"
                );
                assert_eq!(rig.open_id().as_deref(), Some(ticket.id()), "{name}");
            }
            Want::Cleared => {
                let ticket = marked.unwrap();
                assert_eq!(ticket.expect(), Expect::Cleared, "{name}");
                assert_eq!(rig.bytes(), None, "{name}");
                assert_eq!(rig.judged(), Err(StopCause::NotRecorded), "{name}");
            }
            Want::RefusedSame => {
                assert_eq!(marked.unwrap_err(), RecordRefused, "{name}");
                assert_eq!(rig.bytes(), seed, "{name}: byte for byte");
            }
            Want::RefusedLaunching => {
                assert!(marked.is_err(), "{name}");
                let stored = rig.stored();
                assert_eq!(stored.state, State::Launching, "{name}");
                assert_ne!(stored.launch, earlier, "{name}");
                assert_eq!(rig.judged(), Err(StopCause::LaunchUnconfirmed), "{name}");
            }
            Want::RefusedGone => {
                assert!(marked.is_err(), "{name}");
                assert_eq!(rig.bytes(), None, "{name}");
            }
        }
        assert!(
            rig.names().iter().all(|name| name == LAUNCH_FILE),
            "{name}: no tmp file is left"
        );
        if rig.names().is_empty()
            || matches!(
                want,
                Want::RefusedSame | Want::RefusedLaunching | Want::RefusedGone
            )
        {
            assert_eq!(
                rig.open_id(),
                None,
                "{name}: a refused launch holds nothing"
            );
        }
    }
}

// Given: a marked launch
// When: its final write fails to be durable, or fails
// Then: the record is visible as written, or stays `launching`; never evidence by guess
#[test]
fn a_final_write_is_visible_or_leaves_the_marker() {
    use RecordFault::{DirSync, Io};
    if !linux_only() {
        return;
    }
    let rig = Rig::new("final-write");
    let ticket = mark(&rig.dir, &rig.run).unwrap();
    rig.script(vec![DirSync]);
    assert_eq!(
        finish(ticket, Some(&tree())),
        Finished::Written(Done::Visible)
    );
    assert_eq!(rig.stored().state, State::Recorded);
    assert_eq!(rig.judged(), Ok(()));

    let rig = Rig::new("final-write-fails");
    let ticket = mark(&rig.dir, &rig.run).unwrap();
    let marker = rig.bytes();
    rig.script(vec![Io]);
    assert_eq!(
        finish(ticket, Some(&tree())),
        Finished::Written(Done::Failed)
    );
    assert_eq!(rig.bytes(), marker);
    assert_eq!(rig.judged(), Err(StopCause::LaunchUnconfirmed));
    assert!(
        rig.names().iter().all(|name| name == LAUNCH_FILE),
        "no tmp file is left"
    );
    assert_eq!(rig.open_id(), None, "the claim ends with the final write");
}

// Given: tree snapshots of each kind
// When: the launch's pin is made
// Then: only a tree a genuine pin could be is a pin, and a failed capture is an empty one
#[test]
fn a_launch_pin_is_a_genuine_tree_or_none() {
    let id = |proc: Proc| ProcId {
        pid: proc.pid,
        start: proc.start,
    };
    if linux_only() {
        let taken = Some((
            id(ROOT),
            Some(id(INIT)),
            vec![id(ROOT), id(INIT), id(INNER)],
        ));
        assert_eq!(launch_pin("stop-pin-a", taken.clone()), Some(tree()));
        assert_eq!(
            launch_pin("stop-pin-b", Some((id(ROOT), None, vec![id(ROOT)]))),
            None,
            "no init"
        );
        assert_eq!(launch_pin("stop-pin-c", None), None, "no tree");
        hooks::fail_capture("stop-pin-d");
        assert_eq!(
            launch_pin("stop-pin-d", taken.clone()),
            None,
            "a failed capture"
        );
        assert_eq!(launch_pin("stop-pin-d", taken), Some(tree()), "once only");
    }
}

// Given: two launches of a run, in each order the markers and the final writes can take, with
//        every process of both trees gone
// When: each operation has happened
// Then: an earlier launch never replaces a later launch's marker, whatever its final write
//       finds; evidence exists only where the last marker was completed by its own launch
#[test]
fn an_earlier_launch_never_replaces_a_later_marker() {
    use RecordFault::Io;
    if !linux_only() {
        return;
    }
    let launching = Err(StopCause::LaunchUnconfirmed);
    let none = Err(StopCause::NotRecorded);

    // (i) A marks, B marks, A finishes, B is dropped.
    let rig = Rig::new("order-i");
    let a = mark(&rig.dir, &rig.run).unwrap();
    assert_eq!(rig.judged(), launching);
    let b = mark(&rig.dir, &rig.run).unwrap();
    let b_marker = rig.bytes();
    assert_eq!(rig.judged(), launching);
    assert_eq!(finish(a, Some(&tree())), Finished::Superseded);
    assert_eq!(rig.bytes(), b_marker, "A did not replace B's marker");
    assert_eq!(rig.judged(), launching);
    drop(b);
    assert_eq!(rig.bytes(), b_marker, "a dropped claim does no I/O");
    assert_eq!(rig.judged(), launching);
    assert_eq!(rig.open_id(), None);

    // (ii) A marks and finishes, then B marks.
    let rig = Rig::new("order-ii");
    let a = mark(&rig.dir, &rig.run).unwrap();
    assert_eq!(finish(a, Some(&tree())), Finished::Written(Done::Durable));
    assert_eq!(rig.judged(), Ok(()));
    let _b = mark(&rig.dir, &rig.run).unwrap();
    assert_eq!(rig.judged(), launching);

    // (iii) A and B are both cleared (their markers could not be written, the file removed).
    let rig = Rig::new("order-iii");
    rig.script(vec![Io]);
    let a = mark(&rig.dir, &rig.run).unwrap();
    rig.script(vec![Io]);
    let b = mark(&rig.dir, &rig.run).unwrap();
    assert_eq!((a.expect(), b.expect()), (Expect::Cleared, Expect::Cleared));
    assert_eq!(rig.judged(), none);
    assert_eq!(finish(a, Some(&tree())), Finished::Superseded);
    assert_eq!(rig.judged(), none, "A did not write over B's absence");
    assert_eq!(finish(b, Some(&tree())), Finished::Written(Done::Durable));
    assert_eq!(rig.judged(), Ok(()));

    // (iv) A is marked, B's marker can be neither written nor removed.
    let rig = Rig::new("order-iv");
    let a = mark(&rig.dir, &rig.run).unwrap();
    rig.script(vec![Io, Io]);
    assert!(mark(&rig.dir, &rig.run).is_err());
    assert_eq!(rig.judged(), launching);
    assert_eq!(finish(a, Some(&tree())), Finished::Superseded);
    assert_eq!(
        rig.judged(),
        launching,
        "the refused launch ended A's claim too"
    );

    // (v) A marks and is dropped, B marks and finishes.
    let rig = Rig::new("order-v");
    let a = mark(&rig.dir, &rig.run).unwrap();
    drop(a);
    assert_eq!(rig.judged(), launching);
    let b = mark(&rig.dir, &rig.run).unwrap();
    assert_eq!(rig.judged(), launching);
    assert_eq!(finish(b, Some(&tree())), Finished::Written(Done::Durable));
    assert_eq!(rig.judged(), Ok(()));

    // (vi) B marks, then a check of A's launch finds B's record.
    let rig = Rig::new("order-vi");
    let _b = mark(&rig.dir, &rig.run).unwrap();
    let before = rig.bytes();
    let a = rig.launched(L, Some(tree()));
    assert!(matches!(mark_check(&a).unwrap(), CheckMark::Skip));
    assert_eq!(rig.bytes(), before);
    assert_eq!(rig.judged(), launching);

    // (vii) A's recorded record, a check of A marks over it, B marks, the check writes back.
    let rig = Rig::new("order-vii");
    rig.put_record(L, State::Recorded, Some(&tree()));
    assert_eq!(rig.judged(), Ok(()));
    let a = rig.launched(L, Some(tree()));
    let check = mark_check(&a).unwrap();
    assert!(matches!(check, CheckMark::Owned(_)));
    assert_eq!(rig.judged(), launching);
    let _b = mark(&rig.dir, &rig.run).unwrap();
    let b_marker = rig.bytes();
    assert_eq!(finish_check(check, &a), Some(Finished::Superseded));
    assert_eq!(rig.bytes(), b_marker);
    assert_eq!(rig.judged(), launching);
}

// Given: a check over a launch's record, in each state the record can be in
// When: the check's tree is retired (or not) and the record written back (or not)
// Then: an owned record is written back with the launch's own ID and the pin it took when it
//       started, only when the check asks, and never for an unattributed or a skipped record
#[test]
fn a_check_writes_back_only_the_record_it_owns() {
    use RecordFault::Io;
    if !linux_only() {
        return;
    }
    let launched = |rig: &Rig, pin: Option<TreeRecord>| rig.launched(L, pin);
    let back = |rig: &Rig| {
        let stored = rig.stored();
        (stored.launch, stored.state, stored.tree)
    };

    // Marked: written back as recorded; a pin that was not taken whole, as capture_failed.
    let rig = Rig::new("write-back-marked");
    rig.put_record(L, State::Launching, None);
    let a = launched(&rig, Some(tree()));
    let check = mark_check(&a).unwrap();
    assert_eq!(rig.stored().state, State::Launching);
    assert_ne!(rig.stored().launch, L, "the check's own marker");
    assert!(matches!(
        finish_check(check, &a),
        Some(Finished::Written(Done::Durable))
    ));
    assert_eq!(back(&rig), (L.to_owned(), State::Recorded, Some(tree())));

    let rig = Rig::new("write-back-failed-pin");
    rig.put_record(L, State::CaptureFailed, None);
    let a = launched(&rig, None);
    let check = mark_check(&a).unwrap();
    finish_check(check, &a);
    assert_eq!(back(&rig), (L.to_owned(), State::CaptureFailed, None));

    // Cleared: written back too (the launch's own pin).
    let rig = Rig::new("write-back-cleared");
    rig.put_record(L, State::Recorded, Some(&tree()));
    rig.script(vec![Io]);
    let a = launched(&rig, Some(tree()));
    let check = mark_check(&a).unwrap();
    assert!(matches!(&check, CheckMark::Owned(ticket) if ticket.expect() == Expect::Cleared));
    assert_eq!(rig.judged(), Err(StopCause::NotRecorded));
    finish_check(check, &a);
    assert_eq!(back(&rig), (L.to_owned(), State::Recorded, Some(tree())));

    // Cleared, the check's tree not retired (no write-back asked): nothing is evidence.
    let rig = Rig::new("write-back-not-asked-cleared");
    rig.put_record(L, State::Recorded, Some(&tree()));
    rig.script(vec![Io]);
    let a = launched(&rig, Some(tree()));
    drop(mark_check(&a).unwrap());
    assert_eq!(rig.judged(), Err(StopCause::NotRecorded));

    // Marked, no write-back asked: the check's marker stays.
    let rig = Rig::new("write-back-not-asked-marked");
    rig.put_record(L, State::Recorded, Some(&tree()));
    let a = launched(&rig, Some(tree()));
    drop(mark_check(&a).unwrap());
    assert_eq!(rig.judged(), Err(StopCause::LaunchUnconfirmed));

    // Skipped and unattributed: no write-back, the file is what it was.
    let rig = Rig::new("write-back-skip");
    rig.put_record(&new_launch_id(), State::Recorded, Some(&tree()));
    let before = rig.bytes();
    let a = launched(&rig, Some(tree()));
    let check = mark_check(&a).unwrap();
    assert_eq!(finish_check(check, &a), None);
    assert_eq!(rig.bytes(), before);
    let rig = Rig::new("write-back-unattributed");
    let a = launched(&rig, Some(tree()));
    let check = mark_check(&a).unwrap();
    assert!(matches!(check, CheckMark::Unattributed(_)));
    assert_eq!(finish_check(check, &a), None);
    assert_eq!(rig.bytes(), None);
}

// Given: a check over a record it cannot attribute to its launch, of each kind
// When: the check is marked
// Then: the record is removed durably before the check's tree can start, nothing is written back
//       by this check, and a record that cannot be removed refuses the check
#[test]
fn a_check_that_cannot_attribute_the_record_removes_it_before_its_launch() {
    use RecordFault::{DirSync, Io};
    if !linux_only() {
        return;
    }
    let attributed = |rig: &Rig, launch: &str| rig.launched(launch, Some(tree()));

    // (a) a record that cannot be read: it was evidence, and is gone before the check.
    let rig = Rig::new("unattr-a");
    rig.put_record(L, State::Recorded, Some(&tree()));
    assert_eq!(rig.judged(), Ok(()), "a premise: the record was evidence");
    hooks::fail_read(&rig.run);
    let a = attributed(&rig, L);
    let check = mark_check(&a).unwrap();
    assert!(matches!(&check, CheckMark::Unattributed(_)));
    assert_eq!(rig.bytes(), None);
    assert_eq!(rig.judged(), Err(StopCause::NotRecorded));
    assert_eq!(finish_check(check, &a), None);
    assert_eq!(
        rig.judged(),
        Err(StopCause::NotRecorded),
        "nothing is written back"
    );

    // (b) the removal fails: refused, the file as it was.
    let rig = Rig::new("unattr-b");
    rig.put_record(L, State::Recorded, Some(&tree()));
    let seed = rig.bytes();
    hooks::fail_read(&rig.run);
    rig.script(vec![Io]);
    assert!(mark_check(&attributed(&rig, L)).is_err());
    assert_eq!(rig.bytes(), seed);
    assert_eq!(rig.open_id(), None);

    // (c) the directory's sync fails: refused, the file is gone as far as anyone can see.
    let rig = Rig::new("unattr-c");
    rig.put_record(L, State::Recorded, Some(&tree()));
    hooks::fail_read(&rig.run);
    rig.script(vec![DirSync]);
    assert!(mark_check(&attributed(&rig, L)).is_err());
    assert_eq!(rig.bytes(), None);

    // (d) no file: nothing to remove, the sync of the directory still has to hold.
    let rig = Rig::new("unattr-d");
    assert!(matches!(
        mark_check(&attributed(&rig, L)).unwrap(),
        CheckMark::Unattributed(_)
    ));
    let rig = Rig::new("unattr-d-sync");
    rig.script(vec![DirSync]);
    assert!(mark_check(&attributed(&rig, L)).is_err());

    // (e) other records: unreadable, another run's, one a check refuses, a link, a directory.
    type Put = Box<dyn Fn(&Rig)>;
    let rows: Vec<(&str, Put, bool)> = vec![
        ("not json", Box::new(|rig: &Rig| rig.put(b"not json")), true),
        (
            "another run's",
            Box::new(|rig: &Rig| rig.put(&record_bytes("another-run", L, State::Launching, None))),
            true,
        ),
        (
            "a root that starts at 0",
            Box::new(|rig: &Rig| {
                let mut broken = tree();
                broken.root = Some(proc(400, 0));
                broken.members[0] = proc(400, 0);
                rig.put_record(L, State::Recorded, Some(&broken));
            }),
            true,
        ),
        (
            "a link",
            Box::new(|rig: &Rig| {
                let outside = rig.dir.0.join("outside");
                std::fs::write(&outside, record_bytes(&rig.run, L, State::Launching, None))
                    .unwrap();
                std::os::unix::fs::symlink(&outside, rig.path()).unwrap();
            }),
            true,
        ),
        (
            "a directory",
            Box::new(|rig: &Rig| std::fs::create_dir(rig.path()).unwrap()),
            false,
        ),
    ];
    for (name, put, removable) in rows {
        let rig = Rig::new("unattr-e");
        put(&rig);
        let marked = mark_check(&attributed(&rig, L));
        if removable {
            assert!(
                matches!(marked.unwrap(), CheckMark::Unattributed(_)),
                "{name}"
            );
            assert!(
                std::fs::symlink_metadata(rig.path()).is_err(),
                "{name}: removed"
            );
            assert_eq!(rig.judged(), Err(StopCause::NotRecorded), "{name}");
        } else {
            assert!(marked.is_err(), "{name}: refused");
            assert!(rig.path().is_dir(), "{name}: still there");
        }
        if name == "a link" {
            assert!(rig.dir.0.join("outside").exists(), "only the link goes");
        }
    }

    // (e') every shape the writer cannot produce.
    for (name, json, _) in shape_violations() {
        let rig = Rig::new("unattr-shape");
        rig.put(json.replace("run-1", &rig.run).as_bytes());
        assert!(
            matches!(
                mark_check(&attributed(&rig, L)).unwrap(),
                CheckMark::Unattributed(_)
            ),
            "{name}"
        );
        assert_eq!(rig.bytes(), None, "{name}: removed");
    }

    // (f) a cleared claim X, then a check that removes what it cannot attribute: X is ended.
    let rig = Rig::new("unattr-f");
    rig.script(vec![Io]);
    let x = mark(&rig.dir, &rig.run).unwrap();
    assert_eq!(x.expect(), Expect::Cleared);
    let a = attributed(&rig, L);
    let check = mark_check(&a).unwrap();
    assert!(matches!(check, CheckMark::Unattributed(_)));
    assert!(rig.open_id().is_some());
    assert_eq!(finish(x, Some(&tree())), Finished::Superseded);
    assert_eq!(rig.judged(), Err(StopCause::NotRecorded));
    drop(check);
    assert_eq!(rig.open_id(), None);

    // (g)(h) an ID that is not of the form of the writer's is not another launch's record.
    for (name, launch) in [
        ("version 1", "0123456789ab1def8123456789abcdef"),
        ("variant c", "0123456789ab4defc123456789abcdef"),
    ] {
        let rig = Rig::new("unattr-id");
        rig.put_record(launch, State::Launching, None);
        assert!(
            matches!(
                mark_check(&attributed(&rig, L)).unwrap(),
                CheckMark::Unattributed(_)
            ),
            "{name}"
        );
        assert_eq!(rig.bytes(), None, "{name}");
    }

    // (i) another genuine launch's record: skipped, byte for byte.
    let rig = Rig::new("unattr-skip");
    rig.put_record(&new_launch_id(), State::Recorded, Some(&tree()));
    let before = rig.bytes();
    assert!(matches!(
        mark_check(&attributed(&rig, L)).unwrap(),
        CheckMark::Skip
    ));
    assert_eq!(rig.bytes(), before);
    assert_eq!(rig.open_id(), None, "a skipped check claims nothing");
}

// Given: a final write that reads the record to compare it with its marker
// When: the read fails, or the record is not the marker's
// Then: the final write is refused and the file is not changed
#[test]
fn a_final_write_that_cannot_read_its_marker_writes_nothing() {
    if !linux_only() {
        return;
    }
    let rig = Rig::new("final-read-fails");
    let ticket = mark(&rig.dir, &rig.run).unwrap();
    let marker = rig.bytes();
    hooks::fail_read(&rig.run);
    assert_eq!(finish(ticket, Some(&tree())), Finished::Superseded);
    assert_eq!(rig.bytes(), marker);
    assert_eq!(
        rig.open_id(),
        None,
        "a refused final write gives its claim up"
    );

    let rig = Rig::new("final-other-record");
    let ticket = mark(&rig.dir, &rig.run).unwrap();
    rig.put(b"not json");
    assert_eq!(finish(ticket, Some(&tree())), Finished::Superseded);
    assert_eq!(rig.bytes().as_deref(), Some(&b"not json"[..]));
    assert_eq!(
        rig.open_id(),
        None,
        "a refused final write gives its claim up"
    );
}

// Given: a run directory that is not there
// When: a launch is marked, and a check of a changed credential is marked
// Then: both are refused, for nothing proves that the removal of a record in a directory that
//       cannot be opened is durable; nothing is created and no claim is left
#[test]
fn a_run_directory_that_is_missing_refuses_the_launch_and_the_check() {
    let rig = Rig::new("missing-dir");
    std::fs::remove_dir(&rig.dir.0).unwrap();
    assert_eq!(mark(&rig.dir, &rig.run).unwrap_err(), RecordRefused);
    assert_eq!(rig.open_id(), None);
    let launched = rig.launched(L, None);
    assert!(matches!(mark_check(&launched), Err(RecordRefused)));
    assert_eq!(rig.open_id(), None);
    assert!(!rig.dir.0.exists());
}

/// The tree of [`tree`] as a retirement reports it.
fn taken() -> (ProcId, Option<ProcId>, Vec<ProcId>) {
    let id = |pid, start| ProcId { pid, start };
    (
        id(400, 40),
        Some(id(401, 41)),
        vec![id(400, 40), id(401, 41), id(402, 42)],
    )
}

// Given: each state the record can be in when a launch marks it
// When: the launch fails with nothing spawned
// Then: what the marker replaced is there again, byte for byte or as no file, and judges as it
//       did before: a launch that was already unconfirmed stays so
#[test]
fn a_start_that_spawned_nothing_puts_back_what_its_marker_replaced() {
    let recorded = linux_only().then(|| {
        (
            "recorded",
            Some(record_bytes(
                "stop-put-back",
                L,
                State::Recorded,
                Some(&tree()),
            )),
            Ok(()),
        )
    });
    let rows = [
        ("absent", None, Err(StopCause::NotRecorded)),
        (
            "launching",
            Some(record_bytes("stop-put-back", L, State::Launching, None)),
            Err(StopCause::LaunchUnconfirmed),
        ),
        (
            "capture failed",
            Some(record_bytes("stop-put-back", L, State::CaptureFailed, None)),
            Err(StopCause::CaptureFailed),
        ),
    ];
    for (name, before, judged) in rows.into_iter().chain(recorded) {
        let rig = Rig::new("put-back");
        if let Some(bytes) = &before {
            rig.put(bytes);
        }
        let ticket = mark(&rig.dir, &rig.run).unwrap();
        assert_eq!(rig.judged(), Err(StopCause::LaunchUnconfirmed), "{name}");
        assert_eq!(
            finish_failed(ticket, StartEnd::NothingSpawned),
            Some(Finished::Written(Done::Durable)),
            "{name}"
        );
        assert_eq!(rig.bytes(), before, "{name}");
        assert_eq!(rig.judged(), judged, "{name}");
        assert_eq!(rig.open_id(), None, "{name}");
    }
}

// Given: a record that is not this run's to put back (unreadable, or another run's)
// When: the launch that marked over it fails with nothing spawned
// Then: the marker stays and the claim is given up
#[test]
fn a_start_over_an_unreadable_record_leaves_its_marker() {
    for before in [
        b"not json".to_vec(),
        record_bytes("another-run", L, State::Launching, None),
    ] {
        let rig = Rig::new("put-back-unreadable");
        rig.put(&before);
        let ticket = mark(&rig.dir, &rig.run).unwrap();
        let marker = rig.bytes();
        assert_eq!(finish_failed(ticket, StartEnd::NothingSpawned), None);
        assert_eq!(rig.bytes(), marker);
        assert_eq!(rig.judged(), Err(StopCause::LaunchUnconfirmed));
        assert_eq!(rig.open_id(), None);
    }
}

// Given: a marked launch whose attempts all had their trees confirmed gone
// When: it fails
// Then: the last tree is `recorded` under the launch's ID, and it is judged by looking again
#[test]
fn a_failed_start_with_every_tree_gone_records_the_last_tree() {
    if !linux_only() {
        return;
    }
    let rig = Rig::new("failed-gone");
    let ticket = mark(&rig.dir, &rig.run).unwrap();
    let id = ticket.id().to_owned();
    assert_eq!(
        finish_failed(ticket, StartEnd::Gone(Some(taken()))),
        Some(Finished::Written(Done::Durable))
    );
    let stored = rig.stored();
    assert_eq!((stored.launch, stored.state), (id, State::Recorded));
    assert_eq!(stored.tree, Some(tree()));
    assert_eq!(rig.judged(), Ok(()));
    assert_eq!(
        rig.judged_by(&Table::default().running(402, 42)),
        Err(StopCause::StillRunning)
    );
    assert_eq!(rig.open_id(), None);
}

// Given: a marked launch over a record that is evidence
// When: it fails with a tree no genuine pin can be, or with something that may still run
// Then: the marker stays, which is never evidence, and the claim is given up
#[test]
fn a_failed_start_that_proves_nothing_leaves_its_marker() {
    let (root, _, members) = taken();
    for (name, end) in [
        ("no tree", StartEnd::Gone(None)),
        (
            "no init on Linux",
            StartEnd::Gone(Some((root, None, members))),
        ),
        ("unknown", StartEnd::Unknown),
    ] {
        if !linux_only() && name == "no init on Linux" {
            continue;
        }
        let rig = Rig::new("failed-unknown");
        rig.put_record(L, State::Recorded, Some(&tree()));
        let ticket = mark(&rig.dir, &rig.run).unwrap();
        let marker = rig.bytes();
        assert_eq!(finish_failed(ticket, end), None, "{name}");
        assert_eq!(rig.bytes(), marker, "{name}");
        assert_eq!(rig.judged(), Err(StopCause::LaunchUnconfirmed), "{name}");
        assert_eq!(rig.open_id(), None, "{name}");
    }
}

// Given: a marked launch, and another launch that marked after it
// When: the earlier one fails with nothing spawned
// Then: the later marker is not replaced by what the earlier one found
#[test]
fn a_later_marker_is_not_replaced_by_an_earlier_launch_that_spawned_nothing() {
    let rig = Rig::new("put-back-later");
    rig.put_record(L, State::CaptureFailed, None);
    let earlier = mark(&rig.dir, &rig.run).unwrap();
    let later = mark(&rig.dir, &rig.run).unwrap();
    let marker = rig.bytes();
    assert_eq!(
        finish_failed(earlier, StartEnd::NothingSpawned),
        Some(Finished::Superseded)
    );
    assert_eq!(rig.bytes(), marker);
    assert_eq!(rig.open_id(), Some(later.id().to_owned()));
}

// Given: a marked launch that spawned nothing
// When: what the marker replaced cannot be written or removed durably
// Then: a failed write leaves the marker; a write whose directory sync failed is visible
#[test]
fn a_put_back_that_fails_leaves_the_marker() {
    use RecordFault::{DirSync, Io};
    let before = record_bytes("stop-put-back-fault", L, State::CaptureFailed, None);
    for (name, prior) in [("write", Some(&before)), ("removal", None)] {
        let rig = Rig::new("put-back-fault");
        if let Some(bytes) = prior {
            rig.put(bytes);
        }
        let ticket = mark(&rig.dir, &rig.run).unwrap();
        let marker = rig.bytes();
        rig.script(vec![Io]);
        assert_eq!(
            finish_failed(ticket, StartEnd::NothingSpawned),
            Some(Finished::Written(Done::Failed)),
            "{name}"
        );
        assert_eq!(rig.bytes(), marker, "{name}");
        assert_eq!(rig.judged(), Err(StopCause::LaunchUnconfirmed), "{name}");
        assert_eq!(rig.open_id(), None, "{name}");
    }
    let rig = Rig::new("put-back-fault");
    rig.put(&before);
    let ticket = mark(&rig.dir, &rig.run).unwrap();
    rig.script(vec![DirSync]);
    assert_eq!(
        finish_failed(ticket, StartEnd::NothingSpawned),
        Some(Finished::Written(Done::Visible))
    );
    assert_eq!(rig.bytes(), Some(before));
}
