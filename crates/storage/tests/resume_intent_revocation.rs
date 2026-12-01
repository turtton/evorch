use serde_json::{Value, json};
use storage::{
    Database, Storage, StorageConfig, StorageError,
    resume_intent::{ResumeIntentRecord, ResumeIntentWriteOutcome},
};

const CHILD: &str = "EVORCH_LIVE_REPLAY_REVOCATION_CHILD";

#[test]
fn legacy_missing_flag_is_false_but_malformed_flag_is_rejected() {
    let row = record();
    let mut value: Value = serde_json::from_str(&row.payload).expect("fixture decodes");
    assert!(
        storage::resume_intent::replay_secret_detected(&value).ok() == Some(false),
        "missing legacy flag is not revocation"
    );
    value["replay_secret_detected"] = json!("invalid");
    assert!(
        storage::resume_intent::replay_secret_detected(&value).is_err(),
        "invalid type is not a legacy default"
    );
    let directory = tempfile::tempdir().expect("temporary directory");
    let storage = Storage::open(StorageConfig {
        db_path: directory.path().join("invalid.db"),
        ..Default::default()
    })
    .expect("writer opens");
    assert!(
        matches!(
            storage.handle().save_resume_intent(
                ResumeIntentRecord {
                    payload: value.to_string(),
                    ..row
                },
                None
            ),
            Err(StorageError::Serialization(_))
        ),
        "writer rejects malformed flag"
    );
}

fn record() -> ResumeIntentRecord {
    ResumeIntentRecord {
        run_id: "live".into(), incarnation:"current".into(),
        payload: json!({
            "run_id":"live", "incarnation":"current", "role":"Worker", "parent_run_id":null,
            "active":true, "stop_reason":null, "resume_requested":false,
            "initial_input":{"id":"initial","text":"pending"},
            "inputs":[{"id":"second","text":"second"},{"id":"third","text":"third"}],
            "snapshot":{"receipt":"latest"}, "tool_intent":[{"call_id":"effect","result_observed":false}],
            "wait":{"kind":"activity","activity":"Model"},
            "provider_input":null, "checkpoint":null, "compactions":[],
            "responses_replay":{"floor":0,"binding":{"mode":"unbound"}},
            "route_pins":[], "boundary_pending":false
        }).to_string(),
    }
}

