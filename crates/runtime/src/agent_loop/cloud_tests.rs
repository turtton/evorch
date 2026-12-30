//! A cloud run through the agent loop, with the real journal and a scripted environment.
//! Every wait is for the run's own end or for the call to reach a point in the dispatch.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use event_bus::{
    AgentRunPhase, Event, EventBus, EventKind, EventReceiver, LaneScope, LifecycleEvent, ToolEvent,
};
use providers::provider::claude_agent_sdk::{HeldCall, HeldTarget, HeldView};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, Role as MessageRole, ToolSpec};
use remote_exec::session::{RemoteCall, RemoteOutcome};
use serde_json::{Value, json};
use storage::cloud_ledger::CloudDispatchRead;

use crate::cloud_exec::testing::{self, ENVIRONMENT, FixedResolver, ScriptedDispatch, Stop};
use crate::cloud_exec::{CLOUD_REUSED_TOOL_ID, ENVIRONMENT_INTERRUPTED, RAN_IN_CLOUD};
use crate::restore::RunRestoreDescriptor;
use crate::{AgentRuntime, Role, RunConfig, RunId, StopScope};

#[path = "cloud_restart_tests.rs"]
mod restart;

struct Model {
    responses: Mutex<VecDeque<ChatResponse>>,
    observed: Mutex<Vec<Vec<Message>>>,
    /// The batch an SDK backend holds after the first request, when the model plays one.
    held: Option<HeldView>,
}

#[async_trait::async_trait]
impl crate::AgentModel for Model {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    async fn complete(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        messages: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, crate::RuntimeError> {
        self.observed.lock().unwrap().push(messages.to_vec());
        Ok(self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| text("done")))
    }

    fn take_sdk_answer(&self, _: &str) -> Option<String> {
        self.held.as_ref().map(|_| "local".to_owned())
    }

    fn take_sdk_rejection(&self, _: &str) -> Option<HeldView> {
        let first = self.observed.lock().unwrap().len() == 1;
        self.held.clone().filter(|_| first)
    }

    fn arm_sdk_release(&self, _: &str, _: providers::sdk_boundary::ReleaseFence) -> bool {
        self.held.is_some()
    }
}

fn response(content: Vec<ContentBlock>, finish_reason: FinishReason) -> ChatResponse {
    ChatResponse {
        usage_reported: true,
        message: Message {
            role: MessageRole::Assistant,
            content,
        },
        finish_reason,
        usage: providers::Usage::default(),
    }
}

fn text(text: &str) -> ChatResponse {
    response(
        vec![ContentBlock::Text { text: text.into() }],
        FinishReason::Stop,
    )
}

fn calls(calls: &[(&str, &str, Value)]) -> ChatResponse {
    let content = calls
        .iter()
        .map(|(id, name, input)| ContentBlock::ToolUse {
            id: (*id).into(),
            name: (*name).into(),
            input: input.clone(),
        })
        .collect();
    response(content, FinishReason::ToolUse)
}

/// The text and error flag of the result of `id` in a request.
fn result_of(messages: &[Message], id: &str) -> (String, bool) {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } if tool_call_id == id => match content.as_slice() {
                [providers::ToolResultContent::Text { text }] => Some((text.clone(), *is_error)),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_else(|| panic!("no text result for {id}"))
}

type Reply = Box<dyn Fn(&RemoteCall) -> RemoteOutcome + Send + Sync>;

struct Setup {
    responses: Vec<ChatResponse>,
    resolver: Option<FixedResolver>,
    store: bool,
    reply: Reply,
    extra: Option<Arc<dyn tools::Tool>>,
    held: Option<HeldView>,
    /// Each run gets a sandbox and a scratch of its own, as a confined Planner needs.
    sandboxed: bool,
    compaction: Option<config::CompactionConfig>,
}

/// The boundary is not enforced: these tests look at routing only.
struct Unconfined;

