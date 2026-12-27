//! PR-B acceptance tests of the persisted cloud ledger (B3, B7, B9, B10, B12 to B15, B17).
//! The scenarios of B7 (b) to (d), B9 and B12 build the rows of a restore directly.

use std::collections::BTreeMap;
use std::path::Path;

use config::CloudAtCap;
use storage::cloud_ledger::{
    CloudBindingRead, CloudLedger, IncarnationRead, NewCloudStart, OutcomeRecord, StartKey,
    StartOutcomeTag, StartRecord, StartRefusal,
};
use storage::lane_control::{CloseLane, LaneCloseKind, LaneCloser};
use storage::lanes::{LaneBrief, LanePolicy, NewLane};
use storage::threads::ThreadUpsert;
use storage::{Storage, StorageConfig};

use super::*;
use crate::cap::{Admission, Evidence, Limit, LimitsUnavailable, Request, StartState as CapState};

const PROJECT: &str = "/work/project";
const OTHER_PROJECT: &str = "/work/other";

/// Ceilings no scenario reaches.
struct Roomy;

impl CapLimits for Roomy {
    fn user(&self) -> Limit {
        Limit {
            max: u32::MAX,
            at_cap: CloudAtCap::Queue,
        }
    }

    fn project(&self, _: &ProjectKey) -> Result<Limit, LimitsUnavailable> {
        Ok(self.user())
    }
}

struct Store {
    dir: tempfile::TempDir,
}

impl Store {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn open(&self) -> Storage {
        open(&self.dir.path().join("cloud.db"))
    }
}

fn open(db_path: &Path) -> Storage {
    Storage::open(StorageConfig {
        db_path: db_path.to_owned(),
        ..Default::default()
    })
    .unwrap()
}

fn thread(lane: u32) -> String {
    format!("thread-{lane}")
}

fn env(lane: u32) -> EnvKey {
    env_key(ProviderTag::Fly, &format!("env-{lane}")).unwrap()
}

fn bind(store: &StorageHandle, lane: u32, project: &str) {
    store
        .bind_cloud_for_test(
            thread(lane),
            format!("lane-{lane}"),
            ProviderTag::Fly,
            project.into(),
            1,
        )
        .unwrap();
}

fn restore(store: &StorageHandle, at_ns: i64) -> CloudRestore {
    store.begin_cloud_restore(at_ns).unwrap().unwrap()
}

fn incarnate(store: &StorageHandle, lane: u32, epoch: Epoch) {
    store
        .record_first_cloud_incarnation(thread(lane), format!("env-{lane}"), epoch, 100)
        .unwrap()
        .unwrap();
}

fn new_start(lane: u32, kind: StartKindTag, epoch: Epoch) -> NewCloudStart {
    NewCloudStart {
        thread_id: thread(lane),
        incarnation: 1,
        kind,
        epoch,
        at_ns: 200,
    }
}

fn record_start(store: &StorageHandle, lane: u32, kind: StartKindTag, epoch: Epoch) -> StartRecord {
    store
        .record_cloud_start(new_start(lane, kind, epoch))
        .unwrap()
        .unwrap()
}

fn record_outcome(store: &StorageHandle, start: &StartRecord, outcome: StartOutcomeTag) {
    let key = StartKey {
        thread_id: start.thread_id.clone(),
        incarnation: start.incarnation,
        op_id: start.op_id,
    };
    store
        .record_cloud_start_outcome(key, outcome, 300)
        .unwrap()
        .unwrap();
}

fn op_of(start: &StartRecord) -> OpRef {
    op_ref(&start.thread_id, start.incarnation, start.op_id, start.kind)
}

fn id_of(start: &StartRecord) -> ObligationId {
    ObligationId::Start(op_of(start))
}

fn human(client: &str) -> HumanWaiver {
    HumanWaiver::new(HumanSurface::Cli, client.into()).unwrap()
}

fn states(book: &CapBook) -> BTreeMap<ObligationId, CapState> {
    book.snapshot()
        .obligations
        .into_iter()
        .map(|(id, obligation)| (id, obligation.state))
        .collect()
}

