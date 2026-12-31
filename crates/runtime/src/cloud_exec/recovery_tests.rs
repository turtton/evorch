use std::collections::BTreeMap;
use std::sync::Mutex;

use cloud::EnvironmentId;
use remote_exec::session::recovery::{
    EnvState, InterruptionId, NOTICE_HEADER, RecoveryInput, RecoveryItem, RouteHint,
    ThreadEnvironment, interpret, notice_id, notices,
};
use remote_exec::session::{Incarnation, SessionKey};
use storage::cloud_ledger::NewCloudDispatch;
use storage::{HostInputProvenance, NoticeReceiptRow, StorageConfig};

use super::test_hooks::{JOURNAL_READ_FAULT, JOURNAL_READS, RECEIPT_READS};
use super::{Assessment, Attention, CloudNotice, RecoveryEnvironmentSource, assess, classify};
use crate::cloud_exec::CloudInterruptionLedger;
use crate::restore::{InterruptedToolCall, RunRestoreDescriptor};

const RUN: &str = "run-recovery";

struct Store {
    _dir: tempfile::TempDir,
    storage: storage::Storage,
    database: std::path::PathBuf,
}

fn store() -> Store {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("recovery.db");
    let storage = storage::Storage::open(StorageConfig {
        db_path: database.clone(),
        ..Default::default()
    })
    .unwrap();
    Store {
        _dir: dir,
        storage,
        database,
    }
}

impl Store {
    fn handle(&self) -> storage::StorageHandle {
        self.storage.handle()
    }

    /// A journal row whose tool column is not text, which only its own row is lost to.
    fn damaged_dispatch(&self) {
        rusqlite::Connection::open(&self.database)
            .unwrap()
            .execute(
                "INSERT INTO cloud_dispatches (record_id, run_id, interruption, call_id, tool, \
                 env_id, incarnation, recorded_at_ns) \
                 VALUES ('00000000-0000-4000-8000-000000000001', ?1, 'i', 'c', x'00', 'e', 1, 1)",
                [RUN],
            )
            .unwrap();
    }

    fn dispatch(&self, interruption: &str, call_id: &str, tool: &str) {
        self.handle()
            .record_cloud_dispatch(NewCloudDispatch {
                record_id: uuid::Uuid::new_v4().to_string(),
                run_id: RUN.into(),
                interruption: interruption.into(),
                call_id: call_id.into(),
                parent_call_id: None,
                tool: tool.into(),
                env_id: "env".into(),
                incarnation: 1,
                at_ns: 1,
            })
            .unwrap()
            .unwrap();
    }
}

/// A ledger entry for every pair, and an interrupted call for every one of `interrupted`.
fn descriptor(ledger: &[(&str, &str)], interrupted: &[(&str, &str)]) -> RunRestoreDescriptor {
    let mut descriptor: RunRestoreDescriptor = serde_json::from_value(serde_json::json!({
        "role": "Worker",
        "name": null,
        "parent_run_id": null,
        "interactive": true,
        "keep_alive": false,
        "category": null,
        "load_skills": [],
        "model_preference": null,
        "restorable": true,
        "non_restorable_reason": null,
        "interrupted_tool_calls": [],
        "selected_model": null,
        "tool_names": [],
        "project_root": null,
    }))
    .unwrap();
    descriptor.cloud_interruptions = (!ledger.is_empty()).then(|| CloudInterruptionLedger {
        run_id: RUN.into(),
        calls: ledger
            .iter()
            .map(|(call, interruption)| ((*call).to_owned(), (*interruption).to_owned()))
            .collect::<BTreeMap<_, _>>(),
    });
    descriptor.interrupted_tool_calls = interrupted
        .iter()
        .map(|(call_id, tool)| InterruptedToolCall {
            call_id: (*call_id).into(),
            tool_name: (*tool).into(),
            result_observed: true,
            may_have_side_effects: true,
        })
        .collect();
    descriptor
}

struct Environments(Mutex<Option<Vec<ThreadEnvironment>>>);

impl Environments {
    fn new(environments: Option<Vec<ThreadEnvironment>>) -> Self {
        Self(Mutex::new(environments))
    }
}

impl RecoveryEnvironmentSource for Environments {
    fn environments(&self, run_id: &str, thread_id: &str) -> Option<Vec<ThreadEnvironment>> {
        assert_eq!((run_id, thread_id), (RUN, "thread"));
        self.0.lock().unwrap().clone()
    }
}

fn live() -> ThreadEnvironment {
    ThreadEnvironment {
        key: SessionKey {
            env: EnvironmentId::new("env"),
            incarnation: Incarnation(1),
        },
        state: EnvState::Live,
    }
}

