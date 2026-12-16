//! The agent reminder tools, run through a real root run. Every state change is awaited
//! through the run's own lifecycle events, and the clock is the injected host clock.
use super::*;
use crate::scheduled_reminders::{CANCEL, LIST, SCHEDULE};
use serde_json::{Value, json};
use storage::reminders::*;

const THREAD: &str = "delivery-lead";
const START: i64 = 1_000_000_000_000;
const MIN: i64 = REMINDER_MIN_DELAY_NS;
const DAY: i64 = REMINDER_DAY_NS;

struct ToolHost {
    owner: Mutex<storage::lane_delivery::LaneDeliveryOwner>,
    target: LaneDeliveryTarget,
    writer: storage::StorageHandle,
    now: AtomicI64,
    archived: AtomicBool,
    zone: Mutex<Option<String>>,
}
impl LaneDeliveryHost for ToolHost {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        (thread == THREAD)
            .then(|| self.target.clone())
            .ok_or(LaneDeliveryNack::UnknownThread)
    }
    fn reminder_thread(&self, thread: &str, _: bool) -> Result<ReminderThread, LaneDeliveryNack> {
        if thread != THREAD {
            return Err(LaneDeliveryNack::UnknownThread);
        }
        Ok(ReminderThread {
            project_id: "project".into(),
            archived: self.archived.load(Ordering::SeqCst),
            owner: self.owner.lock().unwrap().clone(),
            fence: self.writer.observe_reminder_archive().unwrap(),
            lease: None,
        })
    }
    fn now_ns(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
    fn host_zone(&self) -> Option<String> {
        self.zone.lock().unwrap().clone()
    }
}

struct Run {
    f: Fixture,
    run: RunId,
    host: Arc<ToolHost>,
    calls: u32,
}
impl Run {
    async fn new() -> Self {
        Self::with_project_memory(false).await
    }
    async fn with_project_memory(with_memory: bool) -> Self {
        Self::build(with_memory, false).await
    }
    /// A root conversation Worker, the root the desktop opens for a plain chat.
    async fn worker() -> Self {
        Self::build(false, true).await
    }
    async fn build(with_memory: bool, worker: bool) -> Self {
        let mut f = Fixture::new();
        let memory = with_memory
            .then(|| crate::memory::MemoryBoundary::capture(&f.config, "project").unwrap());
        let (run, lead) = if worker {
            f.worker_root().await
        } else {
            f.lead_with_memory(memory).await
        };
        f.sql("INSERT OR IGNORE INTO threads(thread_id,archived,created_at_ns,updated_at_ns,source) VALUES ('delivery-lead',0,1,1,'runtime')");
        let host = Arc::new(ToolHost {
            owner: Mutex::new(lead.target.owner()),
            target: lead.target.clone(),
            writer: f.storage.handle(),
            now: AtomicI64::new(START),
            archived: AtomicBool::new(false),
            zone: Mutex::new(Some("UTC".into())),
        });
        *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
        Self {
            f,
            run,
            host,
            calls: 0,
        }
    }
    fn writer(&self) -> &storage::StorageHandle {
        &self.host.writer
    }
    /// One model turn that calls `name`; returns whether it failed and its JSON body.
    async fn call(&mut self, name: &str, input: Value) -> (bool, Value) {
        self.calls += 1;
        let id = format!("reminder-call-{}", self.calls);
        self.call_as(&id, name, input).await
    }
    async fn call_as(&mut self, id: &str, name: &str, input: Value) -> (bool, Value) {
        let id = id.to_owned();
        self.f.model.next_tools.lock().unwrap().insert(
            self.run.to_string(),
            ContentBlock::ToolUse {
                id: id.clone(),
                name: name.into(),
                input,
            },
        );
        self.f.runtime.send_message(self.run, "go".into()).unwrap();
        self.f.phase(self.run, AgentRunPhase::Waiting).await;
        let requests = self.f.model.requests.lock().unwrap();
        let (is_error, text) = requests
            .last()
            .unwrap()
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                } if *tool_call_id == id => Some((
                    *is_error,
                    content
                        .iter()
                        .filter_map(|c| match c {
                            providers::ToolResultContent::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>(),
                )),
                _ => None,
            })
            .next_back()
            .expect("the call has a result in the next request");
        let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (is_error, body)
    }
    async fn ok(&mut self, name: &str, input: Value) -> Value {
        let (is_error, body) = self.call(name, input).await;
        assert!(!is_error, "{name} failed: {body}");
        body
    }
    async fn refused(&mut self, name: &str, input: Value) -> Value {
        let (is_error, body) = self.call(name, input.clone()).await;
        assert!(is_error, "{name} {input} succeeded: {body}");
        body
    }
    fn rows(&self) -> i64 {
        self.count("SELECT COUNT(*) FROM reminders")
    }
    fn count(&self, sql: &str) -> i64 {
        rusqlite::Connection::open(&self.f.config.db_path)
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }
    fn now(&self) -> i64 {
        self.host.now.load(Ordering::SeqCst)
    }
    fn read(&self, id: &Value) -> Reminder {
        self.writer()
            .reminder(THREAD.into(), id.as_str().unwrap().into())
            .unwrap()
            .unwrap()
    }
    fn human(&self, key: &str, due: i64) -> Reminder {
        self.writer()
            .create_reminder(
                NewReminder {
                    project_id: "project".into(),
                    thread_id: THREAD.into(),
                    creator: ReminderCreator::Human,
                    creation_key: key.into(),
                    time: ReminderTime::Absolute(due),
                    body: format!("human note {key}"),
                },
                self.now(),
                self.writer().observe_reminder_archive().unwrap(),
            )
            .unwrap()
    }
}
fn iso(ns: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_nanos(ns)
        .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
}

