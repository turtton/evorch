//! Append-only CACHE contract for the real durable PR input path.
//! The HTTP mock computes cache hits from inputs; assertions independently compare wire bytes.
use event_bus::{AgentRunPhase, EventBus, EventKind, EventReceiver, LifecycleEvent, ProviderEvent};
use mock_openai::{
    ScriptedResponse, StreamingMockOpenAi,
    cache_contract::{CacheProtocol, assert_append_only},
};
use runtime::lane_delivery::{
    LaneDeliveryHost, LaneDeliveryOutcome, LaneDeliveryTarget, prepare_pr_notice_payload,
};
use runtime::{
    AgentRuntime, ModelSource, Role, RunConfig, RunId, RuntimeComposition, compose_runtime,
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicI64, AtomicUsize, Ordering},
};
use storage::{lane_delivery::LaneDeliveryNack, pull_request_auto_fix::*, pull_requests::*};
use tokio::sync::{Notify, watch};
use tools::{Permissions, Tool, ToolError, ToolExecutor, ToolResult};
const MODEL: &str = "mock-model";
const THREAD: &str = "harness-cache";
const HOUR: i64 = 3_600_000_000_000;
#[derive(Default)]
struct Gate {
    started: Notify,
    release: Notify,
}
#[async_trait::async_trait]
impl Tool for Gate {
    fn name(&self) -> &'static str {
        "read"
    }
    fn schema(&self) -> Value {
        json!({"type":"object","properties":{}})
    }
    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }
    async fn execute(&self, _: Value) -> Result<ToolResult, ToolError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(ToolResult::success("unchanged tool result"))
    }
}
struct Host {
    now: AtomicI64,
    writer: storage::StorageHandle,
    target: LaneDeliveryTarget,
    resolves: watch::Sender<usize>,
    restores: AtomicUsize,
}
impl LaneDeliveryHost for Host {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        if thread != THREAD {
            return Err(LaneDeliveryNack::UnknownThread);
        }
        self.resolves.send_modify(|n| *n += 1);
        Ok(self.target.clone())
    }
    fn restore_root(
        &self,
        runtime: &AgentRuntime,
        target: &LaneDeliveryTarget,
    ) -> Result<(), LaneDeliveryNack> {
        self.restores.fetch_add(1, Ordering::SeqCst);
        runtime
            .wake_chat(target.root_run_id, target.authority.clone())
            .map(|_| ())
            .map_err(|_| LaneDeliveryNack::RestoreFailed)
    }
    fn now_ns(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
    fn reminder_thread(
        &self,
        thread: &str,
        _: bool,
    ) -> Result<runtime::lane_delivery::ReminderThread, LaneDeliveryNack> {
        if thread != THREAD {
            return Err(LaneDeliveryNack::UnknownThread);
        }
        Ok(runtime::lane_delivery::ReminderThread {
            project_id: "project".into(),
            archived: false,
            owner: storage::lane_delivery::LaneDeliveryOwner {
                root_run_id: self.target.root_run_id.to_string(),
                generation: self.target.generation,
            },
            fence: self.writer.observe_reminder_archive().unwrap(),
            lease: None,
        })
    }
}
struct World {
    dir: tempfile::TempDir,
    runtime: AgentRuntime,
    mock: StreamingMockOpenAi,
    receiver: EventReceiver,
    store: storage::Storage,
    config: storage::StorageConfig,
    cached: Vec<u64>,
    diagnoses: Vec<Option<event_bus::CacheInputDiagnosis>>,
    gate: Arc<Gate>,
    run: RunId,
    host: Arc<Host>,
    authority: RunConfig,
}
fn text(s: &str) -> ScriptedResponse {
    ScriptedResponse::text_stream("response", MODEL, [s])
}
impl World {
    fn compose(dir: &std::path::Path) -> (AgentRuntime, EventReceiver, Arc<Gate>) {
        let config = config::Config::load(&config::LoadOptions {
            project_dir: Some(dir.into()),
            user_config_dir: Some(dir.join(config::PROJECT_CONFIG_DIR)),
            read_env: false,
            ..Default::default()
        })
        .unwrap();
        let bus = Arc::new(EventBus::new(4096));
        let receiver = bus.subscribe();
        let gate = Arc::new(Gate::default());
        let mut executor = ToolExecutor::new(bus.clone());
        executor.register(gate.clone()).unwrap();
        let runtime = compose_runtime(RuntimeComposition {
            config: &config,
            bus,
            executor: Arc::new(executor),
            workspace: None,
            credential_store: Arc::new(
                sandbox::credential::FileCredentialStore::open(dir.join("credentials")).unwrap(),
            ),
            env: Arc::new(routing::MapEnv::from_iter([(
                "PR_CACHE_TEST_KEY",
                "offline-test",
            )])),
            model_source: ModelSource::Configured,
            model_catalog_dir: Some(test_support::model_catalog_dir()),
            user_config_dir: Some(dir.join("empty-user")),
        })
        .unwrap()
        .runtime;
        (runtime, receiver, gate)
    }
    async fn new(done: bool) -> Self {
        Self::with_seed_tool(done, false).await
    }

