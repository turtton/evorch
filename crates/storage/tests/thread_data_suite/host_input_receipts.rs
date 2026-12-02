//! Host input delivery receipts through the single-writer boundary.

use storage::{
    AssistantReferenceRow, Database, HostInputReceipt, HostInputStatus, HostInputTransition,
    HostInputWrite, ReviewEvidenceRow, RunContextRecord, Storage, StorageConfig, StorageError,
};

fn fixture() -> (tempfile::TempDir, Storage, Database, StorageConfig) {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("receipts.sqlite3"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let database = Database::open(&config).unwrap();
    (dir, storage, database, config)
}

fn receipt(id: &str, run: &str, status: HostInputStatus) -> HostInputReceipt {
    HostInputReceipt {
        provenance: storage::HostInputProvenance::User,
        prompt_id: id.into(),
        run_id: run.into(),
        root_run_id: run.into(),
        text: format!("message {id}"),
        status,
        reason: None,
        accepted_at_ns: 10,
        status_at_ns: 10,
        evidence_id: None,
    }
}

fn evidence(id: &str, run: &str, text: &str) -> ReviewEvidenceRow {
    ReviewEvidenceRow {
        id: id.into(),
        root_run_id: run.into(),
        target_run_id: run.into(),
        kind: "host_chat".into(),
        text: text.into(),
        in_reply_to_question_id: None,
        in_reply_to_title: None,
        reference_kind: None,
        reference_context: None,
        attachments: Vec::new(),
        created_at_ns: 1,
    }
}

fn context(run: &str, host_inputs: &str) -> RunContextRecord {
    RunContextRecord {
        run_id: run.into(),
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
    }
}

fn status(database: &Database, id: &str) -> Option<HostInputStatus> {
    database
        .host_input_receipts(&[id.to_string()])
        .unwrap()
        .first()
        .map(|receipt| receipt.status)
}

#[test]
fn provenance_snapshot_and_receipts_commit_or_roll_back_together() {
    use storage::thread_index::*;

    let (_dir, storage, database, _config) = fixture();
    let handle = storage.handle();
    let write = SnapshotWrite {
        record: context("run-bundle", r#"["prompt-bundle"]"#),
        expected_snapshot_revision: None,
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
                    origin: BlockOrigin::Native,
                    excluded_reason: None,
                }],
            }],
        },
    };
    let host_inputs = HostInputWrite {
        inserts: vec![receipt(
            "prompt-bundle",
            "run-bundle",
            HostInputStatus::Delivered,
        )],
        ..Default::default()
    };
    let (saved, _) = handle
        .save_snapshot_bundle_with_host_inputs(&write, &host_inputs)
        .unwrap();
    assert_eq!(
        status(&database, "prompt-bundle"),
        Some(HostInputStatus::Delivered)
    );
    assert_eq!(
        database
            .run_context("run-bundle")
            .unwrap()
            .unwrap()
            .host_inputs_json,
        r#"["prompt-bundle"]"#
    );
    let bundle = database.snapshot_bundle("run-bundle").unwrap().unwrap();
    assert_eq!(bundle.snapshot_revision, saved.snapshot_revision);
    assert_eq!(bundle.provenance.unwrap().status, write.status);
    let saved_messages = bundle.record.messages_json;

    // Duplicate receipt insertion fails after snapshot staging: neither the new
    // snapshot revision nor its sidecar may escape the transaction.
    let mut replacement = write.clone();
    replacement.expected_snapshot_revision = Some(saved.snapshot_revision);
    replacement.record.updated_at_ns += 1;
    replacement.record.messages_json = replacement.record.messages_json.replace("hi", "new");
    assert!(
        handle
            .save_snapshot_bundle_with_host_inputs(&replacement, &host_inputs)
            .is_err()
    );
    let bundle = database.snapshot_bundle("run-bundle").unwrap().unwrap();
    assert_eq!(bundle.snapshot_revision, saved.snapshot_revision);
    assert_eq!(bundle.record.messages_json, saved_messages);
    assert_eq!(
        status(&database, "prompt-bundle"),
        Some(HostInputStatus::Delivered)
    );
}

