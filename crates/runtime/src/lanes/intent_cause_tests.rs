//! A run that ends because its durable intent could not be saved says why: the storage
//! error reaches the parent's failure notice and the lane's failure report.
use super::*;

const CAUSE: &str = "SQLite error: database or disk is full";

/// Makes the writes matched by `event` fail with a real SQLITE_FULL: the trigger inserts
/// into a table whose rowids are used up.
fn disk_full_on(f: &Fixture, event: &str) {
    rusqlite::Connection::open(f._dir.path().join("lanes.db"))
        .unwrap()
        .execute_batch(&format!(
            "CREATE TABLE full_probe(id INTEGER PRIMARY KEY AUTOINCREMENT);
             INSERT INTO full_probe(id) VALUES(9223372036854775807);
             CREATE TRIGGER disk_full BEFORE {event}
             BEGIN INSERT INTO full_probe(id) VALUES(NULL); END;"
        ))
        .unwrap();
}

/// The activity write that precedes a model request fails for every run but `spared`; the
/// writes after it succeed, so only the run's own memory of the failure refuses its tools.
fn fail_model_activity(f: &Fixture, spared: RunId) {
    disk_full_on(
        f,
        &format!(
            "UPDATE ON resume_intents
             WHEN OLD.run_id <> '{spared}'
               AND json_extract(OLD.payload, '$.wait.activity') IS NOT 'Model'
               AND json_extract(NEW.payload, '$.wait.activity') = 'Model'"
        ),
    );
}

fn delegate_call() -> String {
    r#"tool delegate {"target":{"role":"worker"},"prompt":"inner work"}"#.into()
}

fn children(f: &Fixture, parent: RunId) -> Vec<RunId> {
    f.runtime
        .list_agents()
        .into_iter()
        .filter(|agent| agent.parent_run_id == Some(parent))
        .map(|agent| agent.run_id)
        .collect()
}

fn saved_class(f: &Fixture, run: RunId) -> serde_json::Value {
    let record = storage::Database::open_read_only(&f._dir.path().join("lanes.db"))
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .unwrap();
    serde_json::from_str::<serde_json::Value>(&record.config_json).unwrap()["end_cause"]["class"]
        .clone()
}

fn failure_report(f: &Fixture, lane_id: &str) -> storage::lanes::LaneReport {
    let mut reports = f
        .storage
        .handle()
        .lane_reports(lane_id, 0, 10)
        .unwrap()
        .reports;
    assert_eq!(reports.len(), 1, "one failure report: {reports:?}");
    let report = reports.pop().unwrap();
    assert_eq!(
        (report.status, report.reason_code.as_deref()),
        (event_bus::LaneStatus::Failed, Some("runtime_failed"))
    );
    report
}

#[tokio::test]
async fn a_childs_failure_notice_names_the_storage_error_of_an_earlier_intent_write() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    fail_model_activity(&f, lead);

    f.runtime
        .send_message(
            lead,
            r#"tool delegate {"target":{"role":"worker"},"background":true,"prompt":"tool delegate {\"target\":{\"role\":\"worker\"},\"prompt\":\"inner work\"}"}"#.into(),
        )
        .unwrap();

    // The lead is woken by its child's end; each of its requests is followed by an event.
    let notice = loop {
        let found = f
            .model
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(run, _, _)| *run == lead.to_string())
            .flat_map(|(_, messages, _)| messages)
            .flat_map(|message| &message.content)
            .find_map(|block| match block {
                ContentBlock::Text { text } if text.contains("failed: ") => Some(text.clone()),
                _ => None,
            });
        if let Some(notice) = found {
            break notice;
        }
        f.events.recv().await.unwrap();
    };
    assert!(
        notice.contains(&format!(
            "failed: Cannot record tool intent before execution: \
             durable resume intent cannot be persisted: {CAUSE}"
        )),
        "{notice}"
    );
    let child = children(&f, lead);
    assert_eq!(child.len(), 1);
    assert!(children(&f, child[0]).is_empty(), "the tool was refused");
    assert_eq!(
        f.runtime.wait(child[0]).await.unwrap(),
        AgentRunPhase::Error
    );
    assert_eq!(saved_class(&f, child[0]), "storage_full");
    f.cancel(lead).await;
}

