//! `lane_list` when a lane row cannot be decoded: the lead still gets the other lanes, a
//! bounded warning that names only what is safe to name, and nothing secret in a log.
use super::*;
use std::io::Write;

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);
impl Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Logs;
    fn make_writer(&'a self) -> Logs {
        self.clone()
    }
}
impl Logs {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

fn capture_logs() -> (Logs, tracing::subscriber::DefaultGuard) {
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    (logs, tracing::subscriber::set_default(subscriber))
}

fn secret_shaped() -> String {
    format!("sk-{}", "abcdefghijklmnopqrstuvwxyz0123456789")
}

impl Fixture {
    fn break_briefs(&self, lane_ids: &[&str]) {
        let conn = rusqlite::Connection::open(self._dir.path().join("lanes.db")).unwrap();
        for lane_id in lane_ids {
            conn.execute(
                "UPDATE lanes SET brief_json = ?2 WHERE lane_id = ?1",
                rusqlite::params![lane_id, format!("not json {}", secret_shaped())],
            )
            .unwrap();
        }
    }

    fn progress_epoch(&self, lane_id: &str) -> i64 {
        rusqlite::Connection::open(self._dir.path().join("lanes.db"))
            .unwrap()
            .query_row(
                "SELECT progress_epoch FROM lanes WHERE lane_id = ?1",
                [lane_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn unreadable_warnings(&mut self) -> Vec<event_bus::DiagnosticEvent> {
        self.events
            .drain_pending_snapshot()
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::Diagnostic(d) if d.code == LANE_RECORDS_UNREADABLE => Some(d),
                _ => None,
            })
            .collect()
    }
}

#[tokio::test]
async fn a_lane_that_cannot_be_decoded_is_named_and_the_others_are_listed() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    f.activity_time(100);
    let a = f.runtime.open_lane(lead, "a", brief()).unwrap();
    f.phase(a.root_run_id, AgentRunPhase::Waiting).await;
    f.activity_time(200);
    let b = f.runtime.open_lane(lead, "b", brief()).unwrap();
    f.phase(b.root_run_id, AgentRunPhase::Waiting).await;
    let healthy = f.list(lead).await;
    assert_eq!(healthy["items"].as_array().unwrap().len(), 2);
    assert!(healthy.get("unreadable_lanes").is_none());

    f.break_briefs(&[&a.lane_id]);
    let page = f.list(lead).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["lane_id"], b.lane_id);
    assert_eq!(
        page["unreadable_lanes"]["lane_ids"],
        serde_json::json!([a.lane_id])
    );
    assert!(!page.to_string().contains(&secret_shaped()));
    for id in [a.root_run_id, b.root_run_id, lead] {
        f.cancel(id).await;
    }
}

#[tokio::test]
async fn a_secret_shaped_lane_id_is_counted_in_the_result_and_never_logged() {
    let (logs, _guard) = capture_logs();
    let mut f = Fixture::new();
    let lead = f.lead().await;
    f.activity_time(100);
    let plain = f.runtime.open_lane(lead, "plain", brief()).unwrap();
    f.phase(plain.root_run_id, AgentRunPhase::Waiting).await;
    f.storage
        .handle()
        .create_lane(NewLane {
            lane_id: secret_shaped(),
            thread_id: "secret-thread".into(),
            origin_thread_id: "lead".into(),
            origin_run_id: lead.to_string(),
            creation_key: "secret-call".into(),
            brief: brief(),
            start_seed: String::new(),
            project_id: None,
            project_root: None,
            title: None,
            at_ns: 1,
        })
        .unwrap();
    f.break_briefs(&[&secret_shaped(), &plain.lane_id]);

    let page = f.list(lead).await;
    assert_eq!(
        page["unreadable_lanes"],
        serde_json::json!({"lane_ids": [plain.lane_id], "omitted": 1})
    );
    assert!(!page.to_string().contains(&secret_shaped()));
    let logged = logs.text();
    assert!(
        logged.contains("lane_list left out lanes that could not be read"),
        "the warning is logged (so the capture works): {logged}"
    );
    assert!(!logged.contains(&secret_shaped()));
    for id in [plain.root_run_id, lead] {
        f.cancel(id).await;
    }
}

/// The collection read behind `lane_open`'s uncollected limit and `wait`'s sources (#2167).
#[tokio::test]
async fn a_lane_that_cannot_be_decoded_does_not_fail_the_collection_read() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    f.activity_time(100);
    let a = f.runtime.open_lane(lead, "a", brief()).unwrap();
    f.phase(a.root_run_id, AgentRunPhase::Waiting).await;
    let b = f.runtime.open_lane(lead, "b", brief()).unwrap();
    f.phase(b.root_run_id, AgentRunPhase::Waiting).await;
    f.events.drain_pending_snapshot();
    f.break_briefs(&[&a.lane_id]);

    let (managed, terminal) = f.runtime.lane_collection_state(lead).unwrap();
    assert_eq!(
        managed,
        std::collections::BTreeSet::from([b.lane_id.clone()])
    );
    assert!(terminal.is_empty());
    f.runtime.refresh_wait_lanes(lead);
    assert_eq!(f.runtime.wait_lanes(lead), std::slice::from_ref(&b.lane_id));

    let told = f.unreadable_warnings();
    assert_eq!(told.len(), 1, "one warning over repeated reads: {told:?}");
    assert_eq!(told[0].severity, event_bus::DiagnosticSeverity::Warning);
    assert_eq!(told[0].run_id, Some(lead.to_string()));
    assert!(told[0].detail.contains(&a.lane_id), "{told:?}");
    assert!(!told[0].detail.contains(&b.lane_id), "{told:?}");
    for id in [a.root_run_id, b.root_run_id, lead] {
        f.cancel(id).await;
    }
}

#[tokio::test]
async fn a_lane_that_cannot_be_decoded_does_not_refuse_the_leads_input() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    f.activity_time(100);
    let a = f.runtime.open_lane(lead, "a", brief()).unwrap();
    f.phase(a.root_run_id, AgentRunPhase::Waiting).await;
    let b = f.runtime.open_lane(lead, "b", brief()).unwrap();
    f.phase(b.root_run_id, AgentRunPhase::Waiting).await;
    f.events.drain_pending_snapshot();
    f.break_briefs(&[&a.lane_id]);
    let before = [&a, &b].map(|lane| f.progress_epoch(&lane.lane_id));

    f.runtime.send_message(lead, "carry on".into()).unwrap();
    let told = f.unreadable_warnings();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].detail.contains(&a.lane_id), "{told:?}");
    // The input counts for the unreadable lane too: it is not skipped.
    let after = [&a, &b].map(|lane| f.progress_epoch(&lane.lane_id));
    assert_eq!(after, before.map(|epoch| epoch + 1));

    f.phase(lead, AgentRunPhase::Waiting).await;
    assert!(
        f.model
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|(run, messages, _)| {
                *run == lead.to_string()
            && messages.iter().flat_map(|message| &message.content).any(
                |block| matches!(block, ContentBlock::Text { text } if text.contains("carry on")),
            )
            })
    );
    for id in [a.root_run_id, b.root_run_id, lead] {
        f.cancel(id).await;
    }
}