#[test]
fn accepted_input_commits_evidence_reference_and_receipt_together() {
    let (_dir, storage, database, _config) = fixture();
    let handle = storage.handle();
    handle
        .save_assistant_reference(&AssistantReferenceRow {
            reference_id: "reference".into(),
            source_run_id: "run-1".into(),
            turn_end: 1,
            text: "Proceed?".into(),
            consumed: false,
            created_at_ns: 1,
        })
        .unwrap();

    handle
        .append_host_input_accepted(
            &[evidence("e-1", "run-1", "yes")],
            &[],
            Some("reference"),
            &receipt("p-1", "run-1", HostInputStatus::Accepted),
        )
        .unwrap();

    assert_eq!(
        database.host_input_receipts_for_run("run-1").unwrap(),
        vec![receipt("p-1", "run-1", HostInputStatus::Accepted)]
    );
    assert_eq!(
        database.review_evidence_for_target("run-1").unwrap().len(),
        1
    );
    assert!(
        database
            .assistant_reference("reference")
            .unwrap()
            .unwrap()
            .consumed
    );
    assert_eq!(
        handle
            .host_input_receipts(&["p-1".into(), "missing".into()])
            .unwrap(),
        database.host_input_receipts(&["p-1".into()]).unwrap()
    );
}

#[test]
fn rejected_acceptance_leaves_neither_evidence_nor_receipt() {
    let (_dir, storage, database, _config) = fixture();
    let handle = storage.handle();
    let secret = format!("sk-{}", "a".repeat(32));
    // A secret in the receipt text fails the whole transaction.
    let mut secret_receipt = receipt("p-secret", "run-1", HostInputStatus::Accepted);
    secret_receipt.text = secret.clone();
    let error = handle
        .append_host_input_accepted(
            &[evidence("e-1", "run-1", "plain")],
            &[],
            None,
            &secret_receipt,
        )
        .unwrap_err();
    assert!(!error.to_string().contains(&secret));
    // So does oversized text, and a missing or already consumed reference.
    let mut oversized = receipt("p-big", "run-1", HostInputStatus::Accepted);
    oversized.text = "x".repeat(256 * 1024 + 1);
    assert!(
        handle
            .append_host_input_accepted(&[evidence("e-2", "run-1", "plain")], &[], None, &oversized)
            .is_err()
    );
    assert!(
        handle
            .append_host_input_accepted(
                &[evidence("e-3", "run-1", "plain")],
                &[],
                Some("missing-reference"),
                &receipt("p-ref", "run-1", HostInputStatus::Accepted),
            )
            .is_err()
    );
    assert!(
        database
            .host_input_receipts_for_run("run-1")
            .unwrap()
            .is_empty()
    );
    assert!(
        database
            .review_evidence_for_target("run-1")
            .unwrap()
            .is_empty()
    );

    // A duplicate submission ID keeps the first receipt and adds no evidence.
    handle
        .append_host_input_accepted(
            &[evidence("e-4", "run-1", "first")],
            &[],
            None,
            &receipt("p-1", "run-1", HostInputStatus::Accepted),
        )
        .unwrap();
    assert!(
        handle
            .append_host_input_accepted(
                &[evidence("e-5", "run-1", "second")],
                &[],
                None,
                &receipt("p-1", "run-2", HostInputStatus::Accepted),
            )
            .is_err()
    );
    let evidence = database.review_evidence_for_target("run-1").unwrap();
    assert_eq!(evidence.len(), 1);
    assert_eq!(evidence[0].text, "first");
    assert_eq!(
        database.host_input_receipts(&["p-1".into()]).unwrap()[0].run_id,
        "run-1"
    );
}