fn assert_issues(actual: &[LedgerIssue], expected: &[LedgerIssue]) {
    assert!(
        actual.len() == expected.len() && expected.iter().all(|issue| actual.contains(issue)),
        "{actual:#?}"
    );
}

/// Records a new start the way an actor does: reserve a slot, commit the record, book it.
fn live_start(
    book: &mut CapBook,
    store: &StorageHandle,
    lane: u32,
    project: &str,
    epoch: Epoch,
) -> StartRecord {
    let request = Request::Lane {
        thread: ThreadKey(thread(lane)),
        project: ProjectKey(project.into()),
        env: env(lane),
    };
    let (Admission::Granted(reservation), _) = book.request(request, &Roomy) else {
        panic!("no slot");
    };
    let start = record_start(store, lane, StartKindTag::Create, epoch);
    let event = Event::StartRecorded {
        op: op_of(&start),
        env: env(lane),
        attribution: Attribution::Project(ProjectKey(project.into())),
        reservation,
    };
    book.apply(vec![event], &Roomy).unwrap();
    book.release_reservation(reservation, &Roomy);
    start
}

fn close_lane(store: &StorageHandle, lane: u32) {
    store
        .close_lane(CloseLane {
            closer: LaneCloser::Human {
                surface: "test".into(),
                client_id: None,
            },
            kind: LaneCloseKind::Discarded,
            lane_id: format!("lane-{lane}"),
            ready_seq: None,
            expected_management_revision: 1,
            expected_request_revision: 0,
            note: "done".into(),
            verification_id: None,
            at_ns: 500,
        })
        .unwrap();
}

fn create_lane(store: &StorageHandle, lane: u32) {
    store
        .upsert_threads_host(&[ThreadUpsert {
            thread_id: "lead".into(),
            root_run_id: Some("lead-root".into()),
            chat_role: Some("Orchestrator".into()),
            ..Default::default()
        }])
        .unwrap();
    store
        .create_lane(NewLane {
            lane_id: format!("lane-{lane}"),
            thread_id: thread(lane),
            origin_thread_id: "lead".into(),
            origin_run_id: "lead-root".into(),
            creation_key: format!("open-{lane}"),
            brief: LaneBrief {
                verification_requirements: Default::default(),
                objective: "implement".into(),
                inputs: vec![],
                deliverables: vec![],
                acceptance_criteria: vec!["verified".into()],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: LanePolicy::Attached,
            },
            start_seed: "seed".into(),
            project_id: None,
            project_root: None,
            title: None,
            at_ns: 1,
        })
        .unwrap();
}

// B3, B14
// Given: lanes of two projects with a start in every state, one of them waived
// When: the storage is reopened and restored into an empty book, then a lane is closed
// Then: the usage and the waiver are those before the reopen, and the closed lane is fenced
//       while its start stays counted
#[test]
fn a_reopened_ledger_restores_the_usage_and_the_waiver() {
    let files = Store::new();
    let storage = files.open();
    let store = storage.handle();
    let projects = [
        PROJECT,
        OTHER_PROJECT,
        PROJECT,
        OTHER_PROJECT,
        OTHER_PROJECT,
    ];
    let mut live = CapBook::new();
    let lanes = || (1_u32..).zip(projects);
    for (lane, project) in lanes() {
        create_lane(&store, lane);
        bind(&store, lane, project);
    }
    let epoch = restore(&store, 10).mark.epoch;
    let starts: Vec<_> = lanes()
        .map(|(lane, project)| {
            incarnate(&store, lane, epoch);
            live_start(&mut live, &store, lane, project, epoch)
        })
        .collect();
    let [unknown, in_flight, effect, noop, waived] = &starts[..] else {
        panic!("five starts");
    };
    let answers = [
        (unknown, StartOutcomeTag::Unknown, Evidence::Unknown),
        (effect, StartOutcomeTag::Effect, Evidence::DefinitiveEffect),
        (noop, StartOutcomeTag::NoOp, Evidence::ProvenNoOp),
        (waived, StartOutcomeTag::Unknown, Evidence::Unknown),
    ];
    for (start, tag, evidence) in answers {
        record_outcome(&store, start, tag);
        let event = Event::StartOutcome {
            op: op_of(start),
            evidence,
        };
        live.apply(vec![event], &Roomy).unwrap();
    }
    let waiver = record_waiver(&store, &human("client-1"), &id_of(waived), 400)
        .unwrap()
        .unwrap();
    live.waive(&id_of(waived), waiver.clone(), &Roomy).unwrap();
    let before = live.usage();
    storage.close();

    let storage = files.open();
    let store = storage.handle();
    let second = restore(&store, 20);
    let mut book = CapBook::new();
    let report = apply_restore(&mut book, plan_restore(&second), &Roomy);

    assert_eq!(report.issues, []);
    assert_eq!(book.usage(), before);
    assert_eq!(
        before.projects,
        BTreeMap::from([
            (ProjectKey(PROJECT.into()), 1),
            (ProjectKey(OTHER_PROJECT.into()), 1),
        ])
    );
    assert_eq!(
        states(&book),
        BTreeMap::from([
            (id_of(unknown), CapState::Unknown),
            (id_of(in_flight), CapState::Unknown),
            (id_of(waived), CapState::Waived(waiver)),
        ])
    );

    close_lane(&store, 1);
    assert_eq!(
        store
            .record_cloud_start(new_start(1, StartKindTag::Wake, second.mark.epoch))
            .unwrap(),
        Err(StartRefusal::Fenced)
    );
    let mut book = CapBook::new();
    let report = apply_restore(&mut book, plan_restore(&restore(&store, 30)), &Roomy);
    assert_eq!(report.issues, []);
    assert_eq!(book.usage(), before);
}