fn assessed(
    store: &Store,
    descriptor: &RunRestoreDescriptor,
    source: Option<&Environments>,
) -> Assessment {
    let source = source.map(|source| source as &dyn RecoveryEnvironmentSource);
    assess(
        &store.handle(),
        RUN,
        descriptor,
        Some("thread"),
        source,
        true,
    )
    .unwrap()
    .expect("a run with a ledger")
}

#[test]
fn a_run_without_a_ledger_is_not_read_for() {
    let store = store();
    JOURNAL_READS.set(0);
    RECEIPT_READS.set(0);

    let descriptor = descriptor(&[], &[("A", "shell")]);
    let assessment = assess(&store.handle(), RUN, &descriptor, None, None, true).unwrap();

    assert_eq!(assessment, None);
    assert_eq!((JOURNAL_READS.get(), RECEIPT_READS.get()), (0, 0));
}

#[test]
fn a_notice_says_what_the_recovery_report_says_and_is_routed_by_its_tool() {
    let store = store();
    store.dispatch("i-shell", "shell-call", "shell");
    let descriptor = descriptor(
        &[
            ("shell-call", "i-shell"),
            ("js-call", "i-js"),
            ("skill-call", "i-skill"),
            ("bad-call", ""),
        ],
        &[
            ("shell-call", "shell"),
            ("js-call", "run_js"),
            ("skill-call", "skill_load"),
            ("bad-call", "read"),
            ("unlisted-call", "shell"),
        ],
    );
    let source = Environments::new(Some(vec![live()]));

    let assessment = assessed(&store, &descriptor, Some(&source));

    let item = |interruption: &str, call_id: &str, tool: &str, hint| RecoveryItem {
        interruption: InterruptionId::new(interruption).unwrap(),
        call_id: call_id.into(),
        tool: tool.into(),
        hint,
    };
    let journal = crate::cloud_exec::journal_view(Ok(store
        .handle()
        .cloud_dispatches_of_run(RUN.into())
        .unwrap()));
    let expected = notices(&interpret(&RecoveryInput {
        run_id: RUN.into(),
        items: vec![
            item("i-shell", "shell-call", "shell", RouteHint::Remote),
            item("i-js", "js-call", "run_js", RouteHint::Parent),
        ],
        journal,
        environments: vec![live()],
        attempts: Vec::new(),
    }));
    assert_eq!(
        assessment
            .fresh
            .iter()
            .map(|notice| (notice.notice_id.clone(), notice.text.clone()))
            .collect::<Vec<_>>(),
        expected
            .into_iter()
            .map(|notice| (notice.notice_id, notice.text))
            .collect::<Vec<_>>()
    );
    let [shell, js] = &assessment.fresh[..] else {
        panic!("{:?}", assessment.fresh);
    };
    assert!(shell.text.starts_with(NOTICE_HEADER));
    assert!(
        shell
            .text
            .contains("runs in the cloud environment of this lane")
    );
    assert!(
        js.text
            .contains("runs in this core, not in the cloud environment")
    );
    // Only the empty interruption of an environment call is counted.
    assert_eq!(assessment.attention.unwrap().invalid_interruptions, 1);
}

#[test]
fn a_journal_that_cannot_be_read_needs_attention_without_an_interrupted_call() {
    let store = store();
    let descriptor = descriptor(&[("A", "i-a")], &[]);
    let source = Environments::new(Some(Vec::new()));
    JOURNAL_READ_FAULT.set(true);

    let assessment = assessed(&store, &descriptor, Some(&source));

    assert_eq!(
        assessment.attention,
        Some(Attention {
            journal_unavailable: true,
            ..Attention::default()
        })
    );
    assert_eq!(assessment.fresh, []);
}

#[test]
fn unreadable_journal_rows_need_attention_without_an_interrupted_call() {
    let store = store();
    store.damaged_dispatch();
    let source = Environments::new(Some(Vec::new()));

    let assessment = assessed(&store, &descriptor(&[("A", "i-a")], &[]), Some(&source));

    assert_eq!(
        assessment.attention,
        Some(Attention {
            unreadable_rows: 1,
            ..Attention::default()
        })
    );
}

#[test]
fn unknown_environments_are_not_no_environments() {
    let store = store();
    let descriptor = descriptor(&[("A", "i-a")], &[]);
    let unknown = Attention {
        environments_unknown: true,
        ..Attention::default()
    };

    assert_eq!(assessed(&store, &descriptor, None).attention, Some(unknown));
    let cannot_tell = Environments::new(None);
    assert_eq!(
        assessed(&store, &descriptor, Some(&cannot_tell)).attention,
        Some(unknown)
    );
    let none = Environments::new(Some(Vec::new()));
    assert_eq!(assessed(&store, &descriptor, Some(&none)).attention, None);
}

