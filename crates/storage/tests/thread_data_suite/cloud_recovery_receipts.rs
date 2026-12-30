//! The cloud recovery notice receipt (ADR 0056 §10): the only durable proof that a notice
//! was taken into a run's history. It is bodiless host provenance, its damaged rows stay
//! isolated, and no human-input reader returns it.

use rusqlite::{Connection, params};
use storage::thread_index::*;
use storage::{
    CLOUD_RECOVERY_PREFIX, Database, HostInputProvenance, HostInputReceipt, HostInputStatus,
    HostInputWrite, NoticeReceiptRow, RunContextRecord, Storage, StorageConfig,
};

const RUN: &str = "run-cloud";
const NOTICE: &str = "cloud-recovery-notice-1";

struct Fixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    config: StorageConfig,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("cloud.sqlite3"),
            ..Default::default()
        };
        let storage = Storage::open(config.clone()).unwrap();
        Self {
            _dir: dir,
            storage,
            config,
        }
    }

    fn database(&self) -> Database {
        Database::open(&self.config).unwrap()
    }

    fn sql(&self) -> Connection {
        Connection::open(&self.config.db_path).unwrap()
    }

    /// A raw row whose columns are given as SQL expressions, to write what no API would.
    fn raw_row(&self, id: &str, run: &str, text: &str, evidence: &str, provenance: &str) {
        self.sql()
            .execute(
                &format!(
                    "INSERT INTO host_input_receipts(prompt_id,run_id,root_run_id,text,status,\
                         accepted_at_ns,status_at_ns,evidence_id,provenance_json) \
                     VALUES(?1,{run},'{RUN}',{text},'accepted',1,1,{evidence},{provenance})"
                ),
                params![id],
            )
            .unwrap();
    }

    fn statuses(&self, ids: &[&str]) -> Vec<String> {
        let connection = self.sql();
        ids.iter()
            .map(|id| {
                connection
                    .query_row(
                        "SELECT status FROM host_input_receipts WHERE prompt_id=?1",
                        [id],
                        |row| row.get(0),
                    )
                    .unwrap()
            })
            .collect()
    }

    fn lookup(&self, ids: &[&str]) -> Vec<NoticeReceiptRow> {
        self.storage
            .handle()
            .cloud_recovery_notice_receipts(ids.iter().map(|id| (*id).to_owned()).collect())
            .unwrap()
    }
}

fn notice(id: &str) -> HostInputReceipt {
    HostInputReceipt {
        provenance: HostInputProvenance::CloudRecoveryNotice {
            interruption_id: "interruption-1".into(),
        },
        prompt_id: id.into(),
        run_id: RUN.into(),
        root_run_id: RUN.into(),
        text: String::new(),
        status: HostInputStatus::Delivered,
        reason: None,
        accepted_at_ns: 5,
        status_at_ns: 5,
        evidence_id: None,
    }
}

fn user(id: &str, status: HostInputStatus) -> HostInputReceipt {
    HostInputReceipt {
        provenance: HostInputProvenance::User,
        text: format!("message {id}"),
        status,
        accepted_at_ns: 10,
        status_at_ns: 10,
        ..notice(id)
    }
}

fn snapshot(host_inputs: &str, expected_revision: Option<u64>) -> SnapshotWrite {
    SnapshotWrite {
        record: RunContextRecord {
            run_id: RUN.into(),
            role: "Worker".into(),
            name: "chat:Worker:t-1".into(),
            parent_run_id: None,
            config_json: "{}".into(),
            messages_json: r#"[{"role":"user","content":[{"type":"text","text":"hi"}]}]"#.into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Checkpoint".into(),
            restorable: true,
            updated_at_ns: 5,
            host_inputs_json: host_inputs.into(),
        },
        expected_snapshot_revision: expected_revision,
        binding: None,
        status: ProvenanceStatus::Verified {
            evidence: ProvenanceEvidence::CompletePositionMap,
        },
        map: ProvenanceMap {
            version: PROVENANCE_FORMAT_VERSION,
            raw_message_count: 1,
            checkpoint_count: 0,
            messages: vec![MessageProvenance {
                raw_index: 0,
                ordinal: 0,
                blocks: vec![BlockProvenance {
                    block_index: 0,
                    origin: BlockOrigin::CloudRecoveryNotice {
                        notice_id: NOTICE.into(),
                    },
                    excluded_reason: Some(ExcludedReason::GeneratedBoundary),
                }],
            }],
        },
    }
}

fn inserts(receipts: Vec<HostInputReceipt>) -> HostInputWrite {
    HostInputWrite {
        inserts: receipts,
        ..Default::default()
    }
}

