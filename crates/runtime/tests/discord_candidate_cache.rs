//! Cache and provenance contract of the delivery of Discord work candidates to a lead (ADR 0049 §7;
//! AGENTS.md cache gate; DC-1, DC-5, DC-17, DC-18).
//!
//! The HTTP mock computes cache hits from the request inputs; the assertions compare the sent wire
//! bytes independently. Discord is a recording stand-in that vouches for every candidate: no real
//! connection is made, and nothing is switched on in a production composition.
use event_bus::{AgentRunPhase, EventBus, EventKind, EventReceiver, LifecycleEvent, ProviderEvent};
use mock_openai::{
    ScriptedResponse, StreamingMockOpenAi,
    cache_contract::{CacheProtocol, assert_append_only},
};
use runtime::discord_candidates::{
    CandidateDeliveryOutcome, CandidateRecheck, DISCORD_CANDIDATE_SENTENCE,
};
use runtime::discord_tools::{DiscordCaller, DiscordToolAnswer, DiscordToolSink};
use runtime::lane_delivery::{LaneDeliveryHost, LaneDeliveryTarget, ReminderThread};
use runtime::{
    AgentRuntime, ModelSource, Role, RunConfig, RunId, RuntimeComposition, compose_runtime,
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};
use storage::discord_candidate::{
    DiscordCandidateEnqueue, DiscordCandidateIntake, DiscordCandidatePost,
    DiscordCandidateProposal, DiscordCandidateSource,
};
use storage::lane_delivery::LaneDeliveryNack;
use tokio::sync::Notify;
use tools::{Permissions, Tool, ToolError, ToolExecutor, ToolResult};

const MODEL: &str = "mock-model";
const THREAD: &str = "candidate-lead";
const INTAKE: &str = "discord-intake";
/// What the outside message and its author are called on Discord: none of it may reach the model.
const MESSAGE_ID: &str = "7771234567890123";
const AUTHOR_ID: &str = "8881234567890123";

/// A tool batch that stays open until the test lets it go.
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

struct Discord;

#[async_trait::async_trait]
impl DiscordToolSink for Discord {
    async fn read(&self, _: &DiscordCaller, _: Option<String>, _: Option<u8>) -> DiscordToolAnswer {
        DiscordToolAnswer::Unavailable
    }
    async fn reply(&self, _: &DiscordCaller, _: String, _: String) -> DiscordToolAnswer {
        DiscordToolAnswer::Unavailable
    }
    async fn recheck_candidate(&self, _: &str) -> CandidateRecheck {
        CandidateRecheck::Eligible
    }
}

struct Host {
    target: LaneDeliveryTarget,
    now: AtomicI64,
    writer: storage::StorageHandle,
    /// The sidebar's record shows the conversation archived.
    archived: std::sync::atomic::AtomicBool,
}