impl crate::SandboxFactory for Unconfined {
    fn build(
        &self,
        _: &crate::ExecutionPolicy,
        _: &crate::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            responses: Vec::new(),
            resolver: Some(FixedResolver::Cloud),
            store: true,
            reply: Box::new(|_| ScriptedDispatch::completed("remote body")),
            extra: None,
            held: None,
            sandboxed: false,
            compaction: None,
        }
    }
}

struct Harness {
    _dir: Option<tempfile::TempDir>,
    root: PathBuf,
    /// A directory outside the project that the run may use, with rules of its own.
    allowed: PathBuf,
    storage: storage::Storage,
    runtime: AgentRuntime,
    model: Arc<Model>,
    dispatch: Arc<ScriptedDispatch>,
    sent: Arc<Mutex<Vec<RemoteCall>>>,
    events: EventReceiver,
}

const NESTED_RULE: &str = "NESTED-PROJECT-RULE";
const ALLOWED_RULE: &str = "ALLOWED-DIRECTORY-RULE";

impl Harness {
    fn new(setup: Setup) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        Self {
            _dir: Some(dir),
            ..Self::open(&base, &base.join("cloud.db"), setup)
        }
    }

    /// A core over `database`, with its project below `base`.
    fn open(base: &Path, database: &Path, setup: Setup) -> Self {
        let root = base.join("project");
        let allowed = base.join("allowed");
        for (directory, rule) in [
            (root.join("sub"), NESTED_RULE),
            (allowed.clone(), ALLOWED_RULE),
        ] {
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("AGENTS.md"), rule).unwrap();
            std::fs::write(directory.join("file.txt"), "local body\n").unwrap();
        }
        let config = storage::StorageConfig {
            db_path: database.to_owned(),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(4096));
        let events = bus.subscribe();
        let mut executor = tools::ToolExecutor::with_standard_tools_in(
            bus.clone(),
            Arc::new(sandbox::DirectSandbox::new_unchecked()),
            Some(root.clone()),
        );
        executor.set_policy(sandbox::ApprovalPolicy::allow_all());
        if let Some(tool) = setup.extra {
            executor.register(tool).unwrap();
        }
        let model = Arc::new(Model {
            responses: Mutex::new(setup.responses.into()),
            observed: Mutex::default(),
            held: setup.held,
        });
        let rules = Arc::new(crate::RulesSource::new(
            crate::ProjectTrust::Approved,
            crate::RulesSettings {
                context_window_tokens: 1_000_000,
                response_headroom_tokens: 0,
                max_injection_bytes: 65536,
            },
            None,
            Some(root.clone()),
            None,
        ));
        let executor = Arc::new(executor);
        let runtime = if setup.sandboxed {
            let runtime = AgentRuntime::with_sandbox_factory(
                bus,
                executor,
                model.clone(),
                Arc::new(Unconfined),
            )
            .with_sandbox_root(root.clone());
            runtime.set_thread_scratch(Arc::new(crate::scratch::ThreadScratch::at(
                base.join("scratch"),
            )));
            runtime
        } else {
            AgentRuntime::new(bus, executor, model.clone())
        };
        let mut runtime = runtime.with_project_rules(rules);
        if let Some(compaction) = setup.compaction {
            runtime = runtime.with_compaction(compaction);
        }
        if setup.store {
            runtime =
                runtime.with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        }
        runtime.set_project_allowed_directories(root.clone(), vec![allowed.clone()]);
        let sent = Arc::new(Mutex::new(Vec::new()));
        let record = sent.clone();
        let reply = setup.reply;
        let dispatch = ScriptedDispatch::new(move |call| {
            record.lock().unwrap().push(call.clone());
            reply(call)
        });
        if let Some(resolver) = setup.resolver {
            assert!(testing::install(&runtime, resolver, dispatch.clone()));
        }
        Self {
            _dir: None,
            root,
            allowed,
            storage,
            runtime,
            model,
            dispatch,
            sent,
            events,
        }
    }

    fn config(&self) -> RunConfig {
        RunConfig {
            project_root: Some(self.root.clone()),
            ..Default::default()
        }
    }

    fn start(&self) -> RunId {
        self.runtime
            .delegate_chat("thread", Role::Worker, "go".into(), self.config())
            .unwrap()
    }

    /// The run's final phase, or why it failed.
    async fn end(&self, run: RunId) -> Result<AgentRunPhase, String> {
        self.runtime
            .wait(run)
            .await
            .map_err(|error| error.to_string())
    }

    /// Why the run failed, and every event published until then.
    async fn failure(&mut self, run: RunId) -> (String, Vec<Event>) {
        assert_eq!(self.end(run).await, Ok(AgentRunPhase::Error));
        let events = self.events.drain_pending_snapshot();
        let id = run.to_string();
        let reason = events
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to: AgentRunPhase::Error,
                    reason: Some(reason),
                    ..
                }) if *run_id == id => Some(reason.clone()),
                _ => None,
            })
            .expect("a failure reason");
        (reason, events)
    }

    /// A run that completes.
    async fn run(&self) -> RunId {
        let run = self.start();
        assert_eq!(self.end(run).await, Ok(AgentRunPhase::Done));
        run
    }

    fn requests(&self) -> Vec<Vec<Message>> {
        self.model.observed.lock().unwrap().clone()
    }

    /// The history the model was last sent.
    fn history(&self) -> Vec<Message> {
        self.requests().pop().expect("a request")
    }

    fn descriptor(&self, run: RunId) -> RunRestoreDescriptor {
        let store = self.runtime.shared.run_store.get().unwrap();
        let record = store.restore_record(run).unwrap().unwrap();
        serde_json::from_str(&record.config_json).unwrap()
    }

    /// The finished events of one call, in order.
    fn completed(events: &[Event], id: &str) -> Vec<(String, bool)> {
        events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Tool(ToolEvent::ToolCompleted {
                    call_id,
                    output,
                    is_error,
                    ..
                }) if call_id == id => Some((output.clone().unwrap_or_default(), *is_error)),
                _ => None,
            })
            .collect()
    }
}