#[test]
fn registered_writes_revoke_atomically_and_fail_closed_without_losing_evidence() {
    let sample = ["fixture", "registered", "writer", "guard", "only"].join("-");
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "registered_writes_revoke_atomically_and_fail_closed_without_losing_evidence",
            ])
            .env(CHILD, "1")
            .env("GH_TOKEN", &sample)
            .status()
            .expect("test child starts");
        assert!(status.success(), "test child failed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("test.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).expect("writer opens");
    let handle = storage.handle();
    let db = Database::open(&config).expect("database opens");
    let initial = record();
    handle
        .save_resume_intent(initial.clone(), None)
        .expect("initial admission succeeds");
    let mut candidate = initial.clone();
    let mut value: Value = serde_json::from_str(&candidate.payload).unwrap();
    value["provider_input"] =
        json!({"request":{"messages":[{"role":"assistant","content":sample}]}});
    value["snapshot"] = json!({"receipt":"newest"});
    candidate.payload = value.to_string();
    assert!(
        matches!(
            handle.save_resume_intent(candidate.clone(), Some("current".into())),
            Err(StorageError::ReplaySecretDetected { .. })
        ),
        "exact replay API still rejects"
    );
    let saved = handle
        .save_live_resume_intent(candidate.clone(), None)
        .expect("revocation commits");
    assert!(
        saved.replay_secret_detected && saved.outcome == ResumeIntentWriteOutcome::Saved,
        "revocation is an acknowledged success"
    );
    let revoked = db.resume_intent("live").unwrap().unwrap();
    let actual: Value = serde_json::from_str(&revoked.payload).unwrap();
    assert!(
        actual["active"] == true && actual["replay_secret_detected"] == true,
        "live remains active"
    );
    assert!(!revoked.payload.contains(&sample), "no sample persists");
    for field in ["snapshot", "tool_intent", "wait", "initial_input", "inputs"] {
        assert!(
            actual[field] == value[field],
            "latest evidence and input order retained"
        );
    }
    let saved = handle
        .save_live_resume_intent(initial.clone(), None)
        .expect("later update commits");
    assert!(saved.replay_secret_detected, "revocation is sticky");
    assert!(
        handle
            .save_resume_intent(initial, Some("current".into()))
            .is_err(),
        "exact API cannot clear revocation"
    );

    let before = db.resume_intent("live").unwrap();
    value["tool_intent"] = json!([{"call_id":sample}]);
    candidate.payload = value.to_string();
    assert!(
        matches!(
            handle.save_live_resume_intent(candidate, None),
            Err(StorageError::ReplaySecretDetected { .. })
        ),
        "rejected evidence is not removed to force success"
    );
    assert!(
        db.resume_intent("live").unwrap() == before,
        "failed replacement is atomic"
    );

    let sql = rusqlite::Connection::open(&config.db_path).unwrap();
    sql.execute_batch("CREATE TRIGGER fail_live BEFORE UPDATE ON resume_intents BEGIN SELECT RAISE(ABORT,'test write rejected'); END;").unwrap();
    let current = before.clone().unwrap();
    assert!(
        handle
            .save_live_resume_intent(current.clone(), None)
            .is_err(),
        "I/O failure is not successful revocation"
    );
    assert!(
        db.resume_intent("live").unwrap() == before,
        "failed writer leaves evidence intact"
    );
    sql.execute_batch("DROP TRIGGER fail_live;").unwrap();
    let mut retired = current.clone();
    let mut value: Value = serde_json::from_str(&retired.payload).unwrap();
    value["active"] = false.into();
    value["stop_reason"] = "operator_stopped".into();
    retired.payload = value.to_string();
    let saved = handle
        .save_live_resume_intent(retired, Some(true))
        .expect("retirement commits");
    assert!(
        saved.replay_secret_detected && saved.outcome == ResumeIntentWriteOutcome::Saved,
        "retirement preserves revocation"
    );
    let mut stale = current;
    stale.incarnation = "stale".into();
    assert!(
        matches!(
            handle.save_live_resume_intent(stale.clone(), None),
            Err(StorageError::StaleMutation)
        ),
        "stale live writer cannot dispatch"
    );
    let saved = handle
        .save_live_resume_intent(stale, Some(true))
        .expect("stale retirement observes successor");
    assert!(
        matches!(saved.outcome, ResumeIntentWriteOutcome::Replaced { .. }),
        "replacement is not permission to update successor"
    );
    drop(db);
    let reopened = Database::open(&config).unwrap();
    let row = reopened.resume_intent("live").unwrap().unwrap();
    assert!(
        !row.payload.contains(&sample),
        "reopened database has no sample"
    );
    let value: Value = serde_json::from_str(&row.payload).unwrap();
    assert!(
        value["stop_reason"] == "operator_stopped" && value["replay_secret_detected"] == true,
        "actual Stop reason and sticky revocation survive reopening"
    );
}

// Legacy writer entry points may receive a same-incarnation candidate copied
// before revocation. Reject it without clearing the durable sticky marker.
fn legacy_stale_candidate_is_rejected(stop: bool) {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("legacy.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).expect("legacy writer opens");
    let handle = storage.handle();
    let db = Database::open(&config).expect("legacy database opens");
    let mut marked = record();
    let mut value: Value = serde_json::from_str(&marked.payload).unwrap();
    value["replay_secret_detected"] = json!(true);
    marked.payload = value.to_string();
    handle
        .save_resume_intent(marked, None)
        .expect("marked row saves");
    let before = db
        .resume_intent("live")
        .unwrap()
        .expect("marked row exists");
    let revision = db.resume_intent_revision("live").unwrap();
    let mut stale = record();
    let mut value: Value = serde_json::from_str(&stale.payload).unwrap();
    value["active"] = json!(false);
    if stop {
        value["stop_reason"] = json!("operator_stopped");
    }
    stale.payload = value.to_string();
    let result = if stop {
        handle.stop_unregistered_resume_intent(stale)
    } else {
        handle.retire_resume_intent(stale)
    };
    let after = db
        .resume_intent("live")
        .unwrap()
        .expect("marked row remains");
    assert!(
        result.is_err(),
        "legacy writer accepted a stale unmarked candidate"
    );
    assert!(
        after.payload == before.payload && db.resume_intent_revision("live").unwrap() == revision,
        "legacy writer changed a revoked row"
    );
}

#[test]
fn legacy_retire_cannot_clear_revocation() {
    legacy_stale_candidate_is_rejected(false);
}

#[test]
fn legacy_unregistered_stop_cannot_clear_revocation() {
    legacy_stale_candidate_is_rejected(true);
}
