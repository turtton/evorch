use super::*;

fn archive_fixture(db: &Database) -> RestartTransaction {
    let thread = "thread/run";
    db.conn
        .execute(
            "INSERT INTO threads(thread_id,project_id,project_root,root_run_id,archived,archive_revision,source,created_at_ns,updated_at_ns) \
             VALUES(?1,'p','/project','run',1,7,'host',1,1)",
            [thread],
        )
        .unwrap();
    let snapshot = crate::RunContextRecord {
        run_id: "run".into(),
        role: "Worker".into(),
        name: "chat:Worker:thread/run".into(),
        parent_run_id: None,
        config_json: "{}".into(),
        messages_json: "[]".into(),
        checkpoints_json: "[]".into(),
        terminal_phase: "Checkpoint".into(),
        restorable: false,
        updated_at_ns: 1,
        host_inputs_json: "[]".into(),
    };
    let receipt = crate::repo::run_context::upsert(&db.conn, &snapshot).unwrap();
    let payload = json!({
        "run_id":"run","incarnation":"old","active":true,"stop_reason":null,
        "tool_intent":[],"initial_input":null,"inputs":[],"resume_requested":false,
        "checkpoint":{"boundary":"before_model_request","snapshot":receipt},
        "wait":{"kind":"activity","activity":"User"}
    });
    db.conn
        .execute(
            "INSERT INTO resume_intents(run_id,incarnation,payload) VALUES('run','old',?1)",
            [payload.to_string()],
        )
        .unwrap();
    let mut member = expected("run");
    member.snapshot = Some(receipt.clone());
    member.lane_id = None;
    let mut manifest = component("run");
    manifest.members[0].snapshot = Some(receipt);
    let tx = create(db);
    let tx = step(db, tx, RestartMutation::BeginCapture(vec![member]));
    let tx = step(db, tx, RestartMutation::SaveComponent(manifest));
    let tx = step(db, tx, RestartMutation::Commit);
    let tx = step(
        db,
        tx,
        RestartMutation::Arm {
            nonce_hash: "nonce".into(),
        },
    );
    let tx = step(db, tx, adopt());
    step(db, tx, RestartMutation::Ready { at_ms: 1 })
}

#[test]
fn archived_waiting_retention_is_read_back_after_a_lost_ack_and_retires_only_the_manifest() {
    let db = Database::open_in_memory().unwrap();
    let tx = archive_fixture(&db);
    let graph = db
        .recovery_graph_cas("restart", &tx.components[0].manifest_id)
        .unwrap();
    let thread = db
        .archived_waiting_thread("thread/run", "run")
        .unwrap()
        .unwrap();
    let before = db.resume_intent("run").unwrap();
    let snapshot = db.run_context("run").unwrap().unwrap();
    assert!(db.has_pending_adopted_restart().unwrap());
    let tx = lost_ack(&db, Some(tx.revision), || {
        RestartMutation::RetainArchivedWaiting {
            graph: Box::new(graph.clone()),
            thread: thread.clone(),
        }
    });
    assert!(db.retained_archived_waiting(&graph).unwrap());
    assert!(!db.has_pending_adopted_restart().unwrap());
    assert_eq!(tx.phase, RestartPhase::Completed);
    assert_eq!(
        tx.components[0].disposition,
        RestartDisposition::ArchivedWaiting
    );
    assert_eq!(tx.components[0].claim_id, None);
    assert_eq!(db.resume_intent("run").unwrap(), before);
    assert!(
        graph.manifest.members[0]
            .snapshot
            .as_ref()
            .unwrap()
            .matches(&snapshot)
    );
    assert!(
        graph.manifest.members[0]
            .snapshot
            .as_ref()
            .unwrap()
            .matches(&db.run_context("run").unwrap().unwrap())
    );
    crate::recovery::write(
        &db.conn,
        Write::Restart {
            id: "next".into(),
            expected_revision: None,
            mutation: RestartMutation::Create(Box::new(metadata("next"))),
        },
    )
    .unwrap();
}

#[test]
fn archived_waiting_retention_does_not_erase_pending_on_changes() {
    for change in ["unarchive", "new_root", "changed_intent"] {
        let db = Database::open_in_memory().unwrap();
        let tx = archive_fixture(&db);
        let graph = db
            .recovery_graph_cas("restart", &tx.components[0].manifest_id)
            .unwrap();
        let thread = db
            .archived_waiting_thread("thread/run", "run")
            .unwrap()
            .unwrap();
        db.conn
            .execute(
                match change {
                    "unarchive" => "UPDATE threads SET archived=0,archive_revision=8",
                    "new_root" => "UPDATE threads SET superseded=1",
                    "changed_intent" => "UPDATE resume_intents SET revision=revision+1",
                    _ => unreachable!(),
                },
                [],
            )
            .unwrap();
        assert!(
            submit(
                &db,
                Some(tx.revision),
                RestartMutation::RetainArchivedWaiting {
                    graph: Box::new(graph.clone()),
                    thread,
                }
            )
            .is_err(),
            "{change}"
        );
        assert!(!db.retained_archived_waiting(&graph).unwrap());
        assert!(db.has_pending_adopted_restart().unwrap(), "{change}");
        assert!(
            crate::recovery::write(
                &db.conn,
                Write::Restart {
                    id: "next".into(),
                    expected_revision: None,
                    mutation: RestartMutation::Create(Box::new(metadata("next"))),
                }
            )
            .is_err()
        );
    }
}