#[tokio::test]
async fn an_environment_call_is_journaled_under_its_saved_id_and_sent_once() {
    let mut harness = Harness::new(Setup {
        responses: vec![calls(&[("c1", "read", json!({"path": "src/lib.rs"}))])],
        ..Default::default()
    });

    let run = harness.run().await;

    let sent = harness.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    // As the model gave it: no local root is put before the path.
    assert_eq!(sent[0].args, json!({"path": "src/lib.rs"}));
    let attempts = harness.dispatch.attempts();
    assert_eq!(attempts.len(), 1);
    let ledger = harness.descriptor(run).cloud_interruptions.unwrap();
    assert_eq!(ledger.run_id, run.to_string());
    assert_eq!(ledger.calls["c1"], attempts[0].interruption);
    let rows = harness
        .storage
        .handle()
        .cloud_dispatches_of_run(run.to_string())
        .unwrap();
    let [CloudDispatchRead::Readable(row)] = rows.as_slice() else {
        panic!("one row: {rows:?}");
    };
    assert_eq!(
        (row.call_id.as_str(), row.env_id.as_str(), row.incarnation),
        ("c1", ENVIRONMENT, 1)
    );
    assert_eq!(row.interruption, ledger.calls["c1"]);
    let history = result_of(&harness.history(), "c1");
    assert_eq!(history, ("remote body".into(), false));
    let events = harness.events.drain_pending_snapshot();
    assert_eq!(Harness::completed(&events, "c1"), [history]);
}

/// Stands for a tool that reads files of the core's machine and is not an environment tool.
struct CoreFileTool(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl tools::Tool for CoreFileTool {
    fn name(&self) -> &str {
        "browser_upload_file"
    }

    fn schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn permissions(&self) -> tools::Permissions {
        tools::Permissions::read_only()
    }

    async fn execute(&self, _: Value) -> Result<tools::ToolResult, tools::ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(tools::ToolResult::success("uploaded"))
    }
}

