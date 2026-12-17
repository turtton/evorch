//! The record of how a conversation root began, written with the input that starts it.

use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use storage::thread_root_start::ThreadRootStart;
use storage::{
    Database, HeldGlobalAdmission, HostInputProvenance, HostInputReceipt, HostInputStatus,
    MutationAdmission, ReviewEvidenceRow, Storage, StorageConfig,
};

struct Held;
impl HeldGlobalAdmission for Held {}

fn fixture() -> (tempfile::TempDir, Storage, Database, StorageConfig) {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("starts.sqlite3"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let database = Database::open(&config).unwrap();
    (dir, storage, database, config)
}

fn receipt(run: &str) -> HostInputReceipt {
    HostInputReceipt {
        provenance: HostInputProvenance::User,
        prompt_id: format!("prompt-{run}"),
        run_id: run.into(),
        root_run_id: run.into(),
        text: "hello".into(),
        status: HostInputStatus::Accepted,
        reason: None,
        accepted_at_ns: 10,
        status_at_ns: 10,
        evidence_id: None,
    }
}

fn evidence(run: &str) -> ReviewEvidenceRow {
    ReviewEvidenceRow {
        id: format!("evidence-{run}"),
        root_run_id: run.into(),
        target_run_id: run.into(),
        kind: "initial_prompt".into(),
        text: "hello".into(),
        in_reply_to_question_id: None,
        in_reply_to_title: None,
        reference_kind: None,
        reference_context: None,
        attachments: Vec::new(),
        created_at_ns: 1,
    }
}

fn start(run: &str, thread: &str, generation: Option<&str>) -> ThreadRootStart {
    ThreadRootStart {
        run_id: run.into(),
        thread_id: thread.into(),
        intake_generation: generation.map(String::from),
        created_at_ns: 10,
    }
}

// Given: a first input of a new root, ordinary and intake
// When: it is accepted with its root start
// Then: the receipt, the evidence and the start are all there, and the start says which kind
#[test]
fn a_root_start_commits_with_its_input() {
    let (_dir, storage, database, _config) = fixture();
    let handle = storage.handle();
    handle
        .append_host_input_accepted_with_root_start(
            &Held,
            &[evidence("run-1")],
            &[],
            None,
            &receipt("run-1"),
            &start("run-1", "thread", None),
        )
        .unwrap();
    handle
        .append_host_input_accepted_with_root_start(
            &Held,
            &[evidence("run-2")],
            &[],
            None,
            &receipt("run-2"),
            &start("run-2", "thread", Some("i0000000000000001-1")),
        )
        .unwrap();
    let starts = database.thread_root_starts("thread").unwrap();
    assert_eq!(
        starts
            .iter()
            .map(|s| (s.run_id.as_str(), s.is_intake()))
            .collect::<Vec<_>>(),
        [("run-1", false), ("run-2", true)]
    );
    assert_eq!(
        database.host_input_receipts_for_run("run-2").unwrap().len(),
        1
    );
    assert_eq!(
        database.review_evidence_for_target("run-2").unwrap().len(),
        1
    );
    assert_eq!(
        database.thread_root_start("run-2").unwrap(),
        Some(starts[1].clone())
    );
    assert_eq!(database.thread_root_start("absent").unwrap(), None);
}

// Given: a thread whose deletion was already confirmed
// When: a first input is accepted for a new root of it
// Then: the whole transaction is refused, nothing is left of it, and the writer's admission is
//       told the persistence failed (kept for this run only)
#[test]
fn a_tombstoned_thread_refuses_the_start_and_the_input_with_it() {
    let (_dir, storage, database, config) = fixture();
    let handle = storage.handle();
    let scopes: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let failures: Arc<Mutex<u32>> = Arc::default();
    struct Probe(Arc<Mutex<u32>>);
    impl MutationAdmission for Probe {
        fn persistence_failed(&mut self) {
            *self.0.lock().unwrap() += 1;
        }
    }
    let (seen, failed) = (scopes.clone(), failures.clone());
    assert!(handle.install_request_admission(Arc::new(move |scope| {
        seen.lock().unwrap().push(scope);
        Box::new(Probe(failed.clone()))
    })));
    Connection::open(&config.db_path)
        .unwrap()
        .execute(
            "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('dead','f',1)",
            [],
        )
        .unwrap();

    let error = handle
        .append_host_input_accepted_with_root_start(
            &Held,
            &[evidence("run-1")],
            &[],
            None,
            &receipt("run-1"),
            &start("run-1", "dead", None),
        )
        .unwrap_err();

    assert!(error.to_string().contains("tombstoned"), "{error}");
    assert!(database.thread_root_starts("dead").unwrap().is_empty());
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
    assert_eq!(*scopes.lock().unwrap(), [Some("r:run-1".to_owned())]);
    assert_eq!(*failures.lock().unwrap(), 1);
}
