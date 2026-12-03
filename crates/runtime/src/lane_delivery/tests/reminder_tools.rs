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
}

struct Run {
    f: Fixture,
    run: RunId,
    host: Arc<ToolHost>,
    calls: u32,
}
impl Run {
    async fn new() -> Self {
        let mut f = Fixture::new();
        let (run, lead) = f.lead().await;
        f.sql("INSERT OR IGNORE INTO threads(thread_id,archived,created_at_ns,updated_at_ns,source) VALUES ('delivery-lead',0,1,1,'runtime')");
        let host = Arc::new(ToolHost {
            owner: Mutex::new(lead.target.owner()),
            target: lead.target.clone(),
            writer: f.storage.handle(),
            now: AtomicI64::new(START),
            archived: AtomicBool::new(false),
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
    let mut r = Run::new().await;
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
async fn a_worker_root_neither_sees_nor_can_call_the_tools() {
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
