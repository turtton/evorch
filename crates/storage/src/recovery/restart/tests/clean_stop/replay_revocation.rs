use super::*;
use crate::resume_intent::ResumeIntentRecord;

const CHILD: &str = "EVORCH_CLEAN_REPLAY_REVOCATION_CHILD";
const DB: &str = "EVORCH_CLEAN_REPLAY_REVOCATION_DB";
const TEST: &str = "recovery::restart::tests::clean_stop::replay_revocation::writer_revocation_preserves_clean_siblings_and_reservations";

fn sample() -> String {
    ["fixture", "guard", "epoch", "transition", "only"].join("-")
}

#[test]
fn writer_revocation_preserves_clean_siblings_and_reservations() {
    let Some(mode) = std::env::var_os(CHILD) else {
        let dir = tempfile::tempdir().unwrap();
        for scenario in ["read", "negative", "prepared-before", "prepared-after"] {
            let path = dir.path().join(format!("{scenario}.db"));
            for stage in [
                if scenario.starts_with("prepared") {
                    "seed-prepared"
                } else {
                    "seed"
                },
                scenario,
            ] {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args(["--exact", TEST])
                    .env(CHILD, stage)
                    .env(DB, &path);
                if stage.starts_with("seed") {
                    child.env_remove("GH_TOKEN");
                } else {
                    child.env("GH_TOKEN", sample());
                }
                assert!(
                    child.status().expect("test child starts").success(),
                    "test child failed"
                );
            }
        }
        return;
    };
    let config = crate::StorageConfig {
        db_path: std::env::var_os(DB).unwrap().into(),
        ..Default::default()
    };
    let storage = crate::Storage::open(config.clone()).expect("test writer opens");
    let db = Database::open(&config).expect("migrated test database opens");
    if mode == "seed" || mode == "seed-prepared" {
        seed_cut(&db, &storage);
        let mut orphan = db.resume_intent("a").unwrap().unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&orphan.payload).unwrap();
        orphan.run_id = "unowned".into();
        value["run_id"] = "unowned".into();
        value["active"] = false.into();
        value["stop_reason"] = "operator_stopped".into();
        value["snapshot"] = serde_json::Value::Null;
        value["checkpoint"] = serde_json::Value::Null;
        orphan.payload = value.to_string();
        storage
            .handle()
            .save_resume_intent(orphan, None)
            .expect("old guard stores unowned stopped row");
        if mode == "seed-prepared" {
            storage
                .handle()
                .claim_recovery_manifest(RecoveryClaimRequest {
                    claim_id: "claim-a".into(),
                    manifest_id: "component/a".into(),
                    incarnations: vec![("a".into(), "new-a".into()), ("c".into(), "new-c".into())],
                })
                .expect("old guard prepares complete claim");
        }
        return;
    }
    let handle = storage.handle();
    let orphan = db.resume_intent("unowned").unwrap().unwrap();
    assert!(
        db.resume_intent_revision("unowned").unwrap() == Some(0),
        "unowned fixture starts at revision zero"
    );
    assert!(
        handle
            .revoke_unowned_resume_replay(crate::resume_intent::ReplayRevocation {
                expected: orphan.clone(),
                expected_revision: 0,
                wake: None,
            })
            .expect("first unowned detection commits"),
        "unowned replay is durably revoked"
    );
    let revoked = db.resume_intent("unowned").unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_str(&revoked.payload).unwrap();
    assert!(
        revoked.incarnation == orphan.incarnation
            && !revoked.payload.contains(&sample())
            && value["stop_reason"] == "operator_stopped"
            && value["replay_secret_detected"] == true
            && db.resume_intent_revision("unowned").unwrap() == Some(1),
        "unowned first detection preserves Stop and old identity"
    );
    assert!(
        handle
            .revoke_unowned_resume_replay(crate::resume_intent::ReplayRevocation {
                expected: revoked,
                expected_revision: 1,
                wake: None,
            })
            .expect("already revoked readback")
            && db.resume_intent_revision("unowned").unwrap() == Some(1),
        "repeated refusal is read-only"
    );
    let original = db.resume_intent("a").unwrap().unwrap();
    assert!(
        !crate::resume_intent::validate_replay(&original).unwrap(),
        "new process rejects original exact payload"
    );
    if mode == "prepared-before" || mode == "prepared-after" {
        let claim = db
            .recovery_claims()
            .unwrap()
            .into_iter()
            .find(|c| c.claim_id == "claim-a")
            .unwrap();
        assert!(
            db.resume_intent_revision("a").unwrap() == Some(1),
            "old Prepared has reserved revision"
        );
        let row = db.resume_intent("c").unwrap().unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&row.payload).unwrap();
        value["incarnation"] = "new-c".into();
        value["replay_secret_detected"] = false.into();
        let successor = ResumeIntentRecord {
            incarnation: "new-c".into(),
            payload: value.to_string(),
            ..row
        };
        let snapshots = db
            .recovery_manifests()
            .unwrap()
            .into_iter()
            .find(|m| m.manifest_id == "component/a")
            .unwrap()
            .record
            .unwrap()
            .members
            .into_iter()
            .map(|m| RecoverySnapshotExpectation {
                run_id: m.run_id,
                receipt: m.snapshot.unwrap(),
                config_json: "{}".into(),
            })
            .collect();
        let request = RecoveryActivationRequest {
            claim_id: claim.claim_id.clone(),
            intents: vec![successor],
            snapshots,
            reservation: crate::recovery::graph_control::ActivationControl::Automatic,
        };
        handle
            .inject_restart_write_fault(mode == "prepared-after")
            .expect("fault installed");
        assert!(
            handle.activate_recovery_claim(request.clone()).is_err(),
            "fault reports no ACK"
        );
        if mode == "prepared-before" {
            assert!(
                db.resume_intent("a").unwrap().as_ref() == Some(&original)
                    && db.resume_intent_revision("a").unwrap() == Some(1),
                "pre-commit rollback preserves exact original"
            );
            assert_pending_sibling(&db);
            assert!(
                db.observe_recovery_activation(&claim).unwrap()
                    == RecoveryActivationObservation::NotActivated,
                "pre-commit readback preserves original not-activated evidence"
            );
            handle
                .activate_recovery_claim(request)
                .expect("same authorized activation commits");
        }
        let row = db.resume_intent("a").unwrap().unwrap();
        assert!(
            row.incarnation == "old"
                && !row.payload.contains(&sample())
                && db.resume_intent_revision("a").unwrap() == Some(2),
            "first detection during activation has exact R plus one proof"
        );
        assert!(
            db.observe_recovery_activation(&claim).unwrap()
                == RecoveryActivationObservation::Activated,
            "uncertain mixed activation has coherent readback"
        );
        assert_pending_sibling(&db);
        return;
    }
    assert!(
        !handle
            .revoke_unowned_resume_replay(crate::resume_intent::ReplayRevocation {
                expected: original.clone(),
                expected_revision: 0,
                wake: None,
            })
            .expect("protected inspection"),
        "manual rejection never writes through clean publication fence"
    );
    assert!(
        db.resume_intent("a").unwrap().as_ref() == Some(&original),
        "protected row remains unchanged"
    );
    assert_pending_sibling(&db);
    let headers: Vec<_> = ["a", "b", "c", "d", "w", "l"]
        .into_iter()
        .map(|id| db.run_context(id).unwrap().unwrap())
        .collect();
    let claim = handle
        .claim_recovery_manifest(RecoveryClaimRequest {
            claim_id: "claim-a".into(),
            manifest_id: "component/a".into(),
            incarnations: vec![("a".into(), "new-a".into()), ("c".into(), "new-c".into())],
        })
        .expect("mixed claim commits");
    assert!(
        claim.state == RecoveryClaimState::Prepared,
        "mixed claim remains prepared"
    );
    assert_pending_sibling(&db);
    let rejected = db.resume_intent("a").unwrap().unwrap();
    let value: serde_json::Value = serde_json::from_str(&rejected.payload).unwrap();
    assert!(
        !rejected.payload.contains(&sample()),
        "revoked row has no sample"
    );
    assert!(
        rejected.incarnation == "old",
        "rejection keeps original incarnation"
    );
    assert!(
        db.resume_intent_revision("a").unwrap() == Some(1),
        "claim replacement advances exactly to reserved revision"
    );
    assert!(
        crate::recovery::revoked_projection(&value).unwrap(),
        "strict terminal projection"
    );
    let before = db.resume_intent("a").unwrap();
    handle
        .validate_recovery_claim(claim.claim_id.clone())
        .expect("prepared projection validates");
    handle
        .validate_recovery_claim(claim.claim_id.clone())
        .expect("prepared retry is read-only");
    assert!(
        db.resume_intent("a").unwrap() == before
            && db.resume_intent_revision("a").unwrap() == Some(1),
        "retry does not rewrite projection"
    );
    if mode == "negative" {
        db.conn.execute("UPDATE resume_intents SET payload=json_set(payload,'$.wait.kind','changed') WHERE run_id='a'", []).unwrap();
        let tx = db.restart_transaction("revocation").unwrap().unwrap();
        assert!(
            tx.phase == RestartPhase::Invalidated,
            "bare additional update still invalidates clean cut"
        );
        assert!(
            tx.components
                .iter()
                .find(|c| c.manifest_id == "component/b")
                .unwrap()
                .disposition
                == RestartDisposition::Quarantined,
            "negative control quarantines pending sibling"
        );
        return;
    }
    let graph = db.recovery_graph_cas("revocation", "component/w").unwrap();
    let thread = db
        .archived_waiting_thread("thread/w", "w")
        .unwrap()
        .unwrap();
    let tx = db.restart_transaction("revocation").unwrap().unwrap();
    handle
        .mutate_restart(
            "revocation".into(),
            Some(tx.revision),
            RestartMutation::RetainArchivedWaiting {
                graph: Box::new(graph.clone()),
                thread,
            },
        )
        .expect("archive disposition precedes revocation");
    let row = db.resume_intent("w").unwrap().unwrap();
    let payload: serde_json::Value = serde_json::from_str(&row.payload).unwrap();
    assert!(
        crate::recovery::revoked_projection(&payload).unwrap() && !row.payload.contains(&sample()),
        "archived root has terminal revocation"
    );
    assert!(
        db.resume_intent_revision("w").unwrap() == Some(1)
            && db.retained_archived_waiting(&graph).unwrap(),
        "archive readback proves exact unclaimed revision"
    );
    assert_pending_sibling(&db);
    let thread = db
        .archived_waiting_thread("thread/l", "l")
        .unwrap()
        .unwrap();
    db.conn
        .execute(
            "UPDATE threads SET archived=0,archive_revision=8 WHERE thread_id='thread/l'",
            [],
        )
        .unwrap();
    let (unarchived, _) = db
        .waiting_thread_identity("thread/l", "l")
        .unwrap()
        .unwrap();
    let before_late = db.resume_intent("l").unwrap().unwrap();
    let wake = ArchivedWaitingWake {
        receipt: ArchivedWaitingReceipt {
            thread,
            restart_id: "revocation".into(),
            capture_id: tx.metadata.capture_id.clone(),
            manifest_id: "component/l".into(),
        },
        unarchived,
        ledger: handle.observe_thread_ledger().unwrap(),
    };
    assert!(
        handle
            .revoke_unowned_resume_replay(crate::resume_intent::ReplayRevocation {
                expected: before_late,
                expected_revision: 0,
                wake: Some(wake),
            })
            .expect("delayed wake rejection commits"),
        "delayed wake uses original retained CAS"
    );
    let late = db.resume_intent("l").unwrap().unwrap();
    assert!(
        late.incarnation == "old"
            && !late.payload.contains(&sample())
            && db.resume_intent_revision("l").unwrap() == Some(1),
        "delayed wake does not activate or re-retain"
    );
    assert_pending_sibling(&db);
    let all = handle
        .claim_recovery_manifest(RecoveryClaimRequest {
            claim_id: "claim-d".into(),
            manifest_id: "component/d".into(),
            incarnations: vec![("d".into(), "new-d".into())],
        })
        .expect("all-rejected claim commits");
    assert!(
        matches!(all.state, RecoveryClaimState::Released { .. }),
        "all rejected releases without activation"
    );
    assert!(
        db.resume_intent_revision("d").unwrap() == Some(1),
        "release does not add a write"
    );
    assert_pending_sibling(&db);
    for (id, old) in ["a", "b", "c", "d", "w", "l"].into_iter().zip(headers) {
        assert!(
            db.run_context(id).unwrap().as_ref() == Some(&old),
            "snapshot and header are unchanged"
        );
    }
    let mut successor = db.resume_intent("c").unwrap().unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&successor.payload).unwrap();
    successor.incarnation = "new-c".into();
    value["incarnation"] = json!("new-c");
    value["replay_secret_detected"] = false.into();
    successor.payload = value.to_string();
    let snapshots = db
        .recovery_manifests()
        .unwrap()
        .into_iter()
        .find(|m| m.manifest_id == "component/a")
        .unwrap()
        .record
        .unwrap()
        .members
        .into_iter()
        .map(|m| RecoverySnapshotExpectation {
            run_id: m.run_id,
            receipt: m.snapshot.unwrap(),
            config_json: "{}".into(),
        })
        .collect();
    handle
        .activate_recovery_claim(RecoveryActivationRequest {
            reservation: crate::recovery::graph_control::ActivationControl::Automatic,
            claim_id: claim.claim_id.clone(),
            intents: vec![successor],
            snapshots,
        })
        .expect("healthy member activates independently");
    assert!(
        db.resume_intent_revision("a").unwrap() == Some(1),
        "activation does not rewrite reserved rejection"
    );
    assert!(
        db.resume_intent("a").unwrap() == before,
        "activation preserves rejection evidence"
    );
    assert!(
        db.observe_recovery_activation(&claim).unwrap() == RecoveryActivationObservation::Activated,
        "mixed ACK readback matches exact old rejection and successor"
    );
    assert_pending_sibling(&db);
    let healthy = handle
        .claim_recovery_manifest(RecoveryClaimRequest {
            claim_id: "claim-b".into(),
            manifest_id: "component/b".into(),
            incarnations: vec![("b".into(), "new-b".into())],
        })
        .expect("independent healthy sibling can claim");
    assert!(
        healthy.state == RecoveryClaimState::Prepared,
        "healthy sibling stays executable"
    );
}