// B7 (a), B15
// Given: starts in each state
// When: a waiver names anything but the unknown one in full, or names it twice
// Then: each is refused; the exact obligation is waived once by the named person
#[test]
fn a_waiver_names_one_unknown_start_in_full() {
    let files = Store::new();
    let storage = files.open();
    let store = storage.handle();
    bind(&store, 1, PROJECT);
    bind(&store, 2, PROJECT);
    let epoch = restore(&store, 10).mark.epoch;
    incarnate(&store, 1, epoch);
    incarnate(&store, 2, epoch);
    let open = record_start(&store, 1, StartKindTag::Create, epoch);
    let running = record_start(&store, 1, StartKindTag::Wake, epoch);
    let effect = record_start(&store, 1, StartKindTag::Fork, epoch);
    let noop = record_start(&store, 2, StartKindTag::Create, epoch);
    record_outcome(&store, &open, StartOutcomeTag::Unknown);
    record_outcome(&store, &effect, StartOutcomeTag::Effect);
    record_outcome(&store, &noop, StartOutcomeTag::NoOp);
    let by = human("client-1");
    let waive = |id: &ObligationId| record_waiver(&store, &by, id, 400).unwrap();

    let named = |thread_id: &str, incarnation, op_id, kind| {
        ObligationId::Start(op_ref(thread_id, incarnation, op_id, kind))
    };
    let create = StartKindTag::Create;
    let token = row_token(open.op_id).0;
    for wrong in [
        named("thread-2", 1, open.op_id, create),
        named("thread-1", 2, open.op_id, create),
        named("thread-1", 1, open.op_id ^ 1, create),
        named("thread-1", 1, open.op_id, StartKindTag::Wake),
        named("thread-1", 1, u64::MAX, create),
        ObligationId::Unreadable(row_token(open.op_id)),
        ObligationId::Unreadable(RowToken(format!("{token}x"))),
        id_of(&effect),
        id_of(&noop),
    ] {
        assert_eq!(waive(&wrong), Err(WaiveError::NotFound), "{wrong:?}");
    }
    assert_eq!(waive(&id_of(&running)), Err(WaiveError::NotWaivable));

    assert_eq!(
        waive(&id_of(&open)),
        Ok(Waiver {
            by: HumanActor {
                surface: "cli".into(),
                client: "client-1".into(),
            },
            at_ns: 400,
        })
    );
    assert_eq!(waive(&id_of(&open)), Err(WaiveError::AlreadyWaived));
    assert_eq!(restore(&store, 20).ledger.waivers.len(), 1);
}