#[test]
fn a_notice_receipt_is_a_delivered_bodiless_record_of_one_interruption() {
    let provenance = notice(NOTICE).provenance;
    let json = serde_json::to_value(&provenance).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"kind":"cloud_recovery_notice","interruption_id":"interruption-1"})
    );
    assert_eq!(
        serde_json::from_value::<HostInputProvenance>(json).unwrap(),
        provenance
    );
    notice(NOTICE).validate().unwrap();
    let mut longest = notice(NOTICE);
    longest.provenance = HostInputProvenance::CloudRecoveryNotice {
        interruption_id: "i".repeat(256),
    };
    longest.validate().unwrap();

    let with_interruption = |interruption_id: String| HostInputReceipt {
        provenance: HostInputProvenance::CloudRecoveryNotice { interruption_id },
        ..notice(NOTICE)
    };
    let rejected = [
        HostInputReceipt {
            text: "body".into(),
            ..notice(NOTICE)
        },
        HostInputReceipt {
            evidence_id: Some("evidence".into()),
            ..notice(NOTICE)
        },
        HostInputReceipt {
            status: HostInputStatus::Accepted,
            ..notice(NOTICE)
        },
        notice("notice-without-prefix"),
        with_interruption(String::new()),
        with_interruption("i".repeat(257)),
    ];
    for receipt in rejected {
        assert!(receipt.validate().is_err(), "{receipt:?}");
    }

    // The prefix is required of this kind only: an ID a local host chose keeps working.
    let prefixed = format!("{CLOUD_RECOVERY_PREFIX}x");
    let mut harness = notice(&prefixed);
    harness.provenance = HostInputProvenance::HarnessNotice {
        notification_id: "n".into(),
        destination_thread_id: "t".into(),
    };
    harness.validate().unwrap();
    let fixture = Fixture::new();
    fixture
        .storage
        .handle()
        .save_snapshot_bundle_with_host_inputs(
            &snapshot("[]", None),
            &inserts(vec![user(&prefixed, HostInputStatus::Delivered)]),
        )
        .unwrap();
}