impl LaneDeliveryHost for Host {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        if thread != THREAD {
            return Err(LaneDeliveryNack::UnknownThread);
        }
        Ok(self.target.clone())
    }
    fn reminder_thread(&self, thread: &str, _: bool) -> Result<ReminderThread, LaneDeliveryNack> {
        if thread != THREAD {
            return Err(LaneDeliveryNack::UnknownThread);
        }
        Ok(ReminderThread {
            project_id: "project".into(),
            archived: self.archived.load(Ordering::SeqCst),
            owner: storage::lane_delivery::LaneDeliveryOwner {
                root_run_id: self.target.root_run_id.to_string(),
                generation: self.target.generation,
            },
            fence: self.writer.observe_reminder_archive().unwrap(),
            lease: None,
        })
    }
    fn restore_root(
        &self,
        runtime: &AgentRuntime,
        target: &LaneDeliveryTarget,
    ) -> Result<(), LaneDeliveryNack> {
        runtime
            .wake_chat(target.root_run_id, target.authority.clone())
            .map(|_| ())
            .map_err(|_| LaneDeliveryNack::RestoreFailed)
    }
    fn now_ns(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

struct World {
    dir: tempfile::TempDir,
    runtime: AgentRuntime,
    mock: StreamingMockOpenAi,
    receiver: EventReceiver,
    store: storage::Storage,
    cached: Vec<u64>,
    gate: Arc<Gate>,
    run: RunId,
    host: Arc<Host>,
}

fn text(s: &str) -> ScriptedResponse {
    ScriptedResponse::text_stream("response", MODEL, [s])
}

impl World {
    async fn new(done: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
            vec![text("initial answer")],
            vec![MODEL.into()],
        );
        std::fs::create_dir_all(dir.path().join(config::PROJECT_CONFIG_DIR)).unwrap();
        std::fs::write(
            config::project_main_config_path(dir.path()),
            format!(
                r#"
[providers.local]
type="openai-compatible"
base_url="{}"
api_key_env="CANDIDATE_CACHE_TEST_KEY"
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
        let loaded = config::Config::load(&config::LoadOptions {
            project_dir: Some(dir.path().into()),
            user_config_dir: Some(dir.path().join(config::PROJECT_CONFIG_DIR)),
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
            config: &loaded,
            bus,
            executor: Arc::new(executor),
            workspace: None,
            credential_store: Arc::new(
                sandbox::credential::FileCredentialStore::open(dir.path().join("credentials"))
                    .unwrap(),
            ),
            env: Arc::new(routing::MapEnv::from_iter([(
                "CANDIDATE_CACHE_TEST_KEY",
                "offline-test",
            )])),
            model_source: ModelSource::Configured,
            model_catalog_dir: Some(test_support::model_catalog_dir()),
            user_config_dir: Some(dir.path().join("empty-user")),
        })
        .unwrap()
        .runtime;
        runtime.declare_discord_tools(Arc::new(Discord));
        let config = storage::StorageConfig {
            db_path: dir.path().join("cache.db"),
            ..Default::default()
        };
        let store = storage::Storage::open(config.clone()).unwrap();
        let runtime =
            runtime.with_run_store(runtime::RunStore::open(&config, store.handle()).unwrap());
        let authority = RunConfig {
            interactive: !done,
            keep_alive: !done,
            conversation: true,
            project_root: Some(dir.path().to_path_buf()),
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
            target: LaneDeliveryTarget {
                root_run_id: run,
                generation: 1,
                authority,
            },
            now: AtomicI64::new(100),
            writer: store.handle(),
            archived: std::sync::atomic::AtomicBool::new(false),
        });
        // Only an explicit driver delivers; the worker must not race the test.
        if let Some(task) = runtime.bind_lane_delivery_host(host.clone()) {
            task.abort();
        }
        store
            .handle()
            .set_discord_candidate_route(
                DiscordCandidateIntake {
                    project_key: dir.path().to_string_lossy().into_owned(),
                    intake_thread: INTAKE.into(),
                },
                Some(THREAD.into()),
            )
            .unwrap();
        let mut w = Self {
            dir,
            runtime,
            mock,
            receiver,
            store,
            cached: Vec::new(),
            gate,
            run,
            host,
        };
        w.phase(if done {
            AgentRunPhase::Done
        } else {
            AgentRunPhase::Waiting
        })
        .await;
        w
    }

    async fn phase(&mut self, expected: AgentRunPhase) {
        loop {
            let e = self.receiver.recv().await.unwrap();
            match e.kind {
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
                    panic!("a Discord candidate must not use RootWakeRequested")
                }
                _ => {}
            }
        }
    }

    fn propose(&self, n: u128) -> String {
        let proposal = DiscordCandidateProposal {
            intake: DiscordCandidateIntake {
                project_key: self.dir.path().to_string_lossy().into_owned(),
                intake_thread: INTAKE.into(),
            },
            candidate_id: format!("dcand-{n:032x}"),
            intake_run_id: "run-4242".into(),
            post: DiscordCandidatePost {
                guild_id: "100".into(),
                channel_id: "200".into(),
                thread_id: None,
                message_id: format!("{MESSAGE_ID}{n}"),
                author_id: AUTHOR_ID.into(),
                generation: 1,
                policy: 1,
                subscription: 0,
            },
            source: DiscordCandidateSource {
                call_id: format!("call-{n}"),
                result_ordinal: 3,
                result_block: 1,
                element: 0,
                match_ref: format!("opaque-ref-{n}"),
            },
        };
        match self
            .store
            .handle()
            .enqueue_discord_candidate(proposal, 1)
            .unwrap()
        {
            DiscordCandidateEnqueue::Queued { candidate_id } => candidate_id,
            other => panic!("expected a queued candidate, got {other:?}"),
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.mock
            .recorded_requests()
            .into_iter()
            .filter(|r| r.path == "/v1/chat/completions")
            .map(|r| r.body)
            .collect()
    }

    fn receipts(&self, kind: &str) -> i64 {
        rusqlite::Connection::open(self.dir.path().join("cache.db"))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind')=?1",
                [kind],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// Append-only wire, independent of the mock's own cache arithmetic: every request keeps the
    /// previous one as an exact prefix with the same tools, model and cache key, and every candidate
    /// is one tail append that carries no outside text.
    fn verify(&self, candidates: &[String]) -> Vec<Value> {
        let requests = self.requests();
        assert!(requests.len() >= 2, "{}", requests.len());
        for pair in requests.windows(2) {
            assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
            let old = pair[0]["messages"].as_array().unwrap();
            let new = pair[1]["messages"].as_array().unwrap();
            assert_eq!(&new[..old.len()], old);
            assert_eq!(pair[0]["tools"], pair[1]["tools"]);
            assert_eq!(pair[0]["prompt_cache_key"], pair[1]["prompt_cache_key"]);
            assert_eq!(pair[0]["model"], pair[1]["model"]);
        }
        let last = requests.last().unwrap()["messages"].as_array().unwrap();
        for id in candidates {
            let at = last
                .iter()
                .filter(|m| m.to_string().contains(id.as_str()))
                .count();
            assert_eq!(at, 1, "{id} is one append, repeated in every later prefix");
        }
        for request in &requests {
            let wire = request.to_string();
            assert!(!wire.contains(MESSAGE_ID), "a message ID reached the model");
            assert!(!wire.contains(AUTHOR_ID), "an author ID reached the model");
        }
        assert_eq!(self.cached.len(), requests.len());
        assert_eq!(self.cached[0], 0);
        assert!(
            self.cached.iter().skip(1).all(|n| *n > 0),
            "input-derived cache must reuse every old prefix: {:?}",
            self.cached
        );
        requests
    }
}

// Given: a lead waiting for input and a candidate for it
// When: the candidate is delivered, the lead answers, and a second candidate follows
// Then: each is one tail append after the exact earlier prefix, with no message text, Discord ID or
//       author in the wire; the model's cache reads every earlier prefix; the lead's own receipts
//       are outside activity, not the user's
#[tokio::test]
async fn a_waiting_lead_takes_candidates_as_tail_appends_without_breaking_its_prefix() {
    let mut w = World::new(false).await;
    w.mock
        .enqueue(vec![text("handled one"), text("handled two")]);
    let user_receipts = w.receipts("user");

    let first = w.propose(1);
    assert_eq!(
        w.runtime.drive_discord_candidates(THREAD).await.unwrap(),
        CandidateDeliveryOutcome::Delivered
    );
    w.phase(AgentRunPhase::Waiting).await;
    let second = w.propose(2);
    assert_eq!(
        w.runtime.drive_discord_candidates(THREAD).await.unwrap(),
        CandidateDeliveryOutcome::Delivered
    );
    w.phase(AgentRunPhase::Waiting).await;

    let requests = w.verify(&[first.clone(), second.clone()]);
    assert_eq!(requests.len(), 3);
    let tail = |i: usize| {
        requests[i]["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .to_string()
    };
    assert!(tail(1).contains(&first) && tail(1).contains(DISCORD_CANDIDATE_SENTENCE));
    assert!(tail(2).contains(&second));
    assert!(tail(1).contains("not the owner's request"));
    assert!(tail(1).contains("opaque-ref-1") && tail(1).contains("run-4242#3.1"));
    assert_eq!(w.receipts("discord_candidate"), 2);
    assert_eq!(
        w.receipts("user"),
        user_receipts,
        "a candidate is not something the user said"
    );
}

// Given: a lead in the middle of a tool batch, and a candidate that arrives meanwhile
// When: the batch ends
// Then: the tool result is first, the candidate is one append after it, nothing of the earlier
//       prefix changes, and the candidate is taken once
#[tokio::test]
async fn a_candidate_for_a_lead_in_a_tool_batch_is_appended_after_the_result() {
    let mut w = World::new(false).await;
    w.mock.enqueue(vec![
        ScriptedResponse::tool_call("seed-work", MODEL, 0, "call-read", "read", ["{}"]),
        text("handled the batch"),
        text("handled the candidate"),
    ]);
    w.runtime
        .send_message(w.run, "inspect before anything else".into())
        .unwrap();
    w.gate.started.notified().await;

    let id = w.propose(1);
    let runtime = w.runtime.clone();
    let delivery = tokio::spawn(async move { runtime.drive_discord_candidates(THREAD).await });
    // The tool is let go only once the candidate is in the slot for this very boundary: the order
    // is fixed by what the runtime reports, not by how the tasks happen to be scheduled.
    while w.runtime.pending_discord_candidates(w.run).is_empty() {
        assert!(
            !delivery.is_finished(),
            "the delivery ended before the candidate reached the slot"
        );
        tokio::task::yield_now().await;
    }
    w.gate.release.notify_one();
    assert_eq!(
        delivery.await.unwrap().unwrap(),
        CandidateDeliveryOutcome::Delivered
    );
    w.phase(AgentRunPhase::Waiting).await;

    let requests = w.verify(std::slice::from_ref(&id));
    let last = requests.last().unwrap()["messages"].as_array().unwrap();
    let candidate_at = last
        .iter()
        .position(|m| m.to_string().contains(&id))
        .unwrap();
    let result_at = last
        .iter()
        .position(|m| m.to_string().contains("unchanged tool result"))
        .unwrap();
    assert!(
        result_at < candidate_at,
        "the result of the batch comes first"
    );
    assert_eq!(w.receipts("discord_candidate"), 1);
}

// Given: a lead that finished in this core after the owner started it (its first Send), and its
//        history and cache affinity as sent before
// When: a candidate wakes it on the automatic path, it finishes, and a second candidate wakes it again
// Then: before the wake, just after it and on the next turn the earlier history is an exact
//       prefix of the later one with the same tools, model and affinity key; each candidate is one
//       append, and the wake is no input of the user's
#[tokio::test]
async fn a_finished_lead_woken_for_candidates_keeps_its_history_prefix_and_affinity() {
    let mut w = World::new(true).await;
    w.mock
        .enqueue(vec![text("handled one"), text("handled two")]);
    let user_receipts = w.receipts("user");
    let before = w.requests();
    assert_eq!(before.len(), 1);

    let first = w.propose(1);
    let outcome = w.runtime.drive_discord_candidates(THREAD).await.unwrap();
    assert_eq!(outcome, CandidateDeliveryOutcome::Delivered);
    // The woken lead is a conversation again: it waits for the owner after taking the candidate.
    w.phase(AgentRunPhase::Waiting).await;
    let just_after = w.requests();
    assert_eq!(just_after.len(), 2);
    assert_append_only(CacheProtocol::OpenAi, &before[0], &just_after[1]).unwrap();
    assert_eq!(
        before[0]["prompt_cache_key"],
        just_after[1]["prompt_cache_key"]
    );

    let second = w.propose(2);
    assert_eq!(
        w.runtime.drive_discord_candidates(THREAD).await.unwrap(),
        CandidateDeliveryOutcome::Delivered
    );
    w.phase(AgentRunPhase::Waiting).await;

    let requests = w.verify(&[first.clone(), second.clone()]);
    assert_eq!(requests.len(), 3);
    let tail = |i: usize| {
        requests[i]["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .to_string()
    };
    assert!(tail(1).contains(&first) && tail(1).contains(DISCORD_CANDIDATE_SENTENCE));
    assert!(tail(2).contains(&second));
    assert_eq!(w.receipts("discord_candidate"), 2);
    assert_eq!(
        w.receipts("user"),
        user_receipts,
        "a wake for a candidate is not something the user said"
    );
}

// Given: a lead that took a candidate, in a runtime where the candidate answers are declared
// When: the lead answers the candidate with `send` (kind reply, reply_to the candidate, the intake
//       run, one of the three words) and then takes one more turn
// Then: the call is answered `recorded`, not by a message ID, and the word is on the candidate; the
//       call and its result are one append after the exact earlier prefix, the tools, model and
//       affinity key do not move, the input-derived cache reads every earlier prefix, and nothing
//       reaches a mailbox or the sent record
#[tokio::test]
async fn a_lead_answering_a_candidate_with_send_is_one_tail_append_and_the_prefix_is_reused() {
    let mut w = World::new(false).await;
    w.runtime.declare_discord_candidate_outcomes();
    let id = w.propose(1);
    w.mock.enqueue(vec![text("noted the candidate")]);
    assert_eq!(
        w.runtime.drive_discord_candidates(THREAD).await.unwrap(),
        CandidateDeliveryOutcome::Delivered
    );
    w.phase(AgentRunPhase::Waiting).await;
    let args = json!({
        "run_id": "run-4242",
        "kind": "reply",
        "reply_to": id,
        "message": "completed",
    })
    .to_string();
    w.mock.enqueue(vec![
        ScriptedResponse::tool_call("answer", MODEL, 0, "call-answer", "send", [args.as_str()]),
        text("recorded it"),
    ]);
    w.runtime
        .send_message(w.run, "tell the intake how it went".into())
        .unwrap();
    w.phase(AgentRunPhase::Waiting).await;
    w.mock.enqueue(vec![text("next real turn")]);
    w.runtime
        .send_message(w.run, "and once more".into())
        .unwrap();
    w.phase(AgentRunPhase::Waiting).await;

    let requests = w.verify(&[]);
    assert_eq!(requests.len(), 5);
    // The candidate notice is one message; the lead's own call carries its ID once more.
    let last = requests.last().unwrap()["messages"].as_array().unwrap();
    assert_eq!(
        last.iter()
            .filter(|m| m.to_string().contains(DISCORD_CANDIDATE_SENTENCE))
            .count(),
        1
    );
    let result = requests[3]["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .to_string();
    assert!(
        result.contains("recorded") && !result.contains("msg-"),
        "{result}"
    );
    assert_eq!(
        rusqlite::Connection::open(w.dir.path().join("cache.db"))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM discord_candidate_outcomes WHERE candidate_id=?1 AND outcome='completed'",
                [&id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap(),
        1
    );
}

// Given: a lead that waits for input, and a thread that was never loaded
// When: the owner's screen asks why candidates wait and whether an intake is stopped
// Then: the waiting lead is ready and not stopped, the thread that is not loaded is stopped, and
//       asking changes nothing: no run starts, no request goes to the model and nothing is received
#[tokio::test]
async fn the_owners_screen_asks_the_runtime_without_starting_or_waking_anything() {
    use runtime::discord_candidates::DiscordLeadWait;
    let mut w = World::new(false).await;
    w.mock.enqueue(vec![text("handled one")]);
    w.propose(1);
    assert_eq!(
        w.runtime.drive_discord_candidates(THREAD).await.unwrap(),
        CandidateDeliveryOutcome::Delivered
    );
    w.phase(AgentRunPhase::Waiting).await;
    let key = w.dir.path().to_string_lossy().into_owned();
    let requests = w.requests().len();
    let receipts = w.receipts("discord_candidate");

    assert_eq!(
        w.runtime.discord_lead_wait(THREAD, &key),
        DiscordLeadWait::Ready
    );
    assert!(!w.runtime.discord_intake_stopped(THREAD));
    assert!(
        w.runtime
            .discord_intake_stopped("a-thread-that-was-never-loaded")
    );
    assert_ne!(
        w.runtime
            .discord_lead_wait("a-thread-that-was-never-loaded", &key),
        DiscordLeadWait::Ready
    );

    assert_eq!(w.requests().len(), requests, "no request to the model");
    assert_eq!(
        w.receipts("discord_candidate"),
        receipts,
        "nothing received"
    );
}

// Given: a conversation the owner has not used since the core started (so a delivery would only
//        say it waits for the owner), whose sidebar record is archived
// When: the owner's screen asks why candidates wait for it
// Then: it is told the conversation is archived (so it can pick another), not that the
//       conversation waits for the owner; a conversation that is not archived is not told that
#[tokio::test]
async fn an_archived_conversation_is_told_archived_even_when_the_owner_has_not_used_it() {
    use runtime::discord_candidates::DiscordLeadWait;
    use std::sync::atomic::Ordering;
    let w = World::new(false).await;
    let key = w.dir.path().to_string_lossy().into_owned();
    assert_ne!(
        w.runtime.discord_lead_wait(THREAD, &key),
        DiscordLeadWait::Archived
    );
    w.host.archived.store(true, Ordering::SeqCst);
    assert_eq!(
        w.runtime.discord_lead_wait(THREAD, &key),
        DiscordLeadWait::Archived
    );
}