// B15
// Given: no client, or one longer than a record can hold
// When: a human waiver is made
// Then: it is refused
#[test]
fn a_human_waiver_needs_a_client() {
    for client in [String::new(), "c".repeat(257)] {
        assert_eq!(
            HumanWaiver::new(HumanSurface::Desktop, client),
            Err(InvalidClient)
        );
    }
    assert!(HumanWaiver::new(HumanSurface::Web, "é".repeat(256)).is_ok());
}

fn empty_restore() -> CloudRestore {
    CloudRestore {
        mark: RestoreMark {
            epoch: Epoch(4),
            at_ns: 40,
        },
        ledger: CloudLedger {
            bindings: vec![],
            incarnations: vec![],
            starts: vec![],
            outcomes: vec![],
            waivers: vec![],
            unreadable_restores: vec![],
        },
    }
}

fn record(op_id: u64) -> StartRecord {
    StartRecord {
        op_id,
        thread_id: format!("thread-{op_id}"),
        incarnation: 1,
        kind: StartKindTag::Create,
        provider: ProviderTag::Fly,
        env_name: format!("env-{op_id}"),
        project_key: PROJECT.into(),
        epoch: Epoch(1),
        recorded_at_ns: 1,
    }
}

fn unreadable_start(
    op_id: u64,
    env: Option<(ProviderTag, &str)>,
    project: Option<&str>,
) -> StartRead {
    StartRead::Unreadable {
        op_id,
        thread_id: None,
        env: env.map(|(provider, name)| (provider, name.to_owned())),
        project_key: project.map(str::to_owned),
    }
}

fn answered(op_id: u64, outcome: StartOutcomeTag) -> OutcomeRead {
    OutcomeRead::Readable(OutcomeRecord {
        op_id,
        outcome,
        at_ns: 2,
    })
}

fn waiver_record(waiver_id: u64, target: WaiverTarget, at_ns: i64) -> WaiverRead {
    WaiverRead::Readable(WaiverRecord {
        waiver_id,
        target,
        by: WaiverProvenance {
            surface: WaiverSurface::Desktop,
            client_id: "client-1".into(),
        },
        at_ns,
    })
}

fn start_target(op_id: u64, incarnation: u32) -> WaiverTarget {
    WaiverTarget::Start {
        thread_id: format!("thread-{op_id}"),
        incarnation,
        op_id,
        kind: StartKindTag::Create,
    }
}

fn start_id(op_id: u64) -> ObligationId {
    ObligationId::Start(op_ref(
        &format!("thread-{op_id}"),
        1,
        op_id,
        StartKindTag::Create,
    ))
}

fn desktop_waiver(at_ns: i64) -> Waiver {
    Waiver {
        by: HumanActor {
            surface: "desktop".into(),
            client: "client-1".into(),
        },
        at_ns,
    }
}

fn applied(restore: &CloudRestore) -> (CapBook, RestoreReport) {
    let mut book = CapBook::new();
    let report = apply_restore(&mut book, plan_restore(restore), &Roomy);
    (book, report)
}

// B7 (b)
// Given: an unknown start and a waiver of another incarnation of it
// When: the ledger is restored, before and after the start is waived again
// Then: the old waiver is rejected and the start counted until the new one, applied once
#[test]
fn a_waiver_of_another_incarnation_waives_nothing() {
    let mut restore = empty_restore();
    restore.ledger.starts = vec![StartRead::Readable(record(1))];
    restore.ledger.waivers = vec![waiver_record(7, start_target(1, 2), 1)];
    let rejected = LedgerIssue::EventRejected {
        origin: Origin::Waiver { waiver_id: 7 },
        error: EventError::Waiver(WaiveError::NotFound),
    };

    let (book, report) = applied(&restore);
    assert_issues(&report.issues, std::slice::from_ref(&rejected));
    assert_eq!(states(&book)[&start_id(1)], CapState::Unknown);
    assert_eq!(book.usage().total, 1);

    restore
        .ledger
        .waivers
        .push(waiver_record(8, start_target(1, 1), 2));
    let (book, report) = applied(&restore);
    assert_issues(&report.issues, &[rejected]);
    assert_eq!(
        states(&book)[&start_id(1)],
        CapState::Waived(desktop_waiver(2))
    );
    assert_eq!(book.usage().total, 0);
}