    async fn with_seed_tool(done: bool, seed_tool: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut responses = Vec::new();
        if seed_tool {
            responses.push(ScriptedResponse::tool_call(
                "seed-work",
                MODEL,
                0,
                "before-reminder-registration",
                "read",
                ["{}"],
            ));
        }
        responses.push(text("initial answer"));
        let mock =
            StreamingMockOpenAi::spawn_with_prompt_cache_models(responses, vec![MODEL.into()]);
        std::fs::create_dir_all(dir.path().join(config::PROJECT_CONFIG_DIR)).unwrap();
        std::fs::write(
            config::project_main_config_path(dir.path()),
            format!(
                r#"
[providers.local]
type="openai-compatible"
base_url="{}"
api_key_env="PR_CACHE_TEST_KEY"
models=["{MODEL}"]
default_model="{MODEL}"
[[routing.routes.orchestrator]]
profile="local"
[compaction]
context_window_tokens=1000000
threshold=0.95
"#,
                mock.base_url()
            ),
        )
        .unwrap();
        let (runtime, receiver, gate) = Self::compose(dir.path());
        let storage_config = storage::StorageConfig {
            db_path: dir.path().join("cache.db"),
            ..Default::default()
        };
        let store = storage::Storage::open(storage_config.clone()).unwrap();
        let runtime = runtime
            .with_run_store(runtime::RunStore::open(&storage_config, store.handle()).unwrap());
        let authority = RunConfig {
            interactive: !done,
            keep_alive: !done,
            conversation: true,
            ..Default::default()
        };
        let run = runtime
            .delegate_chat(
                THREAD,
                Role::Orchestrator,
                "coordinate and keep the immutable prefix. ".repeat(1000),
                authority.clone(),
            )
            .unwrap();
        let host = Arc::new(Host {
            now: AtomicI64::new(100),
            writer: store.handle(),
            target: LaneDeliveryTarget {
                root_run_id: run,
                generation: 1,
                authority: authority.clone(),
            },
            resolves: watch::channel(0).0,
            restores: AtomicUsize::new(0),
        });
        let mut w = Self {
            dir,
            runtime,
            mock,
            receiver,
            store,
            config: storage_config,
            cached: Vec::new(),
            diagnoses: Vec::new(),
            gate,
            run,
            host,
            authority,
        };
        if seed_tool {
            w.gate.started.notified().await;
            w.gate.release.notify_one();
        }
        w.phase(if done {
            AgentRunPhase::Done
        } else {
            AgentRunPhase::Waiting
        })
        .await;
        w
    }
    async fn phase(&mut self, expected: AgentRunPhase) {
        eprintln!("waiting for {expected:?}");
        loop {
            let e = self.receiver.recv().await.unwrap();
            match e.kind {
                EventKind::Provider(ProviderEvent::RequestStarted {
                    run_id: Some(id),
                    cache_input,
                    ..
                }) if id == self.run.to_string() => self.diagnoses.push(cache_input),
                EventKind::Provider(ProviderEvent::RequestCompleted {
                    run_id: Some(id),
                    cache_read_tokens,
                    ..
                }) if id == self.run.to_string() => self.cached.push(cache_read_tokens),
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to,
                    reason,
                    ..
                }) if run_id == self.run.to_string() => {
                    assert_ne!(to, AgentRunPhase::Error, "{reason:?}");
                    if to == expected {
                        return;
                    }
                }
                EventKind::Diagnostic(d) => assert_ne!(d.code, "CacheRegression", "{d:?}"),
                EventKind::Lifecycle(LifecycleEvent::RootWakeRequested { .. }) => {
                    panic!("PR delivery must not use RootWakeRequested")
                }
                _ => {}
            }
        }
    }
    fn ready(&self) -> PrNotice {
        let c = rusqlite::Connection::open(&self.config.db_path).unwrap();
        c.execute("INSERT OR IGNORE INTO threads(thread_id,archived,created_at_ns,updated_at_ns,source) VALUES (?1,0,1,1,'runtime')",[THREAD]).unwrap();
        let key = PullRequestKey::github("owner/repo", 42).unwrap();
        self.store
            .handle()
            .link_pull_request(LinkPullRequest {
                thread_id: THREAD.into(),
                key: key.clone(),
                expected_revision: 0,
                at_ns: 1,
            })
            .unwrap();
        let n = self
            .store
            .handle()
            .reserve_pr_notice(PrNoticeReservation {
                key,
                head_sha: "a".repeat(40),
                mode: PrNoticeMode::Manual,
                destination_thread_id: THREAD.into(),
                link_revision: 1,
                expected_policy_revision: 0,
                success_seq: 1,
                auto_fix_enabled: true,
                now_ns: 100,
            })
            .unwrap();
        let log = runtime::pull_requests::log_source::CiLogBundle::refused(
            &n.head_sha,
            runtime::pull_requests::log_source::LogSkipReason::LogEmpty,
        );
        let body = prepare_pr_notice_payload(
            &n,
            &["unit: failing".into()],
            "2026-01-01T00:00:00Z",
            Some(&log),
        );
        self.store
            .handle()
            .ready_pr_notice(n.notice_id, body)
            .unwrap()
    }
    fn requests(&self) -> Vec<Value> {
        self.mock
            .recorded_requests()
            .into_iter()
            .filter(|r| r.path == "/v1/chat/completions")
            .map(|r| r.body)
            .collect()
    }
    fn verify(&self) {
        let requests = self.requests();
        assert!(requests.len() >= 3);
        for pair in requests.windows(2) {
            assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
            let old = pair[0]["messages"].as_array().unwrap();
            let new = pair[1]["messages"].as_array().unwrap();
            assert_eq!(&new[..old.len()], old);
            assert_eq!(pair[0]["tools"], pair[1]["tools"]);
            assert_eq!(pair[0]["prompt_cache_key"], pair[1]["prompt_cache_key"]);
            assert_eq!(pair[0]["model"], pair[1]["model"]);
        }
        let first_notice = requests
            .iter()
            .position(|r| {
                r.to_string()
                    .contains("[harness-notice kind=pr_checks_failed")
            })
            .expect("durable delivery must actually append the notice");
        let first_messages = requests[first_notice]["messages"].as_array().unwrap();
        assert!(
            first_messages
                .last()
                .unwrap()
                .to_string()
                .contains("[harness-notice kind=pr_checks_failed"),
            "the new notice is appended at the tail"
        );
        for request in requests.iter().skip(first_notice) {
            let messages = request["messages"].as_array().unwrap();
            let notices: Vec<_> = messages
                .iter()
                .filter(|m| {
                    m.to_string()
                        .contains("[harness-notice kind=pr_checks_failed")
                })
                .collect();
            assert_eq!(
                notices.len(),
                1,
                "one append, even after ACK repair or next human turn"
            );
            assert!(notices[0]["content"].as_str().unwrap().len() <= 16 * 1024);
            assert!(
                notices[0]["content"]
                    .as_str()
                    .unwrap()
                    .contains("<ci-log-data>")
            );
        }
        assert_eq!(self.cached.len(), requests.len());
        assert_eq!(self.cached[0], 0);
        assert!(
            self.cached.iter().skip(1).all(|n| *n > 0),
            "input-derived cache must reuse every old prefix: {:?}",
            self.cached
        );
    }
}
#[tokio::test]
async fn live_waiting_done_and_ack_repair_append_once_and_reuse_the_next_prefix() {
    for (done, live, ack_failure) in [
        (false, false, false),
        (false, true, false),
        (true, false, false),
        (false, false, true),
    ] {
        eprintln!("scenario done={done} live={live} ack_failure={ack_failure}");
        let mut w = World::new(done).await;
        let n = w.ready();
        if ack_failure {
            rusqlite::Connection::open(&w.config.db_path).unwrap().execute_batch("CREATE TRIGGER fail_ack BEFORE UPDATE OF state ON lane_notifications WHEN NEW.state='acked' AND NEW.source_kind='pull_request_checks_failed' BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
        }
        if live {
            w.mock.enqueue(vec![
                ScriptedResponse::tool_call("tool", MODEL, 0, "read-gate", "read", ["{}"]),
                text("handled notice"),
            ]);
            w.runtime
                .send_message(w.run, "do the next tool boundary".into())
                .unwrap();
            w.gate.started.notified().await;
        } else {
            w.mock.enqueue(vec![if done {
                ScriptedResponse::tool_call(
                    "finish",
                    MODEL,
                    0,
                    "done",
                    "finish",
                    [json!({"result":"handled notice"}).to_string()],
                )
            } else {
                text("handled notice")
            }]);
        }
        // Bind only after any live tool is blocked. Real-user scheduling cannot
        // race this explicit driver and consume the prepared notice first.
        if let Some(task) = w.runtime.bind_lane_delivery_host(w.host.clone()) {
            task.abort();
        }
        let runtime = w.runtime.clone();
        let mut resolves = w.host.resolves.subscribe();
        let delivery = tokio::spawn(async move { runtime.drive_lane_deliveries(THREAD).await });
        if live {
            // On this current-thread executor, the second resolve and queue insertion
            // are synchronous up to the driver's receipt await. No wall-time wait.
            eprintln!("live tool blocked; awaiting queue");
            resolves.wait_for(|n| *n >= 2).await.unwrap();
            w.gate.release.notify_one();
        }
        eprintln!("driver queued; awaiting receipt");
        let result = delivery.await.unwrap();
        eprintln!("delivery result: {result:?}");
        if ack_failure {
            assert!(result.is_err());
        } else {
            assert_eq!(
                result.unwrap(),
                LaneDeliveryOutcome::Delivered { notifications: 1 }
            );
        }
        w.phase(if done {
            AgentRunPhase::Done
        } else {
            AgentRunPhase::Waiting
        })
        .await;
        assert_eq!(
            w.store
                .handle()
                .pr_notice(n.notice_id)
                .unwrap()
                .unwrap()
                .phase,
            PrNoticePhase::Adopted
        );
        assert_eq!(w.host.restores.load(Ordering::SeqCst), usize::from(done));
        if ack_failure {
            let before = w.requests();
            rusqlite::Connection::open(&w.config.db_path)
                .unwrap()
                .execute_batch("DROP TRIGGER fail_ack")
                .unwrap();
            w.runtime.drive_pending_lane_deliveries().await.unwrap();
            assert_eq!(before, w.requests());
        }
        w.mock.enqueue(vec![text("next real turn")]);
        if done {
            w.runtime
                .continue_goal(w.run, "new human followup".into(), w.authority.clone())
                .unwrap();
        } else {
            w.runtime
                .send_message(w.run, "new human followup".into())
                .unwrap();
        }
        // A real follow-up restores an interactive chat, even after Done.
        w.phase(AgentRunPhase::Waiting).await;
        w.verify();
        w.runtime.cancel(w.run).unwrap();
        w.runtime.wait(w.run).await.unwrap();
        assert!(w.dir.path().is_dir());
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReminderRoute {
    Running,
    Waiting,
    Restart,
}

impl World {
    fn arm_reminder(&self, agent: bool, series: bool) -> storage::reminders::Reminder {
        use storage::reminders::*;
        let writer = self.store.handle();
        writer
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: THREAD.into(),
                ..Default::default()
            }])
            .unwrap();
        let creator = if agent {
            ReminderCreator::Agent {
                run_id: "run-registering-root".into(),
                role: "Orchestrator".into(),
            }
        } else {
            ReminderCreator::Human
        };
        let body = "Run the scheduled read-only inspection".to_owned();
        if series {
            // Registered through the internal writer; the tool surface is not involved.
            return writer
                .create_reminder_series(
                    NewReminderSeries {
                        project_id: "project".into(),
                        thread_id: THREAD.into(),
                        creator,
                        creation_key: "registration-operation".into(),
                        body,
                        pattern: ReminderPattern::parse("every 1h").unwrap(),
                        timezone: None,
                        host_zone: None,
                        end: ReminderEnd::Count(5),
                    },
                    100,
                    writer.observe_reminder_archive().unwrap(),
                )
                .unwrap();
        }
        writer
            .create_reminder(
                NewReminder {
                    project_id: "project".into(),
                    thread_id: THREAD.into(),
                    creator,
                    creation_key: "registration-operation".into(),
                    time: ReminderTime::Absolute(100 + REMINDER_MIN_DELAY_NS),
                    body,
                },
                100,
                writer.observe_reminder_archive().unwrap(),
            )
            .unwrap()
    }

    fn restart_for_reminder(self) -> Self {
        let Self {
            dir,
            runtime,
            mock,
            store,
            config,
            cached,
            diagnoses,
            run,
            host: _,
            authority,
            ..
        } = self;
        drop(runtime);
        store.close();
        let store = storage::Storage::open(config.clone()).unwrap();
        let (runtime, receiver, gate) = Self::compose(dir.path());
        let runtime =
            runtime.with_run_store(runtime::RunStore::open(&config, store.handle()).unwrap());
        let host = Arc::new(Host {
            now: AtomicI64::new(100),
            writer: store.handle(),
            target: LaneDeliveryTarget {
                root_run_id: run,
                generation: 1,
                authority: authority.clone(),
            },
            resolves: watch::channel(0).0,
            restores: AtomicUsize::new(0),
        });
        Self {
            dir,
            runtime,
            mock,
            receiver,
            store,
            config,
            cached,
            diagnoses,
            gate,
            run,
            host,
            authority,
        }
    }
}