#[tokio::test]
async fn a_local_tool_of_the_core_machine_is_refused_by_name() {
    let ran = Arc::new(AtomicUsize::new(0));
    let harness = Harness::new(Setup {
        responses: vec![calls(&[("c1", "browser_upload_file", json!({}))])],
        extra: Some(Arc::new(CoreFileTool(ran.clone()))),
        ..Default::default()
    });
    let config = RunConfig {
        conversation: true,
        category: Some("conversation".into()),
        ..harness.config()
    };

    let run = harness
        .runtime
        .delegate_chat("thread", Role::Worker, "go".into(), config)
        .unwrap();

    assert_eq!(harness.end(run).await, Ok(AgentRunPhase::Done));
    let (text, is_error) = result_of(&harness.history(), "c1");
    assert!(
        is_error && text.contains("tools.browser_upload_file "),
        "{text}"
    );
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    assert_eq!(harness.dispatch.attempts(), []);
}

#[tokio::test]
async fn a_run_whose_binding_cannot_be_resolved_does_nothing() {
    for (resolver, lane, words) in [
        (FixedResolver::Fails, false, "the binding is unreadable"),
        (
            FixedResolver::Cloud,
            true,
            "cannot determine the lane's thread",
        ),
    ] {
        let mut harness = Harness::new(Setup {
            resolver: Some(resolver),
            responses: vec![calls(&[("c1", "shell", json!({"command": "true"}))])],
            ..Default::default()
        });
        let run = if lane {
            harness.runtime.delegate_background(
                Role::Worker,
                "go".into(),
                RunConfig {
                    lane_scope: Some(LaneScope::Lane),
                    ..harness.config()
                },
            )
        } else {
            harness.start()
        };

        let (error, _) = harness.failure(run).await;

        assert!(error.contains(words), "{error}");
        assert_eq!(harness.requests(), Vec::<Vec<Message>>::new());
        assert_eq!(harness.dispatch.attempts(), []);
    }
}

#[tokio::test]
async fn a_run_without_a_thread_or_lane_stays_local() {
    let harness = Harness::new(Setup {
        responses: vec![calls(&[("c1", "read", json!({"path": "sub/file.txt"}))])],
        ..Default::default()
    });

    let run = harness
        .runtime
        .delegate_background(Role::Worker, "go".into(), harness.config());

    assert_eq!(harness.end(run).await, Ok(AgentRunPhase::Done));
    let (text, _) = result_of(&harness.history(), "c1");
    assert!(text.contains("local body"), "{text}");
    assert_eq!(harness.dispatch.attempts(), []);
}

#[tokio::test]
async fn nothing_is_sent_without_a_durable_record() {
    for (store, call_id) in [(false, "c1".to_owned()), (true, "c".repeat(600))] {
        let harness = Harness::new(Setup {
            responses: vec![calls(&[(
                &call_id,
                "read",
                json!({"path": "sub/file.txt"}),
            )])],
            store,
            ..Default::default()
        });

        harness.run().await;

        let (text, is_error) = result_of(&harness.history(), &call_id);
        let words = if store {
            "could not be recorded"
        } else {
            "no saved interruption record"
        };
        assert!(is_error && text.contains(words), "{text}");
        assert!(!text.contains("local body"), "{text}");
        assert_eq!(harness.dispatch.sent(), []);
    }
}