#[tokio::test]
async fn an_agent_registers_lists_and_cancels_its_own_reminders() {
    let mut r = Run::new().await;
    let mut changes = r.f.runtime.shared.bus.subscribe();
    let tools =
        r.f.model
            .tool_names
            .lock()
            .unwrap()
            .iter()
            .find(|(run, _)| *run == r.run.to_string())
            .unwrap()
            .1
            .clone();
    let at = tools.iter().position(|name| name == SCHEDULE).unwrap();
    assert_eq!(&tools[at..at + 3], [SCHEDULE, LIST, CANCEL]);

    let first = r
        .ok(SCHEDULE, json!({"body": "check the build", "after": "30m"}))
        .await;
    assert_eq!(first["state"], "scheduled");
    assert_eq!(first["now"], iso(START));
    assert_eq!(first["due_at"], iso(START + 30 * 60_000_000_000));
    let stored = r.read(&first["id"]);
    assert_eq!(stored.due_at_ns, START + 30 * 60_000_000_000);
    assert_eq!(
        stored.creator,
        ReminderCreator::Agent {
            run_id: r.run.to_string(),
            role: "Orchestrator".into()
        }
    );
    // START is 1970-01-01T00:16:40Z, so this offset time is two hours later.
    let later = r
        .ok(
            SCHEDULE,
            json!({"body": "second", "due_at": "1970-01-01T11:16:40+09:00"}),
        )
        .await;
    assert_eq!(later["state"], "scheduled");
    assert_eq!(later["due_at"], iso(START + 120 * 60_000_000_000));
    assert_eq!(r.rows(), 2);

    let list = r.ok(LIST, json!({})).await;
    assert_eq!(list["now"], iso(r.now()));
    let items = list["reminders"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|item| item["source"] == "agent"));
    let due: Vec<_> = items
        .iter()
        .map(|i| i["due_at"].as_str().unwrap())
        .collect();
    assert!(due.windows(2).all(|w| w[0] <= w[1]), "{due:?}");
    assert_eq!(items[0]["body_truncated"], false);

    let cancelled = r.ok(CANCEL, json!({"reminder_id": first["id"]})).await;
    assert_eq!(cancelled, json!({"id": first["id"], "state": "cancelled"}));
    assert_eq!(r.read(&first["id"]).state, ReminderState::Cancelled);
    let list = r.ok(LIST, json!({})).await;
    assert_eq!(list["reminders"].as_array().unwrap().len(), 1);

    // Each registration and the cancel announced themselves once committed.
    let mut announced = std::collections::BTreeSet::new();
    while announced.len() < 2 {
        if let EventKind::ReminderChanged { reminder_id, .. } = changes.recv().await.unwrap().kind {
            announced.insert(reminder_id);
        }
    }
    assert!(announced.contains(first["id"].as_str().unwrap()));
}

#[tokio::test]
async fn a_live_root_with_project_memory_can_manage_reminders() {
    let mut r = Run::with_project_memory(true).await;
    // An ordinary chat binding, rather than a lane-ledger generation.
    r.host.owner.lock().unwrap().generation = 0;

    let scheduled = r
        .ok(SCHEDULE, json!({"body": "check the build", "after": "30m"}))
        .await;
    let id = &scheduled["id"];
    assert_eq!(r.read(id).state, ReminderState::Scheduled);
    assert_eq!(r.ok(LIST, json!({})).await["reminders"][0]["id"], *id);
    assert_eq!(
        r.ok(CANCEL, json!({"reminder_id": id})).await["state"],
        "cancelled"
    );
    assert_eq!(r.read(id).state, ReminderState::Cancelled);
}

#[tokio::test]
async fn a_root_conversation_worker_registers_lists_and_cancels_its_own_reminders() {
    let mut r = Run::worker().await;
    let tools =
        r.f.model
            .tool_names
            .lock()
            .unwrap()
            .iter()
            .find(|(run, _)| *run == r.run.to_string())
            .unwrap()
            .1
            .clone();
    let at = tools.iter().position(|name| name == SCHEDULE).unwrap();
    assert_eq!(&tools[at..at + 3], [SCHEDULE, LIST, CANCEL]);

    let scheduled = r
        .ok(SCHEDULE, json!({"body": "check the build", "after": "30m"}))
        .await;
    let id = &scheduled["id"];
    assert_eq!(scheduled["state"], "scheduled");
    assert_eq!(
        r.read(id).creator,
        ReminderCreator::Agent {
            run_id: r.run.to_string(),
            role: "Worker".into()
        }
    );
    let human = r.human("by-a-person", START + 2 * MIN);
    let list = r.ok(LIST, json!({})).await;
    assert_eq!(list["reminders"].as_array().unwrap().len(), 2);
    assert_eq!(
        r.refused(CANCEL, json!({"reminder_id": human.id})).await["code"],
        "unknown_reminder"
    );
    assert_eq!(r.read(id).state, ReminderState::Scheduled);
    assert_eq!(
        r.ok(CANCEL, json!({"reminder_id": id})).await,
        json!({"id": id, "state": "cancelled"})
    );
    assert_eq!(r.read(id).state, ReminderState::Cancelled);
}