// B7 (c)
// Given: a waiver row that cannot be read and a later readable one of the same start
// When: the ledger is restored
// Then: the first is reported and the second applies
#[test]
fn an_unreadable_waiver_is_reported_and_does_not_block_another() {
    let mut restore = empty_restore();
    restore.ledger.starts = vec![StartRead::Readable(record(1))];
    restore.ledger.waivers = vec![
        WaiverRead::Unreadable {
            waiver_id: Some(3),
            op_id: Some(1),
        },
        waiver_record(8, start_target(1, 1), 2),
    ];

    let (book, report) = applied(&restore);
    assert_issues(
        &report.issues,
        &[LedgerIssue::UnreadableWaiver {
            waiver_id: Some(3),
            op_id: Some(1),
        }],
    );
    assert_eq!(
        states(&book)[&start_id(1)],
        CapState::Waived(desktop_waiver(2))
    );
}

// B7 (d)
// Given: a start whose record cannot be read, waived in both forms
// When: the ledger is restored
// Then: the row form applies to its token and the start form is rejected
#[test]
fn an_unreadable_start_is_waived_by_its_row_only() {
    let mut restore = empty_restore();
    restore.ledger.starts = vec![unreadable_start(1, None, None)];
    restore.ledger.waivers = vec![
        waiver_record(7, start_target(1, 1), 1),
        waiver_record(8, WaiverTarget::Row { op_id: 1 }, 2),
    ];

    let (book, report) = applied(&restore);
    assert_issues(
        &report.issues,
        &[
            LedgerIssue::UnreadableStart {
                token: row_token(1),
                thread_id: None,
                counted: true,
            },
            LedgerIssue::EventRejected {
                origin: Origin::Waiver { waiver_id: 7 },
                error: EventError::Waiver(WaiveError::NotFound),
            },
        ],
    );
    assert_eq!(
        states(&book),
        BTreeMap::from([(
            ObligationId::Unreadable(row_token(1)),
            CapState::Waived(desktop_waiver(2))
        )])
    );
}

// B9
// Given: damaged rows of every table among readable ones
// When: the ledger is restored
// Then: each damaged row is reported, and every start without a readable resolution counts
#[test]
fn damaged_rows_are_reported_and_do_not_stop_the_others() {
    let mut restore = empty_restore();
    let ledger = &mut restore.ledger;
    ledger.bindings = vec![CloudBindingRead::Unreadable {
        thread_id: Some("thread-bound".into()),
    }];
    ledger.incarnations = vec![IncarnationRead::Unreadable { thread_id: None }];
    ledger.starts = vec![
        // Resolved, with a damaged start row.
        unreadable_start(1, Some((ProviderTag::Fly, "env-1")), Some(PROJECT)),
        // Unresolved, with a damaged start row.
        unreadable_start(2, Some((ProviderTag::Fly, "env-2")), Some(PROJECT)),
        // Its final outcome cannot be read.
        StartRead::Readable(record(3)),
        StartRead::Readable(record(4)),
        StartRead::Readable(record(5)),
    ];
    ledger.outcomes = vec![
        answered(1, StartOutcomeTag::Effect),
        OutcomeRead::Unreadable { op_id: Some(3) },
        answered(4, StartOutcomeTag::NoOp),
        OutcomeRead::Unreadable { op_id: None },
    ];
    ledger.waivers = vec![
        WaiverRead::Unreadable {
            waiver_id: None,
            op_id: Some(5),
        },
        WaiverRead::Unreadable {
            waiver_id: Some(9),
            op_id: None,
        },
    ];
    ledger.unreadable_restores = vec![Epoch(2)];

    let (book, report) = applied(&restore);

    let start = |op_id, counted| LedgerIssue::UnreadableStart {
        token: row_token(op_id),
        thread_id: None,
        counted,
    };
    assert_issues(
        &report.issues,
        &[
            LedgerIssue::UnreadableBinding {
                thread_id: Some("thread-bound".into()),
            },
            LedgerIssue::UnreadableIncarnation { thread_id: None },
            start(1, false),
            start(2, true),
            LedgerIssue::UnreadableOutcome { op_id: Some(3) },
            LedgerIssue::UnreadableOutcome { op_id: None },
            LedgerIssue::UnreadableWaiver {
                waiver_id: None,
                op_id: Some(5),
            },
            LedgerIssue::UnreadableWaiver {
                waiver_id: Some(9),
                op_id: None,
            },
            LedgerIssue::UnreadableRestore { epoch: Epoch(2) },
        ],
    );
    assert_eq!(
        states(&book),
        BTreeMap::from([
            (ObligationId::Unreadable(row_token(2)), CapState::Unknown),
            (start_id(3), CapState::Unknown),
            (start_id(5), CapState::Unknown),
        ])
    );
    assert_eq!(book.usage().total, 3);
}