#[tokio::test]
async fn an_interrupted_call_is_recorded_as_possibly_run() {
    for stop in [true, false] {
        let mut harness = Harness::new(Setup {
            responses: vec![calls(&[("c1", "shell", json!({"command": "true"}))])],
            ..Default::default()
        });
        harness.dispatch.stop_at("c1", Stop::AfterSend);
        let run = harness.start();
        harness.dispatch.stopped().await;

        if stop {
            harness.runtime.stop(run, StopScope::SelfOnly).unwrap();
        } else {
            harness.runtime.cancel(run).unwrap();
        }
        // Stopped or cancelled, whichever way the run reports it.
        let _ = harness.end(run).await;

        let events = harness.events.drain_pending_snapshot();
        assert_eq!(
            Harness::completed(&events, "c1"),
            [(ENVIRONMENT_INTERRUPTED.to_owned(), true)],
            "stop {stop}"
        );
        let saved = harness.descriptor(run);
        assert!(
            saved
                .interrupted_tool_calls
                .iter()
                .any(|call| call.call_id == "c1"),
            "{:?}",
            saved.interrupted_tool_calls
        );
        assert!(saved.cloud_interruptions.unwrap().calls.contains_key("c1"));
        assert_eq!(harness.dispatch.sent().len(), 1);
    }
}

#[tokio::test]
async fn a_call_whose_task_fails_is_recorded_as_possibly_run() {
    let mut harness = Harness::new(Setup {
        responses: vec![calls(&[("c1", "shell", json!({"command": "true"}))])],
        reply: Box::new(|_| panic!("arranged failure of the dispatch")),
        ..Default::default()
    });

    let run = harness.run().await;

    let expected = (ENVIRONMENT_INTERRUPTED.to_owned(), true);
    assert_eq!(result_of(&harness.history(), "c1"), expected);
    let events = harness.events.drain_pending_snapshot();
    assert_eq!(Harness::completed(&events, "c1"), [expected]);
    let saved = harness.descriptor(run);
    assert_eq!(
        saved
            .interrupted_tool_calls
            .iter()
            .map(|call| call.call_id.as_str())
            .collect::<Vec<_>>(),
        ["c1"]
    );
}

/// A tool of the core whose own error is, word for word, the fixed cloud text. It takes
/// the name of a tool the conversation role may call, and has no access that would keep it
/// out of a cloud run.
struct SameWords;

#[async_trait::async_trait]
impl tools::Tool for SameWords {
    fn name(&self) -> &str {
        "browser_snapshot"
    }

    fn schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn permissions(&self) -> tools::Permissions {
        tools::Permissions {
            fs_read: false,
            fs_write: false,
            process_spawn: false,
            network: true,
        }
    }

    async fn execute(&self, _: Value) -> Result<tools::ToolResult, tools::ToolError> {
        Ok(tools::ToolResult::error(ENVIRONMENT_INTERRUPTED))
    }
}

#[tokio::test]
async fn the_fixed_text_from_another_call_is_an_ordinary_error() {
    for resolver in [None, Some(FixedResolver::Cloud)] {
        let local = resolver.is_none();
        let harness = Harness::new(Setup {
            resolver,
            responses: vec![calls(&[("c1", "browser_snapshot", json!({}))])],
            extra: Some(Arc::new(SameWords)),
            ..Default::default()
        });
        let config = RunConfig {
            conversation: true,
            category: Some("conversation".into()),
            ..harness.config()
        };

        let run = harness
            .runtime
            .delegate_chat("thread", Role::Worker, "go".into(), config)
            .unwrap();
        assert_eq!(harness.end(run).await, Ok(AgentRunPhase::Done));

        assert_eq!(
            result_of(&harness.history(), "c1"),
            (ENVIRONMENT_INTERRUPTED.to_owned(), true)
        );
        let saved = harness.descriptor(run);
        assert_eq!(saved.interrupted_tool_calls, []);
        assert_eq!(saved.cloud_interruptions.is_none(), local);
    }
}