#[test]
fn a_damaged_row_is_unreadable_on_its_own_and_never_fails_the_lookup() {
    let fixture = Fixture::new();
    fixture
        .storage
        .handle()
        .save_snapshot_bundle_with_host_inputs(
            &snapshot("[]", None),
            &inserts(vec![
                notice("cloud-recovery-good"),
                user("cloud-recovery-other-kind", HostInputStatus::Delivered),
            ]),
        )
        .unwrap();
    let good = r#"'{"kind":"cloud_recovery_notice","interruption_id":"interruption-1"}'"#;
    let run = format!("'{RUN}'");
    let invalid_utf8 = "CAST(x'fffe' AS TEXT)";
    fixture.raw_row("cloud-recovery-utf8", &run, "''", "NULL", invalid_utf8);
    fixture.raw_row("cloud-recovery-run", invalid_utf8, "''", "NULL", good);
    fixture.raw_row("cloud-recovery-json", &run, "''", "NULL", "'not json'");
    fixture.raw_row("cloud-recovery-blob", &run, "''", "NULL", "x'00'");
    fixture.raw_row("cloud-recovery-body", &run, "'typed words'", "NULL", good);
    fixture.raw_row("cloud-recovery-blob-text", &run, "x''", "NULL", good);
    fixture.raw_row("cloud-recovery-evidence", &run, "''", "'evidence'", good);

    let ids = [
        "cloud-recovery-utf8",
        "cloud-recovery-run",
        "cloud-recovery-missing",
        "cloud-recovery-json",
        "cloud-recovery-blob",
        "cloud-recovery-body",
        "cloud-recovery-blob-text",
        "cloud-recovery-evidence",
        "cloud-recovery-other-kind",
        "cloud-recovery-good",
    ];
    let rows = fixture.lookup(&ids);

    let stored = good.trim_matches('\'');
    let row = |id: &str, status: &str| NoticeReceiptRow {
        prompt_id: id.into(),
        run_id: Some(RUN.into()),
        status: Some(status.into()),
        provenance_text: Some(stored.into()),
        text_empty: true,
        evidence_null: true,
    };
    let damaged = |id: &str| row(id, "accepted");
    assert_eq!(
        rows,
        [
            NoticeReceiptRow {
                provenance_text: None,
                ..damaged("cloud-recovery-utf8")
            },
            NoticeReceiptRow {
                run_id: None,
                ..damaged("cloud-recovery-run")
            },
            NoticeReceiptRow {
                provenance_text: Some("not json".into()),
                ..damaged("cloud-recovery-json")
            },
            NoticeReceiptRow {
                provenance_text: None,
                ..damaged("cloud-recovery-blob")
            },
            NoticeReceiptRow {
                text_empty: false,
                ..damaged("cloud-recovery-body")
            },
            NoticeReceiptRow {
                text_empty: false,
                ..damaged("cloud-recovery-blob-text")
            },
            NoticeReceiptRow {
                evidence_null: false,
                ..damaged("cloud-recovery-evidence")
            },
            NoticeReceiptRow {
                provenance_text: Some(r#"{"kind":"user"}"#.into()),
                text_empty: false,
                ..row("cloud-recovery-other-kind", "delivered")
            },
            row("cloud-recovery-good", "delivered"),
        ]
    );
}

#[test]
fn damaged_provenance_does_not_fail_the_save_that_reconciles_and_adopts_a_notice() {
    let fixture = Fixture::new();
    let handle = fixture.storage.handle();
    let (saved, _) = handle
        .save_snapshot_bundle_with_host_inputs(
            &snapshot("[]", None),
            &inserts(vec![user("accepted", HostInputStatus::Accepted)]),
        )
        .unwrap();
    let run = format!("'{RUN}'");
    fixture.raw_row("broken-json", &run, "''", "NULL", "'{\"kind\":'");
    fixture.raw_row("broken-utf8", &run, "''", "NULL", "CAST(x'fffe' AS TEXT)");

    let (_, applied) = handle
        .save_snapshot_bundle_with_host_inputs(
            &snapshot(r#"["next"]"#, Some(saved.snapshot_revision)),
            &HostInputWrite {
                inserts: vec![user("next", HostInputStatus::Delivered), notice(NOTICE)],
                reconcile_reason: Some("restored".into()),
                ..Default::default()
            },
        )
        .unwrap();

    assert_eq!(
        applied
            .iter()
            .map(|transition| transition.prompt_id.as_str())
            .collect::<Vec<_>>(),
        ["accepted"]
    );
    assert_eq!(
        fixture.statuses(&["accepted", "broken-json", "broken-utf8", "next", NOTICE]),
        ["unknown", "accepted", "accepted", "delivered", "delivered"]
    );
}

#[test]
fn human_input_readers_and_reconciliation_leave_the_notice_receipt_alone() {
    let fixture = Fixture::new();
    let handle = fixture.storage.handle();
    // The notice is accepted first: it must not become the run's first human input.
    let write = snapshot(r#"["human"]"#, None);
    let (saved, _) = handle
        .save_snapshot_bundle_with_host_inputs(
            &write,
            &inserts(vec![
                notice(NOTICE),
                user("human", HostInputStatus::Delivered),
            ]),
        )
        .unwrap();
    let database = fixture.database();
    let stored = database.snapshot_bundle(RUN).unwrap().unwrap();
    assert_eq!(stored.provenance.unwrap().map, write.map);

    let ids = vec![NOTICE.to_owned(), "human".to_owned()];
    let for_run = database.host_input_receipts_for_run(RUN).unwrap();
    assert_eq!(for_run.len(), 1);
    assert_eq!(for_run[0].prompt_id, "human");
    let history = database.delivered_host_input_history(RUN).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].prompt_id, "human");
    assert!(history[0].first_in_run);
    let headers = database.delivered_host_input_headers().unwrap();
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].prompt_id, "human");
    assert!(headers[0].first_in_run);
    assert_eq!(
        database.delivered_host_input_texts(&ids).unwrap(),
        [("human".to_owned(), Some("message human".to_owned()))]
    );
    let headers = database.host_input_receipt_headers(RUN).unwrap();
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].prompt_id, "human");
    let lenient = database.host_input_receipt_headers_lenient(RUN).unwrap();
    assert_eq!((lenient.value, lenient.skipped), (headers, 0));
    // A lookup by ID stays the ordinary receipt read.
    assert_eq!(
        database.host_input_receipts(&ids[..1]).unwrap(),
        [notice(NOTICE)]
    );

    // A restore whose snapshot holds neither ID settles the human input only.
    handle
        .save_snapshot_bundle_with_host_inputs(
            &snapshot("[]", Some(saved.snapshot_revision)),
            &HostInputWrite {
                reconcile_reason: Some("restored".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        fixture.statuses(&[NOTICE, "human"]),
        ["delivered", "unknown"]
    );
}

#[test]
fn a_save_that_loses_its_revision_check_stores_no_notice_receipt() {
    let fixture = Fixture::new();
    let handle = fixture.storage.handle();
    let (saved, _) = handle
        .save_snapshot_bundle_with_host_inputs(&snapshot("[]", None), &Default::default())
        .unwrap();

    let stale = handle.save_snapshot_bundle_with_host_inputs(
        &snapshot("[]", Some(saved.snapshot_revision + 1)),
        &inserts(vec![notice(NOTICE)]),
    );

    assert!(
        matches!(stale, Err(SnapshotApiError::RevisionConflict)),
        "{stale:?}"
    );
    assert_eq!(fixture.lookup(&[NOTICE]), []);
}