#[test]
fn a_live_environment_is_named_as_not_read() {
    let store = store();
    store.dispatch("i-a", "A", "shell");
    let source = Environments::new(Some(vec![live()]));

    let assessment = assessed(
        &store,
        &descriptor(&[("A", "i-a")], &[("A", "shell")]),
        Some(&source),
    );

    assert!(assessment.fresh[0].text.contains("Gaps: not read."));
    assert_eq!(assessment.attention, None);
}

fn notice(id: &str, interruption: &str) -> CloudNotice {
    CloudNotice {
        notice_id: id.into(),
        interruption_id: interruption.into(),
        text: "notice".into(),
    }
}

/// The receipt row a host writes for `notice`.
fn row(notice: &CloudNotice) -> NoticeReceiptRow {
    NoticeReceiptRow {
        prompt_id: notice.notice_id.clone(),
        run_id: Some(RUN.into()),
        status: Some("delivered".into()),
        provenance_text: Some(
            serde_json::to_string(&HostInputProvenance::CloudRecoveryNotice {
                interruption_id: notice.interruption_id.clone(),
            })
            .unwrap(),
        ),
        text_empty: true,
        evidence_null: true,
    }
}

#[test]
fn only_a_whole_receipt_proves_an_adoption_and_any_other_row_holds_its_id() {
    type Change = fn(&mut NoticeReceiptRow);
    let damages: [(&str, Change); 10] = [
        ("unreadable provenance", |row| row.provenance_text = None),
        ("not JSON", |row| row.provenance_text = Some("{".into())),
        ("another kind", |row| {
            row.provenance_text = Some(r#"{"kind":"user"}"#.into());
        }),
        ("another interruption", |row| {
            row.provenance_text =
                Some(r#"{"kind":"cloud_recovery_notice","interruption_id":"other"}"#.into());
        }),
        ("another run", |row| row.run_id = Some("other".into())),
        ("unreadable run", |row| row.run_id = None),
        ("another status", |row| row.status = Some("accepted".into())),
        ("unreadable status", |row| row.status = None),
        ("a body", |row| row.text_empty = false),
        ("evidence", |row| row.evidence_null = false),
    ];
    let adopted = notice("cloud-recovery-a", "i-a");
    let fresh = notice("cloud-recovery-b", "i-b");

    let mut assessment = Assessment::default();
    let mut attention = Attention::default();
    classify(
        RUN,
        vec![
            adopted.clone(),
            fresh.clone(),
            notice("cloud-recovery-b", "i-c"),
        ],
        &[row(&adopted)],
        &mut assessment,
        &mut attention,
    );
    assert_eq!(assessment.fresh, [fresh]);
    assert_eq!(assessment.already_adopted, 1);
    assert_eq!(
        attention,
        Attention {
            duplicate_notices: 1,
            ..Attention::default()
        }
    );

    for (what, damage) in damages {
        let held = notice("cloud-recovery-a", "i-a");
        let mut damaged = row(&held);
        damage(&mut damaged);
        let mut assessment = Assessment::default();
        let mut attention = Attention::default();

        classify(RUN, vec![held], &[damaged], &mut assessment, &mut attention);

        assert_eq!(assessment, Assessment::default(), "{what}");
        assert_eq!(attention.occupied_receipts, 1, "{what}");
    }
}

#[test]
fn the_detail_names_every_finding_in_bounded_ascii_without_a_call_id() {
    let attention = Attention {
        journal_unavailable: true,
        unreadable_rows: u32::MAX,
        environments_unknown: true,
        report_incomplete: true,
        invalid_interruptions: u32::MAX,
        occupied_receipts: u32::MAX,
        duplicate_notices: u32::MAX,
        unsupported_platform: true,
    };

    let detail = attention.detail();

    assert!(detail.is_ascii() && detail.len() <= 1024, "{detail}");
    for finding in [
        "dispatch journal unavailable",
        "unreadable dispatch records: 4294967295",
        "environments unknown",
        "recovery report incomplete",
        "invalid interruption records",
        "notice receipt IDs occupied",
        "duplicate notice IDs",
        "not available on this platform",
    ] {
        assert!(detail.contains(finding), "{finding}: {detail}");
    }
    let store = store();
    let secret_call = "call-id-the-model-chose";
    let assessment = assessed(
        &store,
        &descriptor(&[(secret_call, "i-a")], &[(secret_call, "shell")]),
        None,
    );
    let detail = assessment.attention.unwrap().detail();
    assert!(!detail.contains(secret_call), "{detail}");
    assert_eq!(
        assessment.fresh[0].notice_id,
        notice_id(RUN, &InterruptionId::new("i-a").unwrap())
    );
}