#[tokio::test]
async fn an_unproven_stop_is_an_error_in_the_event_and_the_history() {
    let unproven = |content: String| {
        Box::new(move |_: &RemoteCall| {
            let RemoteOutcome::Completed { result, .. } =
                ScriptedDispatch::completed(content.clone())
            else {
                unreachable!("a completed result")
            };
            RemoteOutcome::Completed {
                result,
                settled: false,
                recovered: false,
            }
        }) as Reply
    };
    for publishable in [true, false] {
        let mut harness = Harness::new(Setup {
            responses: vec![calls(&[("c1", "shell", json!({"command": "true"}))])],
            reply: unproven("line\n".repeat(8000)),
            ..Default::default()
        });
        if !publishable {
            // A boundary whose artifact directory cannot be made: the first publication
            // of the large result fails.
            let boundary = harness.root.join("sealed");
            std::fs::create_dir(&boundary).unwrap();
            std::fs::write(boundary.join(".benchmark-tool-output"), "").unwrap();
            harness
                .runtime
                .shared
                .executor
                .lock()
                .unwrap()
                .set_workspace_boundary(boundary)
                .unwrap();
        }

        harness.run().await;

        let (text, is_error) = result_of(&harness.history(), "c1");
        assert!(is_error, "{text}");
        assert!(text.contains("has not proven this call stopped"), "{text}");
        let events = harness.events.drain_pending_snapshot();
        let completed = Harness::completed(&events, "c1");
        assert_eq!(completed.len(), 1);
        assert!(completed[0].1);
        assert!(completed[0].0.contains("has not proven this call stopped"));
    }
}

/// Returns once the run's turn is over and it waits for its user.
async fn waiting(events: &mut EventReceiver, run: RunId) {
    let id = run.to_string();
    loop {
        let event = events.recv().await.expect("the run is still publishing");
        let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = event.kind
        else {
            continue;
        };
        if run_id != id {
            continue;
        }
        match to {
            AgentRunPhase::Waiting => return,
            AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped => {
                panic!("the run ended as {to:?}: {reason:?}")
            }
            AgentRunPhase::Pending | AgentRunPhase::Running => {}
        }
    }
}

/// Call `shell` under `call_id` on the live run's own executor, and return what it is told.
async fn call_route(harness: &Harness, run: RunId, call_id: &str) -> String {
    let executor = harness
        .runtime
        .shared
        .restart_shell_executors
        .lock()
        .unwrap()
        .get(&run)
        .and_then(std::sync::Weak::upgrade)
        .expect("a live run");
    let context = tools::ToolExecutionContext {
        run_id: run.to_string(),
        ..Default::default()
    };
    executor
        .execute(&context, "shell", call_id, json!({"command": "true"}))
        .await
        .unwrap()
        .content
}

#[tokio::test]
async fn a_permission_that_was_not_used_ends_with_its_batch() {
    // The arguments do not validate, so the call never reaches the route.
    let mut harness = Harness::new(Setup {
        responses: vec![calls(&[("c1", "shell", json!({"command": 5}))])],
        ..Default::default()
    });
    let interactive = RunConfig {
        interactive: true,
        ..harness.config()
    };
    let run = harness
        .runtime
        .delegate_chat("thread", Role::Worker, "go".into(), interactive)
        .unwrap();
    waiting(&mut harness.events, run).await;

    let text = call_route(&harness, run, "c1").await;

    assert!(text.contains("no saved interruption record"), "{text}");
    assert_eq!(harness.dispatch.attempts(), []);
    assert!(
        harness
            .descriptor(run)
            .cloud_interruptions
            .unwrap()
            .calls
            .contains_key("c1")
    );
    harness.runtime.cancel(run).unwrap();
    let _ = harness.end(run).await;
}

/// The batch is part of the history although nothing of it runs, so its ids are kept.
#[tokio::test]
async fn a_rejected_sdk_batch_keeps_its_id_and_is_never_sent() {
    let held = HeldView {
        target: HeldTarget {
            profile: "local".into(),
            model: "model".into(),
        },
        calls: vec![HeldCall {
            call_id: "x1".into(),
            content: "<tool_use_error>Error: No such tool available</tool_use_error>".into(),
            is_error: true,
        }],
    };
    let harness = Harness::new(Setup {
        responses: vec![calls(&[("x1", providers::SDK_UNAVAILABLE_TOOL, json!({}))])],
        held: Some(held),
        ..Default::default()
    });

    let run = harness.run().await;

    let ledger = harness.descriptor(run).cloud_interruptions.unwrap();
    assert_eq!(ledger.calls.keys().collect::<Vec<_>>(), ["x1"]);
    assert!(result_of(&harness.history(), "x1").1);
    assert_eq!(harness.dispatch.attempts(), []);
}