// B10
// Given: operation IDs and strings that resemble their tokens
// When: tokens are written and read
// Then: only the canonical form of an ID is read back
#[test]
fn row_tokens_are_canonical() {
    assert_eq!(row_token(1), RowToken("cloud-op-1".into()));
    assert_ne!(row_token(1), row_token(2));
    for op_id in [1, 42, i64::MAX.unsigned_abs()] {
        assert_eq!(parse_row_token(&row_token(op_id)), Some(op_id));
    }
    for other in [
        "cloud-op-01",
        "cloud-op-+1",
        "cloud-op-x",
        "cloud-op--1",
        "cloud-op-",
        "cloud-op-1 ",
        "cloud-op-18446744073709551616",
        "1",
    ] {
        assert_eq!(parse_row_token(&RowToken(other.into())), None, "{other}");
    }
}

// B12
// Given: resolved and unresolved starts, readable or not, and waivers out of order
// When: the restore is planned
// Then: only unresolved starts and their waivers become events, waivers in the order given
#[test]
fn rows_become_events_by_the_rules() {
    let mut restore = empty_restore();
    restore.ledger.starts = vec![
        StartRead::Readable(record(1)),
        StartRead::Readable(record(2)),
        StartRead::Readable(record(3)),
        unreadable_start(4, Some((ProviderTag::Local, "env-4")), None),
        unreadable_start(5, None, Some(PROJECT)),
    ];
    restore.ledger.outcomes = vec![
        answered(2, StartOutcomeTag::Unknown),
        answered(2, StartOutcomeTag::Effect),
        answered(3, StartOutcomeTag::Unknown),
    ];
    restore.ledger.waivers = vec![
        waiver_record(2, start_target(1, 1), 5),
        waiver_record(9, start_target(3, 1), 3),
        waiver_record(7, WaiverTarget::Row { op_id: 4 }, 3),
        waiver_record(1, start_target(2, 1), 1),
    ];

    let plan = plan_restore(&restore);

    let restored = |op_id: u64| {
        let event = Event::StartRestored {
            op: op_ref(&format!("thread-{op_id}"), 1, op_id, StartKindTag::Create),
            env: env_key(ProviderTag::Fly, &format!("env-{op_id}")),
            attribution: Attribution::Project(ProjectKey(PROJECT.into())),
        };
        (Origin::Start { op_id }, event)
    };
    let row = |op_id, env, attribution| {
        let event = Event::UnreadableRow {
            token: row_token(op_id),
            env,
            attribution,
        };
        (Origin::Start { op_id }, event)
    };
    let local = EnvKey {
        provider: CloudProviderKind::Local,
        name: EnvironmentName::new("env-4").unwrap(),
    };
    assert_eq!(
        plan.obligations,
        [
            restored(1),
            restored(3),
            row(4, Some(local), Attribution::Uncertain),
            row(5, None, Attribution::Project(ProjectKey(PROJECT.into()))),
        ]
    );
    let waived = |waiver_id, id, at_ns| {
        let event = Event::WaiverRestored {
            id,
            waiver: desktop_waiver(at_ns),
        };
        (Origin::Waiver { waiver_id }, event)
    };
    assert_eq!(
        plan.waivers,
        [
            waived(7, ObligationId::Unreadable(row_token(4)), 3),
            waived(9, start_id(3), 3),
            waived(2, start_id(1), 5),
        ]
    );
    assert_eq!(plan.mark, restore.mark);
}