#[tokio::test]
async fn a_reminder_a_root_worker_registered_reaches_it_and_it_can_still_manage_reminders() {
    let mut r = Run::worker().await;
    let scheduled = r
        .ok(
            SCHEDULE,
            json!({"body": "look at the build", "after": "5m"}),
        )
        .await;
    let due = START + MIN + 10;
    r.host.now.store(due, Ordering::SeqCst);
    assert_eq!(
        r.writer().promote_due_reminders_page(due, false).unwrap(),
        1
    );
    assert_eq!(
        r.f.runtime.drive_lane_deliveries(THREAD).await.unwrap(),
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    r.f.phase(r.run, AgentRunPhase::Waiting).await;
    assert_eq!(r.read(&scheduled["id"]).state, ReminderState::Delivered);
    let record =
        r.f.runtime
            .delivery_store()
            .unwrap()
            .restore_record(r.run)
            .unwrap()
            .unwrap();
    let messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    let received = messages
        .iter()
        .flat_map(|m| &m.content)
        .filter(|block| matches!(block, ContentBlock::Text { text } if text.starts_with("[Scheduled agent reminder:")))
        .count();
    assert_eq!(received, 1);
    // A delivered reminder is no longer listed, and the Worker can register another.
    assert_eq!(
        r.ok(LIST, json!({})).await["reminders"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    r.ok(SCHEDULE, json!({"body": "next", "after": "10m"}))
        .await;
}

#[tokio::test]
async fn the_range_is_checked_against_the_core_clock_at_both_ends() {
    let mut r = Run::new().await;
    let max = 180 * DAY;
    for (input, due) in [
        (json!({"body": "min", "after": "5m"}), START + MIN),
        (json!({"body": "max", "after": "180d"}), START + max),
        (
            json!({"body": "abs min", "due_at": iso(START + MIN)}),
            START + MIN,
        ),
    ] {
        let body = r.ok(SCHEDULE, input).await;
        assert_eq!(body["due_at"], iso(due));
    }
    let before = r.rows();
    for input in [
        json!({"body": "x", "after": "4m"}),
        json!({"body": "x", "after": "181d"}),
        json!({"body": "x", "after": "9223372036854775807d"}),
        json!({"body": "x", "due_at": iso(START + MIN - 1)}),
        json!({"body": "x", "due_at": iso(START + max + 1)}),
        json!({"body": "x", "due_at": "9999-12-31T23:59:59Z"}),
    ] {
        let body = r.refused(SCHEDULE, input).await;
        assert_eq!(body["code"], "deadline_range", "{body}");
        assert_eq!(body["now"], iso(START));
    }
    assert_eq!(r.rows(), before);
}

#[tokio::test]
async fn bad_arguments_name_the_clock_and_leave_nothing_behind() {
    let mut r = Run::new().await;
    let cases = [
        (json!({"body": "x"}), "invalid_arguments"),
        (
            json!({"body": "x", "after": "10m", "due_at": iso(START + 3 * MIN)}),
            "invalid_arguments",
        ),
        // An empty value is a value, not an omission: it counts as a second time.
        (
            json!({"body": "x", "after": "10m", "due_at": ""}),
            "invalid_arguments",
        ),
        (
            json!({"body": "x", "after": "", "due_at": iso(START + 3 * MIN)}),
            "invalid_arguments",
        ),
        (
            json!({"body": "x", "after": "", "due_at": ""}),
            "invalid_arguments",
        ),
        (json!({"body": "x", "after": ""}), "invalid_after"),
        (json!({"body": "x", "due_at": ""}), "invalid_due_at"),
        (json!({"body": "x", "after": "10"}), "invalid_after"),
        (json!({"body": "x", "after": "-10m"}), "invalid_after"),
        (json!({"body": "x", "after": "01h"}), "invalid_after"),
        (json!({"body": "x", "after": "1h30m"}), "invalid_after"),
        (
            json!({"body": "x", "due_at": "2099-01-01T00:00:00"}),
            "invalid_due_at",
        ),
        (json!({"body": "x", "due_at": "tomorrow"}), "invalid_due_at"),
        (json!({"body": "   ", "after": "10m"}), "invalid_body"),
        (
            json!({"body": "é".repeat(1024) + "a", "after": "10m"}),
            "invalid_body",
        ),
    ];
    for (input, code) in cases {
        let body = r.refused(SCHEDULE, input.clone()).await;
        assert_eq!(body["code"], code, "{input}: {body}");
        assert_eq!(body["now"], iso(START), "{input}: {body}");
    }
    // A field the schema does not define is refused by the shared argument check before
    // the handler runs, so that refusal keeps its existing shape and has no `now`.
    for field in ["thread", "creator", "project_id", "role"] {
        r.refused(
            SCHEDULE,
            json!({"body": "x", "after": "10m", field: "other"}),
        )
        .await;
    }
    assert_eq!(r.rows(), 0);
    assert_eq!(r.count("SELECT COUNT(*) FROM lane_notifications"), 0);
    // A body of exactly 2,048 bytes is accepted.
    r.ok(SCHEDULE, json!({"body": "é".repeat(1024), "after": "10m"}))
        .await;
}

#[tokio::test]
async fn eight_undelivered_and_eight_registrations_a_day_are_hard_limits() {
    let mut r = Run::new().await;
    let mut ids = Vec::new();
    for n in 0..REMINDER_ACTIVE_LIMIT {
        let body = r
            .ok(SCHEDULE, json!({"body": format!("n{n}"), "after": "1h"}))
            .await;
        ids.push(body["id"].clone());
    }
    let full = r
        .refused(SCHEDULE, json!({"body": "ninth", "after": "1h"}))
        .await;
    assert_eq!(full["code"], "active_limit");
    assert_eq!(full["now"], iso(START));
    // Cancelling frees the thread's slots but not the day's registrations.
    for id in &ids {
        r.ok(CANCEL, json!({"reminder_id": id})).await;
    }
    let day = r
        .refused(SCHEDULE, json!({"body": "ninth", "after": "1h"}))
        .await;
    assert_eq!(day["code"], "agent_daily_limit");
    r.host.now.store(START + DAY - 1, Ordering::SeqCst);
    r.refused(SCHEDULE, json!({"body": "ninth", "after": "1h"}))
        .await;
    r.host.now.store(START + DAY + 1, Ordering::SeqCst);
    let allowed = r
        .ok(SCHEDULE, json!({"body": "ninth", "after": "1h"}))
        .await;
    assert_eq!(allowed["now"], iso(START + DAY + 1));
}

#[tokio::test]
async fn people_registered_reminders_count_against_the_active_limit() {
    let mut r = Run::new().await;
    for n in 0..REMINDER_ACTIVE_LIMIT {
        r.human(&format!("h{n}"), START + MIN + i64::from(n));
    }
    let refused = r
        .refused(SCHEDULE, json!({"body": "agent", "after": "1h"}))
        .await;
    assert_eq!(refused["code"], "active_limit");
    let list = r.ok(LIST, json!({})).await;
    let items = list["reminders"].as_array().unwrap();
    assert_eq!(items.len(), 8);
    assert!(items.iter().all(|item| item["source"] == "user"));
}

#[tokio::test]
async fn cancel_only_reaches_an_agents_undelivered_reminder_in_this_thread() {
    let mut r = Run::with_project_memory(true).await;
    r.f.sql("INSERT INTO threads(thread_id,archived,created_at_ns,updated_at_ns,source) VALUES ('elsewhere',0,1,1,'runtime')");
    let human = r.human("mine", START + MIN);
    let other = r
        .writer()
        .create_reminder(
            NewReminder {
                project_id: "project".into(),
                thread_id: "elsewhere".into(),
                creator: ReminderCreator::Agent {
                    run_id: "run-other".into(),
                    role: "Orchestrator".into(),
                },
                creation_key: "other".into(),
                time: ReminderTime::Absolute(START + MIN),
                body: "elsewhere".into(),
            },
            START,
            r.writer().observe_reminder_archive().unwrap(),
        )
        .unwrap();
    let mine = r
        .ok(SCHEDULE, json!({"body": "agent", "after": "10m"}))
        .await;
    for id in [&human.id, &other.id, &"no-such-id".to_owned()] {
        let body = r.refused(CANCEL, json!({"reminder_id": id})).await;
        // One answer for a person's reminder, another thread's and an unknown id.
        assert_eq!(body["code"], "unknown_reminder", "{body}");
    }
    assert_eq!(
        r.writer()
            .reminder(THREAD.into(), human.id.clone())
            .unwrap()
            .unwrap()
            .state,
        ReminderState::Scheduled
    );
    assert_eq!(
        r.writer()
            .reminder("elsewhere".into(), other.id.clone())
            .unwrap()
            .unwrap()
            .state,
        ReminderState::Scheduled
    );
    // A run other than the one that registered it may cancel it; delivered cannot.
    r.f.sql(&format!(
        "UPDATE reminders SET state='delivered',delivered_at_ns=5,receiver_run_id='run-x',wake_kind='running' WHERE id='{}'",
        mine["id"].as_str().unwrap()
    ));
    let body = r.refused(CANCEL, json!({"reminder_id": mine["id"]})).await;
    assert_eq!(body["code"], "already_delivered");
    let listed = r.ok(LIST, json!({})).await;
    let ids: Vec<_> = listed["reminders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, [human.id]);
    assert_eq!(listed["reminders"][0]["source"], "user");
}

#[tokio::test]
async fn a_run_that_is_no_longer_the_threads_root_is_refused_before_any_write() {
    let mut r = Run::new().await;
    let mine = r
        .ok(SCHEDULE, json!({"body": "agent", "after": "10m"}))
        .await;
    let rows = r.rows();
    let current = r.host.owner.lock().unwrap().clone();
    *r.host.owner.lock().unwrap() = storage::lane_delivery::LaneDeliveryOwner {
        root_run_id: "run-successor".into(),
        generation: current.generation + 1,
    };
    for (name, input) in [
        (SCHEDULE, json!({"body": "late", "after": "10m"})),
        (LIST, json!({})),
        (CANCEL, json!({"reminder_id": mine["id"]})),
    ] {
        let body = r.refused(name, input).await;
        assert_eq!(body["code"], "not_authorized", "{name}: {body}");
        assert_eq!(body.get("now").is_some(), name == SCHEDULE);
    }
    assert_eq!(r.rows(), rows);
    assert_eq!(r.read(&mine["id"]).state, ReminderState::Scheduled);
    *r.host.owner.lock().unwrap() = current;
    r.ok(LIST, json!({})).await;
}

#[tokio::test]
async fn an_archived_thread_takes_no_new_reminder_but_can_still_be_read_and_cleared() {
    let mut r = Run::new().await;
    let mine = r
        .ok(SCHEDULE, json!({"body": "agent", "after": "10m"}))
        .await;
    r.host.archived.store(true, Ordering::SeqCst);
    let body = r
        .refused(SCHEDULE, json!({"body": "late", "after": "10m"}))
        .await;
    assert_eq!(body["code"], "archived");
    assert_eq!(body["now"], iso(START));
    assert_eq!(
        r.ok(LIST, json!({})).await["reminders"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    r.ok(CANCEL, json!({"reminder_id": mine["id"]})).await;
}

#[tokio::test]
async fn a_worker_root_without_the_conversation_category_neither_sees_nor_can_call_the_tools() {
    let mut f = Fixture::new();
    f.sql("INSERT OR IGNORE INTO threads(thread_id,archived,created_at_ns,updated_at_ns,source) VALUES ('worker-thread',0,1,1,'runtime')");
    let worker = f
        .runtime
        .delegate_chat(
            "worker-thread",
            Role::Worker,
            "work".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                ..Default::default()
            },
        )
        .unwrap();
    f.phase(worker, AgentRunPhase::Waiting).await;
    f.model.next_tools.lock().unwrap().insert(
        worker.to_string(),
        ContentBlock::ToolUse {
            id: "denied".into(),
            name: SCHEDULE.into(),
            input: json!({"body": "x", "after": "10m"}),
        },
    );
    f.runtime.send_message(worker, "go".into()).unwrap();
    f.phase(worker, AgentRunPhase::Waiting).await;
    let names = f.model.tool_names.lock().unwrap().clone();
    let (_, tools) = names
        .iter()
        .find(|(run, _)| *run == worker.to_string())
        .unwrap();
    assert!(
        tools
            .iter()
            .all(|name| ![SCHEDULE, LIST, CANCEL].contains(&name.as_str())),
        "{tools:?}"
    );
    let failed = f
        .model
        .requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .iter()
        .flat_map(|m| &m.content)
        .any(|block| {
            matches!(block, ContentBlock::ToolResult { tool_call_id, is_error: true, .. }
                if tool_call_id == "denied")
        });
    assert!(failed, "the call was refused");
    let rows: i64 = rusqlite::Connection::open(&f.config.db_path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM reminders", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn a_child_cannot_cancel_its_roots_reminder() {
    child_cannot_cancel(Run::new().await).await;
}

#[tokio::test]
async fn a_child_cannot_cancel_its_root_workers_reminder() {
    child_cannot_cancel(Run::worker().await).await;
}

async fn child_cannot_cancel(mut r: Run) {
    let reminder = r
        .ok(SCHEDULE, json!({"body": "agent", "after": "10m"}))
        .await;
    let child =
        r.f.runtime
            .delegate_background_as_child_with(
                r.run,
                Role::Worker,
                "work",
                RunConfig::default(),
                |child| {
                    r.f.model.next_tools.lock().unwrap().insert(
                        child.to_string(),
                        ContentBlock::ToolUse {
                            id: "child-cancel".into(),
                            name: CANCEL.into(),
                            input: json!({"reminder_id": reminder["id"]}),
                        },
                    );
                    Ok(())
                },
            )
            .unwrap();
    r.f.phase(child, AgentRunPhase::Done).await;
    assert!(
        r.f.model
            .requests
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .any(|m| {
                m.content.iter().any(|block| {
                    matches!(block, ContentBlock::ToolResult { tool_call_id, is_error: true, .. }
                if tool_call_id == "child-cancel")
                })
            })
    );
    assert_eq!(r.read(&reminder["id"]).state, ReminderState::Scheduled);
}

#[tokio::test]
async fn closing_a_lane_cancels_its_threads_agent_reminders_and_announces_them() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "reminders").await;
    let writer = f.storage.handle();
    let add = |key: &str, creator: ReminderCreator| {
        writer
            .create_reminder(
                NewReminder {
                    project_id: "project".into(),
                    thread_id: lane.thread_id.clone(),
                    creator,
                    creation_key: key.into(),
                    time: ReminderTime::Absolute(100 + MIN),
                    body: format!("note {key}"),
                },
                100,
                writer.observe_reminder_archive().unwrap(),
            )
            .unwrap()
    };
    let agent = add(
        "agent",
        ReminderCreator::Agent {
            run_id: lane.root_run_id.to_string(),
            role: "Orchestrator".into(),
        },
    );
    let human = add("human", ReminderCreator::Human);
    let mut changes = f.runtime.shared.bus.subscribe();
    let current = writer.lane_close_context(lane.lane_id.clone()).unwrap();

    f.runtime
        .close_lane_from_host(
            crate::lane_management::LaneHumanContext,
            crate::lane_close::HumanLaneCloseRequest {
                lane_id: lane.lane_id.clone(),
                ready_seq: None,
                expected_management_revision: current.management_revision,
                expected_request_revision: current.request_revision,
                discard: true,
                note: "done with this lane".into(),
                surface: "test".into(),
                client_id: None,
            },
        )
        .unwrap();

    let state = |id: &str| {
        writer
            .reminder(lane.thread_id.clone(), id.into())
            .unwrap()
            .unwrap()
            .state
    };
    assert_eq!(state(&agent.id), ReminderState::Cancelled);
    // The person's reminder is left for them: held by the closed lane's archive.
    assert_eq!(state(&human.id), ReminderState::Scheduled);
    loop {
        if let EventKind::ReminderChanged {
            reminder_id,
            revision,
            ..
        } = changes.recv().await.unwrap().kind
        {
            assert_eq!(reminder_id, agent.id, "only the cancelled one is announced");
            assert_eq!(revision, agent.revision + 1);
            break;
        }
    }
}

#[tokio::test]
async fn a_resent_registration_returns_the_original_reminder_and_its_original_due_time() {
    let mut r = Run::new().await;
    let input = json!({"body": "once", "after": "30m"});
    let (failed, first) = r.call_as("resent-call", SCHEDULE, input.clone()).await;
    assert!(!failed, "{first}");
    r.host.now.store(START + 10 * MIN, Ordering::SeqCst);
    let (failed, again) = r.call_as("resent-call", SCHEDULE, input).await;
    assert!(!failed, "{again}");
    assert_eq!(again["id"], first["id"]);
    // The delay is not counted again from the later clock; only `now` is current.
    assert_eq!(again["due_at"], first["due_at"]);
    assert_eq!(again["now"], iso(START + 10 * MIN));
    assert_eq!(r.rows(), 1);
    let (failed, other) = r
        .call_as(
            "resent-call",
            SCHEDULE,
            json!({"body": "something else", "after": "30m"}),
        )
        .await;
    assert!(failed);
    assert_eq!(other["code"], "operation_conflict");
    assert_eq!(r.rows(), 1);
}

#[tokio::test]
async fn a_null_time_is_still_an_omitted_one_and_an_uppercase_or_lowercase_t_is_accepted() {
    let mut r = Run::new().await;
    // Codex answers `null` for the optional time it has no value for.
    let first = r
        .ok(
            SCHEDULE,
            json!({"body": "x", "after": "10m", "due_at": null}),
        )
        .await;
    assert!(first["id"].is_string(), "{first}");
    let lower = iso(START + 20 * MIN).replacen('T', "t", 1);
    let second = r
        .ok(
            SCHEDULE,
            json!({"body": "y", "after": null, "due_at": lower}),
        )
        .await;
    assert_eq!(second["due_at"], iso(START + 20 * MIN));
    assert_eq!(r.rows(), 2);
}

const HOUR: i64 = 60 * 60_000_000_000;

impl Run {
    fn zone(&self, zone: Option<&str>) {
        *self.host.zone.lock().unwrap() = zone.map(str::to_owned);
    }
    fn human_series(&self, key: &str, rule: &str, count: u32) -> Reminder {
        self.writer()
            .create_reminder_series(
                NewReminderSeries {
                    project_id: "project".into(),
                    thread_id: THREAD.into(),
                    creator: ReminderCreator::Human,
                    creation_key: key.into(),
                    body: format!("human series {key}"),
                    pattern: ReminderPattern::parse(rule).unwrap(),
                    timezone: None,
                    host_zone: Some("UTC".into()),
                    end: ReminderEnd::Count(count),
                },
                self.now(),
                self.writer().observe_reminder_archive().unwrap(),
            )
            .unwrap()
    }
}

#[tokio::test]
async fn an_agent_registers_lists_and_cancels_a_recurring_reminder_by_its_series_id() {
    let mut r = Run::new().await;
    r.zone(Some("Asia/Tokyo"));
    // START is Thursday 09:16 in Tokyo, so the first weekday 09:00 is Friday.
    let weekday = r
        .ok(
            SCHEDULE,
            json!({"body": "weekday check", "repeat": "Mon-Fri 09:00", "count": 3}),
        )
        .await;
    assert_eq!(weekday["state"], "scheduled");
    assert_eq!(weekday["due_at"], "1970-01-02T00:00:00Z");
    assert_eq!(
        weekday["repeat"],
        json!({"rule": "Mon-Fri 09:00", "timezone": "Asia/Tokyo", "zone_origin": "host",
               "end": {"count": 3}})
    );
    assert!(weekday.get("warning").is_none(), "{weekday}");
    // Cron is the same rule once normalized; an explicit zone is kept as given.
    let cron = r
        .ok(
            SCHEDULE,
            json!({"body": "cron", "repeat": "0 9 * * 1,3", "timezone": "America/New_York",
                   "until": "1970-02-01T00:00:00Z"}),
        )
        .await;
    assert_eq!(cron["due_at"], "1970-01-05T14:00:00Z");
    assert_eq!(cron["repeat"]["rule"], "Mon,Wed 09:00");
    assert_eq!(cron["repeat"]["zone_origin"], "explicit");
    assert_eq!(
        cron["repeat"]["end"],
        json!({"until": "1970-02-01T00:00:00Z"})
    );
    assert_eq!(r.rows(), 2, "a series is one row at a time");

    let list = r.ok(LIST, json!({})).await;
    let items = list["reminders"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let entry = items.iter().find(|i| i["id"] == weekday["id"]).unwrap();
    assert_eq!(entry["occurrence"], 1);
    assert_eq!(entry["repeat"]["rule"], "Mon-Fri 09:00");
    assert_eq!(entry["source"], "agent");

    let cancelled = r.ok(CANCEL, json!({"reminder_id": weekday["id"]})).await;
    assert_eq!(
        cancelled,
        json!({"id": weekday["id"], "state": "cancelled"})
    );
    assert_eq!(r.read(&weekday["id"]).state, ReminderState::Cancelled);
    let again = r.ok(CANCEL, json!({"reminder_id": weekday["id"]})).await;
    assert_eq!(again, cancelled, "a repeated cancel is the same answer");
    let list = r.ok(LIST, json!({})).await;
    assert_eq!(list["reminders"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn an_interval_rule_starts_one_interval_from_now_and_takes_no_zone() {
    let mut r = Run::new().await;
    let body = r
        .ok(
            SCHEDULE,
            json!({"body": "poll", "repeat": "every 3h", "count": 4}),
        )
        .await;
    assert_eq!(body["due_at"], iso(START + 3 * HOUR));
    assert_eq!(
        body["repeat"],
        json!({"rule": "every 3h", "timezone": null, "zone_origin": null,
               "end": {"count": 4}})
    );
    // An occurrence exactly at `until` counts.
    let exact = r
        .ok(
            SCHEDULE,
            json!({"body": "edge", "repeat": "every 2h", "until": iso(START + 2 * HOUR)}),
        )
        .await;
    assert_eq!(exact["due_at"], iso(START + 2 * HOUR));
    let zoned = r
        .refused(
            SCHEDULE,
            json!({"body": "x", "repeat": "every 2h", "timezone": "UTC", "count": 2}),
        )
        .await;
    assert_eq!(zoned["code"], "zone_not_applicable", "{zoned}");
}

#[tokio::test]
async fn a_weekday_rule_without_a_zone_uses_the_host_zone_or_says_it_fell_back_to_utc() {
    let mut r = Run::new().await;
    let input = |body: &str| json!({"body": body, "repeat": "daily 09:00", "count": 2});
    r.zone(Some("Asia/Tokyo"));
    let host = r.ok(SCHEDULE, input("host")).await;
    assert_eq!(host["repeat"]["timezone"], "Asia/Tokyo");
    assert_eq!(host["repeat"]["zone_origin"], "host");
    // The host's zone cannot be read, or is not in the zone database: UTC, and it says so.
    for unknown in [None, Some("Not/AZone")] {
        r.zone(unknown);
        let body = r.ok(SCHEDULE, input(&format!("{unknown:?}"))).await;
        assert_eq!(body["repeat"]["timezone"], "UTC", "{body}");
        assert_eq!(body["repeat"]["zone_origin"], "utc_fallback", "{body}");
        assert!(body["warning"].as_str().unwrap().contains("UTC"), "{body}");
        r.ok(CANCEL, json!({"reminder_id": body["id"]})).await;
    }
    // An explicit zone that is not IANA never falls back.
    let bad = r
        .refused(
            SCHEDULE,
            json!({"body": "x", "repeat": "daily 09:00", "timezone": "Mars/Base", "count": 2}),
        )
        .await;
    assert_eq!(bad["code"], "invalid_zone", "{bad}");
}

#[tokio::test]
async fn a_resent_series_registration_keeps_its_original_zone_and_first_time() {
    let mut r = Run::new().await;
    r.zone(Some("Asia/Tokyo"));
    let input = json!({"body": "once", "repeat": "Mon-Fri 09:00", "count": 3});
    let (failed, first) = r.call_as("series-call", SCHEDULE, input.clone()).await;
    assert!(!failed, "{first}");
    // The host's zone and the clock have moved on; the retry is still the first answer.
    r.zone(Some("Europe/London"));
    r.host.now.store(START + 10 * MIN, Ordering::SeqCst);
    let (failed, again) = r.call_as("series-call", SCHEDULE, input).await;
    assert!(!failed, "{again}");
    assert_eq!(again["id"], first["id"]);
    assert_eq!(again["due_at"], first["due_at"]);
    assert_eq!(again["repeat"], first["repeat"]);
    assert_eq!(r.rows(), 1);
    let (failed, other) = r
        .call_as(
            "series-call",
            SCHEDULE,
            json!({"body": "once", "repeat": "Mon-Fri 10:00", "count": 3}),
        )
        .await;
    assert!(failed);
    assert_eq!(other["code"], "operation_conflict");
}

#[tokio::test]
async fn the_recurrence_arguments_are_refused_with_a_code_that_says_what_to_fix() {
    let mut r = Run::new().await;
    let cases = [
        (
            json!({"body": "x", "repeat": "every 3h"}),
            "invalid_arguments",
        ),
        (
            json!({"body": "x", "repeat": "every 3h", "count": 2, "until": iso(START + 9 * HOUR)}),
            "invalid_arguments",
        ),
        (
            json!({"body": "x", "after": "1h", "repeat": "every 3h", "count": 2}),
            "invalid_arguments",
        ),
        (
            json!({"body": "x", "after": "1h", "count": 2}),
            "invalid_arguments",
        ),
        (
            json!({"body": "x", "after": "1h", "timezone": "UTC"}),
            "invalid_arguments",
        ),
        (
            json!({"body": "x", "due_at": iso(START + 9 * HOUR), "until": iso(START + 9 * HOUR)}),
            "invalid_arguments",
        ),
        (
            json!({"body": "x", "repeat": "*/5 * * * *", "count": 2}),
            "invalid_repeat",
        ),
        (
            json!({"body": "x", "repeat": "0 9 1 * *", "count": 2}),
            "invalid_repeat",
        ),
        (
            json!({"body": "x", "repeat": "@daily", "count": 2}),
            "invalid_repeat",
        ),
        (
            json!({"body": "x", "repeat": "every 30m", "count": 2}),
            "invalid_repeat",
        ),
        (
            json!({"body": "x", "repeat": "every 3 hours", "count": 2}),
            "invalid_repeat",
        ),
        (
            json!({"body": "x", "repeat": "Sat-Mon 09:00", "count": 2}),
            "invalid_repeat",
        ),
        (
            json!({"body": "x", "repeat": "every 7d", "count": 30}),
            "beyond_horizon",
        ),
        (
            json!({"body": "x", "repeat": "every 2h", "until": iso(START + HOUR)}),
            "no_occurrence",
        ),
        (
            json!({"body": "x", "repeat": "every 2h", "until": "next week"}),
            "invalid_until",
        ),
    ];
    for (input, code) in cases {
        let body = r.refused(SCHEDULE, input.clone()).await;
        assert_eq!(body["code"], code, "{input}: {body}");
        assert_eq!(body["now"], iso(START));
        if code == "invalid_repeat" {
            assert!(
                body["message"].as_str().unwrap().contains('`'),
                "the refusal quotes a correct form: {body}"
            );
        }
    }
    // The schema bounds the free-text fields before the handler runs.
    for input in [
        json!({"body": "x", "repeat": "e".repeat(129), "count": 2}),
        json!({"body": "x", "repeat": "every 3h", "count": 2, "timezone": "z".repeat(65)}),
        json!({"body": "x", "repeat": "every 3h", "count": 0}),
        json!({"body": "x", "repeat": "every 3h", "count": 31}),
        json!({"body": "x", "repeat": "every 3h", "count": 18446744073709551615u64}),
    ] {
        r.refused(SCHEDULE, input).await;
    }
    assert_eq!(r.rows(), 0);
    // 30 occurrences a day apart end inside the 180 days.
    r.ok(
        SCHEDULE,
        json!({"body": "ok", "repeat": "every 1d", "count": 30}),
    )
    .await;
}

#[tokio::test]
async fn a_series_takes_one_slot_and_an_agent_may_hold_two() {
    let mut r = Run::new().await;
    for n in 0..2 {
        r.ok(
            SCHEDULE,
            json!({"body": format!("s{n}"), "repeat": "every 3h", "count": 30}),
        )
        .await;
    }
    let third = r
        .refused(
            SCHEDULE,
            json!({"body": "s3", "repeat": "every 3h", "count": 30}),
        )
        .await;
    assert_eq!(third["code"], "agent_series_limit", "{third}");
    // Two series and six one-time reminders fill the eight slots: a series is one each.
    for n in 0..6 {
        r.ok(SCHEDULE, json!({"body": format!("n{n}"), "after": "1h"}))
            .await;
    }
    let full = r
        .refused(SCHEDULE, json!({"body": "ninth", "after": "1h"}))
        .await;
    assert_eq!(full["code"], "active_limit", "{full}");
    assert_eq!(r.rows(), 8);
}

#[tokio::test]
async fn a_series_a_person_registered_is_listed_but_not_cancelled_by_an_agent() {
    let mut r = Run::new().await;
    let human = r.human_series("mine", "every 2h", 3);
    let list = r.ok(LIST, json!({})).await;
    let items = list["reminders"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], human.id);
    assert_eq!(items[0]["source"], "user");
    assert_eq!(items[0]["repeat"]["rule"], "every 2h");
    let refused = r.refused(CANCEL, json!({"reminder_id": human.id})).await;
    assert_eq!(refused["code"], "unknown_reminder", "{refused}");
    assert_eq!(r.read(&json!(human.id)).state, ReminderState::Scheduled);
}

#[tokio::test]
async fn a_row_whose_recurrence_does_not_read_is_listed_as_invalid_and_hides_the_others_nothing() {
    let mut r = Run::new().await;
    let good = r
        .ok(SCHEDULE, json!({"body": "fine", "after": "10m"}))
        .await;
    let series = r
        .ok(
            SCHEDULE,
            json!({"body": "secret rule text", "repeat": "every 3h", "count": 3}),
        )
        .await;
    r.f.sql(&format!(
        "UPDATE reminders SET recurrence='not json' WHERE id='{}'",
        series["id"].as_str().unwrap()
    ));
    let list = r.ok(LIST, json!({})).await;
    let items = list["reminders"].as_array().unwrap();
    assert_eq!(
        items.len(),
        2,
        "one unreadable row does not fail the listing"
    );
    let bad = items.iter().find(|i| i["id"] == series["id"]).unwrap();
    assert_eq!(bad["invalid"], true);
    assert_eq!(bad["body_preview"], "Invalid reminder data");
    assert!(bad.get("repeat").is_none(), "{bad}");
    let fine = items.iter().find(|i| i["id"] == good["id"]).unwrap();
    assert_eq!(fine["body_preview"], "fine");
    assert!(fine.get("invalid").is_none());
}