#[tokio::test]
async fn a_confined_planner_reaches_no_environment_tool() {
    let harness = Harness::new(Setup {
        responses: vec![calls(&[("c1", "shell", json!({"command": "true"}))])],
        sandboxed: true,
        ..Default::default()
    });
    let config = RunConfig {
        planner_scratch: true,
        ..harness.config()
    };

    let run = harness
        .runtime
        .delegate_chat("thread", Role::Planner, "go".into(), config)
        .unwrap();

    assert_eq!(harness.end(run).await, Ok(AgentRunPhase::Done));
    let (text, is_error) = result_of(&harness.history(), "c1");
    assert!(is_error && text.contains("scratch-only limits"), "{text}");
    assert_eq!(harness.dispatch.attempts(), []);
}

#[tokio::test]
async fn an_environment_call_touches_no_local_path() {
    let steps = |root: &Path, allowed: &Path| {
        vec![
            calls(&[("c1", "read", json!({"path": allowed.join("file.txt")}))]),
            calls(&[("c2", "read", json!({"path": root.join("sub/file.txt")}))]),
            calls(&[(
                "c3",
                "edit",
                json!({"path": root.join("sub/file.txt"),
                       "old_string": "local body", "new_string": "edited"}),
            )]),
            calls(&[("c4", "shell", json!({"command": "true", "cwd": allowed}))]),
        ]
    };
    for resolver in [FixedResolver::Local, FixedResolver::Cloud] {
        let mut harness = Harness::new(Setup {
            resolver: Some(resolver),
            ..Default::default()
        });
        *harness.model.responses.lock().unwrap() = steps(&harness.root, &harness.allowed).into();

        let run = harness.run().await;

        let history = format!("{:?}", harness.history());
        let local = resolver == FixedResolver::Local;
        // The local control shows that these calls do select rules when they run here.
        assert_eq!(history.contains(NESTED_RULE), local, "{resolver:?}");
        assert_eq!(history.contains(ALLOWED_RULE), local, "{resolver:?}");
        assert_eq!(harness.dispatch.sent().len(), if local { 0 } else { 4 });
        let saved = harness.descriptor(run);
        assert_eq!(saved.project_rule_injections.is_empty(), !local);
        let events = harness.events.drain_pending_snapshot();
        assert_eq!(Harness::completed(&events, "c4").len(), 1);
    }
}

#[tokio::test]
async fn a_response_that_reuses_a_call_id_is_refused_whole() {
    for second in [
        // Repeated within the response.
        calls(&[
            ("c2", "read", json!({"path": "a"})),
            ("c2", "read", json!({"path": "b"})),
        ]),
        // Used by the history.
        calls(&[
            ("c1", "read", json!({"path": "a"})),
            ("c3", "read", json!({"path": "b"})),
        ]),
    ] {
        let mut harness = Harness::new(Setup {
            responses: vec![
                calls(&[("c1", "read", json!({"path": "src/lib.rs"}))]),
                second,
            ],
            ..Default::default()
        });

        let run = harness.start();

        let (error, events) = harness.failure(run).await;
        assert!(error.contains(CLOUD_REUSED_TOOL_ID), "{error}");
        assert_eq!(harness.requests().len(), 2);
        assert_eq!(harness.dispatch.attempts().len(), 1);
        let ledger = harness.descriptor(run).cloud_interruptions.unwrap();
        assert_eq!(ledger.calls.keys().collect::<Vec<_>>(), ["c1"]);
        let started = events
            .iter()
            .filter(|event| matches!(event.kind, EventKind::Tool(ToolEvent::ToolStarted { .. })))
            .count();
        assert_eq!(started, 1, "none of the refused calls started");
    }
}