// B13
// Given: events the book refuses between ones it accepts
// When: the plan is applied
// Then: the refused ones are reported and every other one applies
#[test]
fn a_refused_event_does_not_stop_the_others() {
    let restored = |op_id, env_of| {
        let event = Event::StartRestored {
            op: op_ref(&format!("thread-{op_id}"), 1, op_id, StartKindTag::Create),
            env: Some(env(env_of)),
            attribution: Attribution::Project(ProjectKey(PROJECT.into())),
        };
        (Origin::Start { op_id }, event)
    };
    let waived = |waiver_id, op_id, at_ns| {
        let event = Event::WaiverRestored {
            id: start_id(op_id),
            waiver: desktop_waiver(at_ns),
        };
        (Origin::Waiver { waiver_id }, event)
    };
    let plan = RestorePlan {
        mark: empty_restore().mark,
        obligations: vec![
            restored(1, 1),
            restored(1, 9),
            restored(2, 2),
            restored(3, 3),
        ],
        waivers: vec![waived(1, 1, 1), waived(2, 1, 2), waived(3, 2, 3)],
        issues: vec![],
    };

    let mut book = CapBook::new();
    let report = apply_restore(&mut book, plan, &Roomy);

    assert_eq!(
        report.issues,
        [
            LedgerIssue::EventRejected {
                origin: Origin::Start { op_id: 1 },
                error: EventError::ConflictingObligation,
            },
            LedgerIssue::EventRejected {
                origin: Origin::Waiver { waiver_id: 2 },
                error: EventError::Waiver(WaiveError::AlreadyWaived),
            },
        ]
    );
    assert_eq!(
        states(&book),
        BTreeMap::from([
            (start_id(1), CapState::Waived(desktop_waiver(1))),
            (start_id(2), CapState::Waived(desktop_waiver(3))),
            (start_id(3), CapState::Unknown),
        ])
    );
    let usage = book.usage();
    assert_eq!(usage.total, 1);
    assert_eq!(
        usage.projects,
        BTreeMap::from([(ProjectKey(PROJECT.into()), 1)])
    );
}

// B17
// Given: a database copied before a start was recorded
// When: the copy records its own start of the same lane and kind, and the lost one is waived
// Then: the lost one is not found and the new one stays counted
#[test]
fn an_operation_lost_with_its_commit_is_not_waived() {
    let files = Store::new();
    let storage = files.open();
    let store = storage.handle();
    bind(&store, 1, PROJECT);
    let epoch = restore(&store, 10).mark.epoch;
    incarnate(&store, 1, epoch);
    storage.close();
    let prefix = files.dir.path().join("prefix.db");
    for suffix in ["", "-wal"] {
        let from = files.dir.path().join(format!("cloud.db{suffix}"));
        if from.exists() {
            std::fs::copy(from, files.dir.path().join(format!("prefix.db{suffix}"))).unwrap();
        }
    }
    let storage = files.open();
    let lost = record_start(&storage.handle(), 1, StartKindTag::Create, epoch);
    storage.close();

    let storage = open(&prefix);
    let store = storage.handle();
    let second = restore(&store, 20);
    assert_eq!(second.ledger.starts, []);
    let start = record_start(&store, 1, StartKindTag::Create, second.mark.epoch);
    assert_ne!(start.op_id, lost.op_id);

    let mut book = CapBook::new();
    let event = Event::StartRestored {
        op: op_of(&start),
        env: Some(env(1)),
        attribution: Attribution::Project(ProjectKey(PROJECT.into())),
    };
    book.apply(vec![event], &Roomy).unwrap();
    for id in [
        id_of(&lost),
        ObligationId::Unreadable(row_token(lost.op_id)),
    ] {
        assert_eq!(
            record_waiver(&store, &human("client-1"), &id, 400).unwrap(),
            Err(WaiveError::NotFound)
        );
    }
    let third = restore(&store, 30);
    assert_eq!(third.ledger.waivers, []);
    assert_eq!(states(&book)[&id_of(&start)], CapState::Unknown);
}