/// `series`: the reminder is a five-occurrence hourly series whose first three occurrences
/// elapsed while the core was away, so one input stands for three.
async fn exercise_scheduled_reminder_cache(route: ReminderRoute, agent: bool, series: bool) {
    use storage::reminders::*;
    let done = route == ReminderRoute::Restart;
    let mut w = World::with_seed_tool(done, true).await;
    if done {
        w.runtime.wait(w.run).await.unwrap();
    }
    let notice = w.arm_reminder(agent, series);
    let before = w.requests();
    let saved = storage::Database::open(&w.config)
        .unwrap()
        .run_context(&w.run.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(before.len(), 2);
    let sent_result = before[1]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(sent_result["role"], "tool");
    assert_eq!(sent_result["tool_call_id"], "before-reminder-registration");
    if done {
        w = w.restart_for_reminder();
    }
    let work =
        ScriptedResponse::tool_call("scheduled-work", MODEL, 0, "scheduled-read", "read", ["{}"]);
    let after_work = text("scheduled work complete");
    let next_turn = text("next normal turn");
    if route == ReminderRoute::Running {
        w.mock.enqueue(vec![
            ScriptedResponse::tool_call(
                "blocked",
                MODEL,
                0,
                "block-before-reminder",
                "read",
                ["{}"],
            ),
            work,
            after_work,
        ]);
        w.runtime
            .send_message(w.run, "finish the current inspection first".into())
            .unwrap();
        w.gate.started.notified().await;
    } else {
        w.mock.enqueue(vec![work, after_work]);
    }
    let away = if series { 2 * HOUR } else { 0 };
    let now = notice.due_at_ns + away + 42;
    w.host.now.store(now, Ordering::SeqCst);
    let mut queued = w.host.resolves.subscribe();
    let worker = w.runtime.bind_lane_delivery_host(w.host.clone()).unwrap();
    let delivery = if done {
        // The existing worker's first (immediate) startup tick promotes the
        // overdue saved row. No synthetic human wake or provider warm-up.
        None
    } else {
        worker.abort();
        assert_eq!(
            w.store
                .handle()
                .promote_due_reminders_page(now, false)
                .unwrap(),
            1
        );
        let runtime = w.runtime.clone();
        Some(tokio::spawn(async move {
            runtime.drive_lane_deliveries(THREAD).await.unwrap()
        }))
    };
    if route == ReminderRoute::Running {
        queued.wait_for(|n| *n >= 1).await.unwrap();
        w.gate.release.notify_one();
    }
    // This signal is from actual tool execution, not merely from the delivery
    // worker committing a receipt or publishing a notification.
    w.gate.started.notified().await;
    let during = w.requests();
    let first = before.len() + usize::from(route == ReminderRoute::Running);
    assert_eq!(during.len(), first + 1);
    let messages = during[first]["messages"].as_array().unwrap();
    let text = messages.last().unwrap()["content"].as_str().unwrap();
    // The two registrants have different fixed headers; neither is a human input.
    assert!(text.starts_with(if agent {
        "[Scheduled agent reminder:"
    } else {
        "[Scheduled reminder:"
    }));
    let data: Value = serde_json::from_str(text.split_once('\n').unwrap().1).unwrap();
    assert_eq!(data["body"], notice.body);
    if agent {
        assert_eq!(
            data["creator"],
            serde_json::json!({"kind":"agent","run_id":"run-registering-root","role":"Orchestrator"})
        );
    } else {
        assert_eq!(data["creator"]["kind"], "human");
    }
    assert_eq!(data["due_at_ns"], notice.due_at_ns);
    assert_eq!(data["late_ns"], away + 42);
    if series {
        assert_eq!(data["recurring"]["first_occurrence"], 1);
        assert_eq!(data["recurring"]["last_occurrence"], 3);
        assert_eq!(data["recurring"]["covered_count"], 3);
        assert_eq!(data["recurring"]["final"], false);
    } else {
        assert!(data.get("recurring").is_none());
    }
    if done {
        assert_eq!(messages[messages.len() - 2]["content"], "initial answer");
        assert_eq!(data["delay_reason"], "startup_overdue");
        let old: Vec<Value> = serde_json::from_str(&saved.messages_json).unwrap();
        let current = storage::Database::open(&w.config)
            .unwrap()
            .run_context(&w.run.to_string())
            .unwrap()
            .unwrap();
        let new: Vec<Value> = serde_json::from_str(&current.messages_json).unwrap();
        assert!(new.starts_with(&old));
    }
    if route == ReminderRoute::Running {
        assert_eq!(messages[messages.len() - 2]["role"], "tool");
        assert_eq!(
            messages[messages.len() - 2]["tool_call_id"],
            "block-before-reminder"
        );
        assert!(
            messages[messages.len() - 2]["content"]
                .as_str()
                .unwrap()
                .contains("unchanged tool result")
        );
    }
    w.gate.release.notify_one();
    if let Some(delivery) = delivery {
        assert_eq!(
            delivery.await.unwrap(),
            LaneDeliveryOutcome::Delivered { notifications: 1 }
        );
    }
    w.phase(AgentRunPhase::Waiting).await;
    let rows = w
        .store
        .handle()
        .host_input_receipts(&[format!("harness-notice:reminder:{}", notice.id)])
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].run_id, w.run.to_string());
    assert!(matches!(
        rows[0].provenance,
        storage::HostInputProvenance::Reminder { .. }
    ));
    assert!(rows[0].text.is_empty());
    let current = w
        .store
        .handle()
        .reminder(THREAD.into(), notice.id)
        .unwrap()
        .unwrap();
    assert_eq!(current.state, ReminderState::Delivered);
    assert_eq!(
        current.wake_kind,
        Some(if done {
            ReminderWake::Restored
        } else {
            ReminderWake::Running
        })
    );

    if series {
        // The next occurrence was created by the same receipt, on the original grid.
        let next = w
            .store
            .handle()
            .reminder(THREAD.into(), format!("{}-4", current.id))
            .unwrap()
            .unwrap();
        assert_eq!(
            (next.state, next.due_at_ns),
            (ReminderState::Scheduled, 100 + 4 * HOUR)
        );
    }
    let after = w.requests();
    assert_eq!(after.len(), first + 2);
    // However many occurrences elapsed, exactly one reminder input entered the history.
    let reminder_inputs = after[first + 1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.starts_with("[Scheduled "))
        })
        .count();
    assert_eq!(reminder_inputs, 1);
    assert!(
        after[first + 1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["tool_call_id"] == "scheduled-read")
    );
    // The next ordinary turn is a plain append: it keeps the reminder input, the tool
    // result and everything before them, and a later turn adds no second reminder input.
    w.mock.enqueue(vec![next_turn]);
    w.runtime
        .send_message(w.run, "ordinary follow-up".into())
        .unwrap();
    w.phase(AgentRunPhase::Waiting).await;
    let after = w.requests();
    assert_eq!(after.len(), first + 3);
    let follow_up = after[first + 2]["messages"].as_array().unwrap();
    assert_eq!(follow_up.last().unwrap()["content"], "ordinary follow-up");
    assert_eq!(
        follow_up
            .iter()
            .filter(|m| m["content"]
                .as_str()
                .is_some_and(|c| c.starts_with("[Scheduled ")))
            .count(),
        1
    );
    for pair in after.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
    }
    assert_eq!(w.cached.len(), after.len());
    assert_eq!(w.cached[0], 0);
    assert!(w.cached.iter().skip(1).all(|n| *n > 0), "{:?}", w.cached);
    for diagnosis in w.diagnoses.iter().skip(1) {
        assert!(
            diagnosis.as_ref().unwrap().boundaries.is_empty(),
            "{diagnosis:?}"
        );
    }
    w.runtime.cancel(w.run).unwrap();
    w.runtime.wait(w.run).await.unwrap();
}