fn assert_pending_sibling(db: &Database) {
    let tx = db.restart_transaction("revocation").unwrap().unwrap();
    assert!(
        tx.phase == RestartPhase::Adopted,
        "clean transaction remains adopted"
    );
    assert!(
        tx.components
            .iter()
            .find(|c| c.manifest_id == "component/b")
            .unwrap()
            .disposition
            == RestartDisposition::RetryPending,
        "independent sibling is still retry pending"
    );
}

fn seed_cut(db: &Database, storage: &crate::Storage) {
    let handle = storage.handle();
    let mut receipts = std::collections::BTreeMap::new();
    for root in ["w", "l"] {
        db.conn.execute(
            "INSERT INTO threads(thread_id,project_id,project_root,root_run_id,archived,archive_revision,source,created_at_ns,updated_at_ns)
             VALUES(?1,'p','/project',?2,1,7,'host',1,1)",
            params![format!("thread/{root}"), root],
        ).unwrap();
    }
    for id in ["a", "b", "c", "d", "w", "l"] {
        let snapshot = crate::RunContextRecord {
            run_id: id.into(),
            role: "Worker".into(),
            name: id.into(),
            parent_run_id: None,
            config_json: "{}".into(),
            messages_json: "[]".into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Checkpoint".into(),
            restorable: true,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        };
        let receipt = handle.upsert_run_context_receipt(&snapshot).unwrap();
        let payload = json!({
            "run_id":id, "incarnation":"old", "role":"Worker", "parent_run_id":null,
            "active":true, "stop_reason":null, "resume_requested":false,
            "tool_intent":[], "initial_input":null, "inputs":[],
            "snapshot":receipt, "checkpoint":{"snapshot":receipt, "boundary":"idle"},
            "provider_input":{"request":{"messages":[{"role":"assistant","content":if matches!(id, "a" | "d" | "w" | "l") { sample() } else { "healthy".into() }}]}},
            "wait":{"kind":"activity", "activity":"Idle"},
            "compactions":[], "responses_replay":{"floor":0, "binding":{"mode":"unbound"}},
            "route_pins":[], "boundary_pending":false
        });
        handle
            .save_resume_intent(
                ResumeIntentRecord {
                    run_id: id.into(),
                    incarnation: "old".into(),
                    payload: payload.to_string(),
                },
                None,
            )
            .expect("old process accepts artificial value");
        receipts.insert(id, receipt);
    }
    let tx = create_clean(db, "revocation", 1);
    let tx = apply(
        db,
        &tx,
        RestartMutation::BeginCleanCapture {
            expected: ["a", "b", "c", "d", "w", "l"]
                .into_iter()
                .map(|id| RestartExpectedMember {
                    snapshot: Some(receipts[id].clone()),
                    lane_id: None,
                    clean_snapshot_header_revision: crate::repo::run_messages::header_revision(
                        &db.conn, id,
                    )
                    .unwrap(),
                    ..expected(id)
                })
                .collect(),
            inventory: Inventory {
                members: ["a", "b", "c", "d", "w", "l"]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
                edges: vec![RecoveryEdge {
                    from: "a".into(),
                    to: "c".into(),
                    kind: "wait".into(),
                }],
                ..inventory()
            },
        },
    );
    let mut tx = tx;
    for (root, ids) in [
        ("a", vec!["a", "c"]),
        ("b", vec!["b"]),
        ("d", vec!["d"]),
        ("w", vec!["w"]),
        ("l", vec!["l"]),
    ] {
        let mut manifest = component(root);
        if root == "a" {
            manifest.edges = vec![RecoveryEdge {
                from: "a".into(),
                to: "c".into(),
                kind: "wait".into(),
            }];
        }
        manifest.members = ids
            .into_iter()
            .map(|id| RecoveryMemberRecord {
                run_id: id.into(),
                incarnation: "old".into(),
                intent_revision: 0,
                snapshot: Some(receipts[id].clone()),
                resume: true,
                record_json:
                    json!({"run_id":id, "old_incarnation":"old", "role":"Worker", "parent":null})
                        .to_string(),
            })
            .collect();
        tx = apply(db, &tx, RestartMutation::SaveComponent(manifest));
    }
    for id in ["a", "b", "c", "d", "w", "l"] {
        tx = apply(
            db,
            &tx,
            RestartMutation::CaptureTools {
                run_id: id.into(),
                incarnation: "old".into(),
                snapshot: tools::ToolSnapshot {
                    effective: vec![json!({"name":"fixture-tool"})],
                    builtins: metadata("revocation")
                        .old_builtin_tool_names
                        .iter()
                        .map(|n| json!({"name":n}))
                        .collect(),
                    stable_context: "test context".into(),
                },
            },
        );
    }
    let tx = apply(db, &tx, RestartMutation::Commit);
    let tx = seal_with(db, &tx, authority(), true).unwrap();
    let seal_digest = header(db, "revocation")
        .authority
        .unwrap()
        .seal_digest
        .unwrap();
    let tx = apply(
        db,
        &tx,
        RestartMutation::AdoptCleanStop {
            seal_digest,
            boot: boot(db, "config", 2),
        },
    );
    assert!(tx.phase == RestartPhase::Adopted, "old cut adopted");
    let graph = db.recovery_graph_cas("revocation", "component/l").unwrap();
    let thread = db
        .archived_waiting_thread("thread/l", "l")
        .unwrap()
        .unwrap();
    storage
        .handle()
        .mutate_restart(
            "revocation".into(),
            Some(tx.revision),
            RestartMutation::RetainArchivedWaiting {
                graph: Box::new(graph),
                thread,
            },
        )
        .expect("old guard retains waiting root without revocation");
}