#[tokio::test]
async fn a_lane_failure_report_names_the_storage_error_of_an_earlier_intent_write() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.runtime.open_lane(lead, "sticky", brief()).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    fail_model_activity(&f, lead);

    f.runtime
        .send_message(lane.root_run_id, delegate_call())
        .unwrap();

    assert_eq!(
        f.runtime.wait(lane.root_run_id).await.unwrap(),
        AgentRunPhase::Error
    );
    let summary = failure_report(&f, &lane.lane_id).summary;
    assert!(summary.contains(CAUSE), "{summary}");
    assert!(
        children(&f, lane.root_run_id).is_empty(),
        "the tool was refused"
    );
    assert_eq!(saved_class(&f, lane.root_run_id), "storage_full");
    f.cancel(lead).await;
}

#[tokio::test]
async fn a_long_storage_error_with_a_credential_still_fits_the_lane_failure_report() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.runtime.open_lane(lead, "long", brief()).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    // Assembled here so that no credential-shaped literal sits in the source.
    let secret = format!("ghp_{}", "a1B2".repeat(9));
    let filler = "é".repeat(crate::lane_delivery::HARNESS_FAILURE_SUMMARY_MAX_BYTES);
    rusqlite::Connection::open(f._dir.path().join("lanes.db"))
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER refused BEFORE UPDATE ON resume_intents
             WHEN OLD.run_id = '{}'
               AND json_extract(OLD.payload, '$.wait.activity') IS NOT 'Model'
               AND json_extract(NEW.payload, '$.wait.activity') = 'Model'
             BEGIN SELECT RAISE(ABORT, 'write refused {secret}\n{filler}'); END;",
            lane.root_run_id
        ))
        .unwrap();

    f.runtime
        .send_message(lane.root_run_id, delegate_call())
        .unwrap();

    assert_eq!(
        f.runtime.wait(lane.root_run_id).await.unwrap(),
        AgentRunPhase::Error
    );
    let summary = failure_report(&f, &lane.lane_id).summary;
    assert!(summary.contains("write refused"), "{summary}");
    assert!(!summary.contains(&secret), "{summary}");
    assert!(!summary.contains(char::is_control), "{summary}");
    // One two-byte character short of the limit at most.
    assert!(
        (crate::lane_delivery::HARNESS_FAILURE_SUMMARY_MAX_BYTES - 1
            ..=crate::lane_delivery::HARNESS_FAILURE_SUMMARY_MAX_BYTES)
            .contains(&summary.len()),
        "{}",
        summary.len()
    );
    f.cancel(lead).await;
}

#[tokio::test]
async fn a_lane_failure_report_names_the_storage_error_of_the_tool_intent_write() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.runtime.open_lane(lead, "snapshot", brief()).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let db = f._dir.path().join("lanes.db");
    // Installed as the model answers with its call, so the intent snapshot is what fails.
    *f.model.before_list.lock().unwrap() = Some(Box::new(move || {
        rusqlite::Connection::open(db)
            .unwrap()
            .execute_batch(
                "CREATE TABLE full_probe(id INTEGER PRIMARY KEY AUTOINCREMENT);
                 INSERT INTO full_probe(id) VALUES(9223372036854775807);
                 CREATE TRIGGER disk_full BEFORE UPDATE ON run_contexts
                 BEGIN INSERT INTO full_probe(id) VALUES(NULL); END;",
            )
            .unwrap();
    }));

    f.runtime
        .send_message(lane.root_run_id, "list lanes".into())
        .unwrap();

    assert_eq!(
        f.runtime.wait(lane.root_run_id).await.unwrap(),
        AgentRunPhase::Error
    );
    let summary = failure_report(&f, &lane.lane_id).summary;
    assert!(summary.contains(CAUSE), "{summary}");
    f.cancel(lead).await;
}