#[test]
fn closed_writer_rejects_acceptance_without_writing() {
    let (_dir, storage, database, _config) = fixture();
    let handle = storage.handle();
    storage.close();
    assert_eq!(
        handle.append_host_input_accepted(
            &[evidence("e-1", "run-1", "plain")],
            &[],
            None,
            &receipt("p-1", "run-1", HostInputStatus::Accepted),
        ),
        Err(StorageError::WriterClosed)
    );
    assert!(
        database
            .host_input_receipts_for_run("run-1")
            .unwrap()
            .is_empty()
    );
    assert!(
        database
            .review_evidence_for_target("run-1")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn snapshot_moves_only_accepted_receipts_and_round_trips_host_inputs() {
    let (_dir, storage, database, _config) = fixture();
    let handle = storage.handle();
    for id in ["p-1", "p-2", "p-3"] {
        handle
            .append_host_input_accepted(
                &[],
                &[],
                None,
                &receipt(id, "run-1", HostInputStatus::Accepted),
            )
            .unwrap();
    }
    // An empty list stays empty.
    let (_, applied) = handle
        .upsert_run_context_with_receipts(&context("run-1", "[]"), &HostInputWrite::default())
        .unwrap();
    assert!(applied.is_empty());
    assert_eq!(
        database
            .run_context("run-1")
            .unwrap()
            .unwrap()
            .host_inputs_json,
        "[]"
    );

    // Delivered and dropped commit with the snapshot; an unknown ID is ignored.
    let write = HostInputWrite {
        transitions: vec![
            HostInputTransition::new("p-1", HostInputStatus::Delivered, None),
            HostInputTransition::new("p-2", HostInputStatus::Dropped, Some("run_ended")),
            HostInputTransition::new("missing", HostInputStatus::Delivered, None),
        ],
        ..Default::default()
    };
    let (_, applied) = handle
        .upsert_run_context_with_receipts(&context("run-1", r#"["p-1","p-1",""]"#), &write)
        .unwrap();
    assert_eq!(applied, write.transitions[..2].to_vec());
    // Duplicate and empty IDs are normalized away.
    assert_eq!(
        database
            .run_context("run-1")
            .unwrap()
            .unwrap()
            .host_inputs_json,
        r#"["p-1"]"#
    );
    assert_eq!(status(&database, "p-1"), Some(HostInputStatus::Delivered));
    let dropped = &database.host_input_receipts(&["p-2".into()]).unwrap()[0];
    assert_eq!(
        (dropped.status, dropped.reason.as_deref()),
        (HostInputStatus::Dropped, Some("run_ended"))
    );

    // A final state never changes, and repeating a transition is a no-op.
    let again = HostInputWrite {
        transitions: vec![
            HostInputTransition::new("p-1", HostInputStatus::Delivered, None),
            HostInputTransition::new("p-2", HostInputStatus::Delivered, None),
            HostInputTransition::new("p-3", HostInputStatus::Delivered, None),
        ],
        ..Default::default()
    };
    let (_, applied) = handle
        .upsert_run_context_with_receipts(&context("run-1", r#"["p-1","p-3"]"#), &again)
        .unwrap();
    assert_eq!(applied, vec![again.transitions[2].clone()]);
    assert_eq!(status(&database, "p-2"), Some(HostInputStatus::Dropped));
    assert_eq!(
        database
            .run_context("run-1")
            .unwrap()
            .unwrap()
            .host_inputs_json,
        r#"["p-1","p-3"]"#
    );
}

#[test]
fn failed_snapshot_rolls_back_its_receipt_changes() {
    let (_dir, storage, database, _config) = fixture();
    let handle = storage.handle();
    handle
        .append_host_input_accepted(
            &[],
            &[],
            None,
            &receipt("p-1", "run-1", HostInputStatus::Accepted),
        )
        .unwrap();
    let write = HostInputWrite {
        transitions: vec![HostInputTransition::new(
            "p-1",
            HostInputStatus::Delivered,
            None,
        )],
        ..Default::default()
    };
    // Malformed host inputs and a duplicate insert both fail the transaction.
    assert!(
        handle
            .upsert_run_context_with_receipts(&context("run-1", "not json"), &write)
            .is_err()
    );
    let duplicate = HostInputWrite {
        inserts: vec![receipt("p-1", "run-1", HostInputStatus::Delivered)],
        ..write.clone()
    };
    assert!(
        handle
            .upsert_run_context_with_receipts(&context("run-1", r#"["p-1"]"#), &duplicate)
            .is_err()
    );
    assert_eq!(status(&database, "p-1"), Some(HostInputStatus::Accepted));
    assert!(database.run_context("run-1").unwrap().is_none());
}

#[test]
fn restore_reconciles_leftovers_and_inserts_the_new_prompt_as_delivered() {
    let (_dir, storage, database, _config) = fixture();
    let handle = storage.handle();
    for (id, run) in [
        ("left", "run-1"),
        ("held", "run-1"),
        ("lost", "run-1"),
        ("other", "run-2"),
    ] {
        handle
            .append_host_input_accepted(
                &[],
                &[],
                None,
                &receipt(id, run, HostInputStatus::Accepted),
            )
            .unwrap();
    }
    handle
        .upsert_run_context_with_receipts(
            &context("run-1", r#"["held","lost"]"#),
            &HostInputWrite {
                transitions: vec![
                    HostInputTransition::new("held", HostInputStatus::Delivered, None),
                    HostInputTransition::new("lost", HostInputStatus::Delivered, None),
                ],
                ..Default::default()
            },
        )
        .unwrap();

    // The restored snapshot holds "held" and the new prompt, but not "lost".
    let write = HostInputWrite {
        inserts: vec![receipt("new", "run-1", HostInputStatus::Delivered)],
        reconcile_reason: Some("restored".into()),
        ..Default::default()
    };
    let applied = handle
        .upsert_run_context_with_evidence_and_host_inputs(
            &context("run-1", r#"["held","new"]"#),
            &[evidence("e-new", "run-1", "message new")],
            &[],
            None,
            &write,
        )
        .unwrap();

    let mut changed: Vec<_> = applied.iter().map(|t| t.prompt_id.as_str()).collect();
    changed.sort_unstable();
    assert_eq!(changed, ["left", "lost"]);
    assert_eq!(status(&database, "left"), Some(HostInputStatus::Unknown));
    assert_eq!(status(&database, "lost"), Some(HostInputStatus::Unknown));
    assert_eq!(status(&database, "held"), Some(HostInputStatus::Delivered));
    assert_eq!(status(&database, "new"), Some(HostInputStatus::Delivered));
    assert_eq!(status(&database, "other"), Some(HostInputStatus::Accepted));
    assert_eq!(
        database.review_evidence_for_target("run-1").unwrap().len(),
        1
    );
}

#[test]
fn marking_unknown_changes_only_accepted_receipts_of_the_run() {
    let (_dir, storage, database, _config) = fixture();
    let handle = storage.handle();
    for (id, run) in [("a", "run-1"), ("b", "run-1"), ("c", "run-2")] {
        handle
            .append_host_input_accepted(
                &[],
                &[],
                None,
                &receipt(id, run, HostInputStatus::Accepted),
            )
            .unwrap();
    }
    handle
        .transition_host_inputs(&[HostInputTransition::new(
            "b",
            HostInputStatus::Dropped,
            Some("spawn_failed"),
        )])
        .unwrap();
    assert_eq!(
        handle
            .mark_host_inputs_unknown("run-1", "run_panicked")
            .unwrap(),
        vec!["a".to_string()]
    );
    let a = &database.host_input_receipts(&["a".into()]).unwrap()[0];
    assert_eq!(
        (a.status, a.reason.as_deref()),
        (HostInputStatus::Unknown, Some("run_panicked"))
    );
    assert_eq!(status(&database, "b"), Some(HostInputStatus::Dropped));
    assert_eq!(status(&database, "c"), Some(HostInputStatus::Accepted));
    // Receipts never move back to accepted.
    assert!(
        handle
            .transition_host_inputs(&[HostInputTransition::new(
                "c",
                HostInputStatus::Accepted,
                None
            )])
            .is_err()
    );
}

#[test]
fn withdrawn_is_terminal_and_survives_reopen_and_reconciliation() {
    let (_dir, storage, database, config) = fixture();
    let handle = storage.handle();
    handle
        .append_host_input_accepted(
            &[],
            &[],
            None,
            &receipt("withdraw", "run-1", HostInputStatus::Accepted),
        )
        .unwrap();
    let withdrawn = HostInputTransition::new("withdraw", HostInputStatus::Withdrawn, None);
    assert_eq!(
        handle
            .transition_host_inputs(std::slice::from_ref(&withdrawn))
            .unwrap(),
        [withdrawn]
    );
    assert_eq!(
        status(&database, "withdraw"),
        Some(HostInputStatus::Withdrawn)
    );
    assert!(
        handle
            .transition_host_inputs(&[HostInputTransition::new(
                "withdraw",
                HostInputStatus::Delivered,
                None
            )])
            .unwrap()
            .is_empty()
    );
    let write = HostInputWrite {
        reconcile_reason: Some("restored".into()),
        ..Default::default()
    };
    handle
        .upsert_run_context_with_receipts(&context("run-1", "[]"), &write)
        .unwrap();
    drop(database);
    drop(handle);
    drop(storage);
    let reopened = Database::open(&config).unwrap();
    assert_eq!(
        status(&reopened, "withdraw"),
        Some(HostInputStatus::Withdrawn)
    );
}

#[test]
fn origins_report_the_words_and_skill_names_each_submission_recorded() {
    let (_dir, storage, database, _config) = fixture();
    let handle = storage.handle();
    let mut with_skills = evidence("evidence-skills", "run-origin", "use @a and @b");
    with_skills.attachments = ["a", "b"]
        .into_iter()
        .map(|name| storage::EvidenceAttachment {
            name: name.into(),
            scope: "user".into(),
            body: format!("{name} steps"),
        })
        .collect();
    let mut first = receipt("prompt-skills", "run-origin", HostInputStatus::Accepted);
    first.text = "use @a and @b".into();
    first.evidence_id = Some(with_skills.id.clone());
    handle
        .append_host_input_accepted(&[with_skills], &[], None, &first)
        .unwrap();
    let plain = evidence("evidence-plain", "run-origin", "plain words");
    let mut second = receipt("prompt-plain", "run-origin", HostInputStatus::Accepted);
    second.text = "plain words".into();
    second.evidence_id = Some(plain.id.clone());
    handle
        .append_host_input_accepted(&[plain], &[], None, &second)
        .unwrap();
    // A receipt that names no evidence has no skills.
    let bare = receipt("prompt-bare", "run-origin", HostInputStatus::Accepted);
    handle
        .append_host_input_accepted(&[], &[], None, &bare)
        .unwrap();

    let ids = [
        "prompt-bare".to_owned(),
        "missing".to_owned(),
        "prompt-skills".to_owned(),
        "prompt-plain".to_owned(),
    ];
    let origins = database.host_input_origins(&ids).unwrap();
    let summary: Vec<_> = origins
        .iter()
        .map(|origin| {
            (
                origin.prompt_id.as_str(),
                origin.text.as_str(),
                origin.skills.clone(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("prompt-bare", "message prompt-bare", Vec::<String>::new()),
            (
                "prompt-skills",
                "use @a and @b",
                vec!["a".to_owned(), "b".to_owned()]
            ),
            ("prompt-plain", "plain words", Vec::new()),
        ]
    );
}

#[test]
fn one_unreadable_record_does_not_hide_the_others() {
    let (dir, storage, _database, config) = fixture();
    let handle = storage.handle();
    let good = {
        let mut row = evidence("evidence-good", "run-bad", "good words");
        row.attachments = vec![storage::EvidenceAttachment {
            name: "kept".into(),
            scope: "user".into(),
            body: "x".repeat(64 * 1024),
        }];
        row
    };
    let broken = evidence("evidence-broken", "run-bad", "broken words");
    for (row, id) in [(good, "prompt-good"), (broken, "prompt-broken")] {
        let mut receipt = receipt(id, "run-bad", HostInputStatus::Accepted);
        receipt.evidence_id = Some(row.id.clone());
        handle
            .append_host_input_accepted(&[row], &[], None, &receipt)
            .unwrap();
    }
    // A receipt whose evidence row never arrived.
    let mut orphan = receipt("prompt-orphan", "run-bad", HostInputStatus::Accepted);
    orphan.evidence_id = Some("no-such-evidence".into());
    handle
        .append_host_input_accepted(&[], &[], None, &orphan)
        .unwrap();
    storage.close();
    let connection = rusqlite::Connection::open(dir.path().join("receipts.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE review_evidence SET attachments_json = '{not json' WHERE id = 'evidence-broken'",
            [],
        )
        .unwrap();
    drop(connection);

    let database = Database::open(&config).unwrap();
    let ids = [
        "prompt-good".to_owned(),
        "prompt-broken".to_owned(),
        "prompt-orphan".to_owned(),
    ];
    let origins = database.host_input_origins(&ids).unwrap();
    assert_eq!(origins.len(), 3);
    assert_eq!(origins[0].skills, ["kept"]);
    assert_eq!(origins[0].unreadable, None);
    for broken in &origins[1..] {
        assert!(broken.skills.is_empty());
        assert!(broken.unreadable.is_some(), "{broken:?}");
    }
    assert_eq!(origins[1].text, "message prompt-broken");
}

#[test]
fn attachment_acceptances_keep_their_sequence_across_a_reopen() {
    let (_dir, storage, _database, config) = fixture();
    let handle = storage.handle();
    let skills = |body: &str| {
        let mut row = evidence(&format!("evidence-{body}"), "run-seq", "use @demo");
        row.attachments = vec![storage::EvidenceAttachment {
            name: "demo".into(),
            scope: "user".into(),
            body: body.into(),
        }];
        row
    };
    // The same evidence twice around another, with the clock running backwards.
    for (index, body) in ["first", "second", "first"].into_iter().enumerate() {
        let row = skills(body);
        let mut receipt = receipt(
            &format!("prompt-{index}"),
            "run-seq",
            HostInputStatus::Accepted,
        );
        receipt.evidence_id = Some(row.id.clone());
        receipt.accepted_at_ns = 100 - i64::try_from(index).unwrap();
        handle
            .append_host_input_accepted(&[row], &[], None, &receipt)
            .unwrap();
    }
    storage.close();
    let reopened = Database::open(&config).unwrap();
    let bodies: Vec<_> = reopened
        .review_attachment_acceptances_for_lineage(&["run-seq".to_owned()])
        .unwrap()
        .into_iter()
        .map(|row| row.attachments[0].body.clone())
        .collect();
    assert_eq!(bodies, ["first", "second", "first"]);
    // A later acceptance after the reopen continues the sequence.
    let storage = Storage::open(config.clone()).unwrap();
    let row = skills("third");
    let mut later = receipt("prompt-3", "run-seq", HostInputStatus::Accepted);
    later.evidence_id = Some(row.id.clone());
    later.accepted_at_ns = 1;
    storage
        .handle()
        .append_host_input_accepted(&[row], &[], None, &later)
        .unwrap();
    let bodies: Vec<_> = Database::open(&config)
        .unwrap()
        .review_attachment_acceptances_for_lineage(&["run-seq".to_owned()])
        .unwrap()
        .into_iter()
        .map(|row| row.attachments[0].body.clone())
        .collect();
    assert_eq!(bodies, ["first", "second", "first", "third"]);
}

#[test]
fn attachments_of_the_wrong_shape_are_unreadable_one_by_one() {
    let (dir, storage, _database, config) = fixture();
    let handle = storage.handle();
    let mut good = evidence("evidence-shape-good", "run-shape", "good words");
    good.attachments = vec![storage::EvidenceAttachment {
        name: "kept".into(),
        scope: "user".into(),
        body: "steps".into(),
    }];
    let shapes = [
        ("not-an-object", r#"["not-an-object"]"#),
        ("root-object", r#"{"name":"demo"}"#),
        ("name-number", r#"[{"name":3}]"#),
        ("no-name", r#"[{"body":"x"}]"#),
        ("null-root", "null"),
        ("mixed", r#"[{"name":"fine"},7]"#),
    ];
    let mut rows = vec![("prompt-good".to_owned(), good)];
    rows.extend(shapes.iter().map(|(label, _)| {
        (
            format!("prompt-{label}"),
            evidence(&format!("evidence-{label}"), "run-shape", label),
        )
    }));
    for (prompt, row) in &rows {
        let mut receipt = receipt(prompt, "run-shape", HostInputStatus::Accepted);
        receipt.evidence_id = Some(row.id.clone());
        handle
            .append_host_input_accepted(std::slice::from_ref(row), &[], None, &receipt)
            .unwrap();
    }
    storage.close();
    let connection = rusqlite::Connection::open(dir.path().join("receipts.sqlite3")).unwrap();
    for (label, json) in shapes {
        connection
            .execute(
                "UPDATE review_evidence SET attachments_json = ?1 WHERE id = ?2",
                rusqlite::params![json, format!("evidence-{label}")],
            )
            .unwrap();
    }
    drop(connection);

    let ids: Vec<_> = rows.iter().map(|(prompt, _)| prompt.clone()).collect();
    let origins = Database::open(&config)
        .unwrap()
        .host_input_origins(&ids)
        .unwrap();
    assert_eq!(origins.len(), rows.len());
    assert_eq!(origins[0].skills, ["kept"]);
    assert_eq!(origins[0].unreadable, None);
    for origin in &origins[1..] {
        assert!(origin.skills.is_empty(), "{origin:?}");
        assert!(origin.unreadable.is_some(), "{origin:?}");
    }
}

struct Gate(
    std::sync::atomic::AtomicBool,
    std::sync::atomic::AtomicUsize,
);

impl storage::thread_index::SnapshotCommitGate for Gate {
    fn permit_commit(&self) -> bool {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

// Given: a snapshot with a receipt whose gate refuses at the last step
// When: it is saved / Then: nothing of it is stored, and a permitting gate stores it all
#[test]
fn a_declined_commit_gate_rolls_the_whole_snapshot_back() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use storage::thread_index::*;

    let (_dir, storage, database, _config) = fixture();
    let handle = storage.handle();
    let write = SnapshotWrite {
        record: context("run-gated", r#"["prompt-gated"]"#),
        expected_snapshot_revision: None,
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
                    origin: BlockOrigin::Native,
                    excluded_reason: None,
                }],
            }],
        },
    };
    let host_inputs = HostInputWrite {
        inserts: vec![receipt(
            "prompt-gated",
            "run-gated",
            HostInputStatus::Delivered,
        )],
        ..Default::default()
    };
    let gate = Arc::new(Gate(AtomicBool::new(false), AtomicUsize::new(0)));

    let declined =
        handle.save_snapshot_bundle_with_host_inputs_gated(&write, &host_inputs, gate.clone());

    assert!(matches!(declined, Err(SnapshotApiError::CommitDeclined)));
    assert_eq!(gate.1.load(Ordering::SeqCst), 1);
    assert!(database.snapshot_bundle("run-gated").unwrap().is_none());
    assert_eq!(status(&database, "prompt-gated"), None);

    gate.0.store(true, Ordering::SeqCst);
    handle
        .save_snapshot_bundle_with_host_inputs_gated(&write, &host_inputs, gate.clone())
        .unwrap();

    assert_eq!(gate.1.load(Ordering::SeqCst), 2);
    assert!(database.snapshot_bundle("run-gated").unwrap().is_some());
    assert_eq!(
        status(&database, "prompt-gated"),
        Some(HostInputStatus::Delivered)
    );
}