#[tokio::test]
async fn scheduled_reminder_at_running_tool_boundary_preserves_cache() {
    exercise_scheduled_reminder_cache(ReminderRoute::Running, false, false).await;
}
#[tokio::test]
async fn scheduled_reminder_to_waiting_root_preserves_cache() {
    exercise_scheduled_reminder_cache(ReminderRoute::Waiting, false, false).await;
}
#[tokio::test]
async fn overdue_scheduled_reminder_is_first_request_after_same_build_restart_and_preserves_cache()
{
    exercise_scheduled_reminder_cache(ReminderRoute::Restart, false, false).await;
}

#[tokio::test]
async fn scheduled_agent_reminder_at_running_tool_boundary_preserves_cache() {
    exercise_scheduled_reminder_cache(ReminderRoute::Running, true, false).await;
}
#[tokio::test]
async fn scheduled_agent_reminder_to_waiting_root_preserves_cache() {
    exercise_scheduled_reminder_cache(ReminderRoute::Waiting, true, false).await;
}
#[tokio::test]
async fn overdue_scheduled_agent_reminder_is_first_request_after_same_build_restart_and_preserves_cache()
 {
    exercise_scheduled_reminder_cache(ReminderRoute::Restart, true, false).await;
}

#[tokio::test]
async fn recurring_reminder_after_a_gap_at_running_tool_boundary_preserves_cache() {
    exercise_scheduled_reminder_cache(ReminderRoute::Running, false, true).await;
}
#[tokio::test]
async fn recurring_reminder_after_a_gap_to_waiting_root_preserves_cache() {
    exercise_scheduled_reminder_cache(ReminderRoute::Waiting, false, true).await;
}
#[tokio::test]
async fn overdue_recurring_reminder_is_first_request_after_same_build_restart_and_preserves_cache()
{
    exercise_scheduled_reminder_cache(ReminderRoute::Restart, false, true).await;
}
#[tokio::test]
async fn recurring_agent_reminder_after_a_gap_to_waiting_root_preserves_cache() {
    exercise_scheduled_reminder_cache(ReminderRoute::Waiting, true, true).await;
}
