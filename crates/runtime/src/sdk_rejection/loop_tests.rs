//! The agent loop around a rejected SDK batch, with a model that plays the provider's part: it
//! answers with the reserved-name batch, holds it, takes the one fence the runtime arms and
//! answers the release. Nothing here starts a process.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use event_bus::{AgentRunPhase, EventBus, EventKind, LifecycleEvent};
use providers::provider::claude_agent_sdk::{HeldCall, HeldTarget, HeldView};
use providers::sdk_boundary::ReleaseFence;
use providers::{ChatResponse, ContentBlock, FinishReason, Message, Role as MessageRole, Usage};
use tokio::sync::Notify;
use tools::{Permissions, Tool, ToolError, ToolExecutor, ToolResult};

use super::*;
use crate::{AgentModel, AgentRuntime, Role, RunConfig, RunId, RuntimeError};

const REJECTION: &str = "<tool_use_error>Error: No such tool available: GetTask</tool_use_error>";

fn reply(content: Vec<ContentBlock>, finish_reason: FinishReason, tokens: u64) -> ChatResponse {
    ChatResponse {
        usage_reported: true,
        message: Message {
            role: MessageRole::Assistant,
            content,
        },
        finish_reason,
        usage: Usage {
            input_tokens: tokens,
            ..Usage::default()
        },
    }
}

fn text(answer: &str) -> ChatResponse {
    reply(
        vec![ContentBlock::Text {
            text: answer.into(),
        }],
        FinishReason::Stop,
        0,
    )
}

fn call(id: &str, name: &str) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input: serde_json::json!({"id": "1"}),
    }
}

/// A call of the host tool [`Recorder`], told apart from any other by its input.
fn call_with(id: &str, name: &str, input: serde_json::Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
    }
}

fn recorded_call(id: &str, tag: &str) -> ChatResponse {
    reply(
        vec![call_with(id, "read", serde_json::json!({ "tag": tag }))],
        FinishReason::ToolUse,
        0,
    )
}

/// A host tool that records every input it is run with: what was and was not executed.
struct Recorder(Arc<Mutex<Vec<serde_json::Value>>>);

#[async_trait::async_trait]
impl Tool for Recorder {
    fn name(&self) -> &str {
        "read"
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }

    async fn execute(&self, args: serde_json::Value) -> Result<ToolResult, ToolError> {
        self.0.lock().unwrap().push(args);
        Ok(ToolResult::success("recorded"))
    }
}

fn batch(ids: &[&str], tokens: u64) -> ChatResponse {
    reply(
        ids.iter()
            .map(|id| call(id, providers::SDK_UNAVAILABLE_TOOL))
            .collect(),
        FinishReason::ToolUse,
        tokens,
    )
}

fn held(ids: &[&str]) -> HeldView {
    HeldView {
        target: HeldTarget {
            profile: "local".into(),
            model: "model".into(),
        },
        calls: ids
            .iter()
            .map(|id| HeldCall {
                call_id: (*id).into(),
                content: REJECTION.into(),
                is_error: true,
            })
            .collect(),
    }
}

/// The provider, as far as the runtime can tell: answers from a script, holds a rejection after
/// the first answer until the second request, and records what it was asked and armed with.
struct Provider {
    script: Mutex<VecDeque<ChatResponse>>,
    held: Mutex<Option<HeldView>>,
    answered: bool,
    arm_succeeds: bool,
    /// The answer (1-based) the provider holds a rejection for; any other answer holds none.
    held_at: usize,
    /// The second request waits here, announced on `in_flight`, until the test lets it go.
    hold_release: bool,
    in_flight: Notify,
    proceed: Notify,
    asked: Mutex<Vec<Vec<Message>>>,
    fence: Mutex<Option<ReleaseFence>>,
    rejection_reads: AtomicUsize,
}

impl Provider {
    fn new(script: Vec<ChatResponse>, held: Option<HeldView>) -> Self {
        Self {
            script: Mutex::new(script.into()),
            held: Mutex::new(held),
            answered: true,
            arm_succeeds: true,
            held_at: 1,
            hold_release: false,
            in_flight: Notify::new(),
            proceed: Notify::new(),
            asked: Mutex::default(),
            fence: Mutex::default(),
            rejection_reads: AtomicUsize::new(0),
        }
    }

    fn asked(&self) -> Vec<Vec<Message>> {
        self.asked.lock().unwrap().clone()
    }

    fn fence(&self) -> Option<ReleaseFence> {
        self.fence.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl AgentModel for Provider {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "model".into()
    }

    async fn complete(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        messages: &[Message],
        _: &[providers::ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        let request = {
            let mut asked = self.asked.lock().unwrap();
            asked.push(messages.to_vec());
            asked.len()
        };
        if request >= 2 && self.hold_release {
            self.in_flight.notify_one();
            self.proceed.notified().await;
        }
        Ok(self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .expect("a scripted answer"))
    }

    fn take_sdk_answer(&self, _: &str) -> Option<String> {
        self.answered.then(|| "local".to_owned())
    }

    fn take_sdk_rejection(&self, _: &str) -> Option<HeldView> {
        self.rejection_reads.fetch_add(1, Ordering::SeqCst);
        if self.asked.lock().unwrap().len() != self.held_at {
            return None;
        }
        self.held.lock().unwrap().clone()
    }

    fn arm_sdk_release(&self, _: &str, fence: ReleaseFence) -> bool {
        *self.fence.lock().unwrap() = Some(fence);
        self.arm_succeeds
    }
}

struct World {
    _dir: tempfile::TempDir,
    _storage: storage::Storage,
    runtime: AgentRuntime,
    events: event_bus::EventReceiver,
    provider: Arc<Provider>,
    /// What the host tool `read` was run with, when the world has it.
    recorded: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl World {
    fn new(provider: Provider, with_store: bool) -> Self {
        Self::build(provider, with_store, false)
    }

    /// A world whose executor has the host tool `read`, which records its inputs.
    fn recording(provider: Provider) -> Self {
        Self::build(provider, true, true)
    }

    fn recorded(&self) -> Vec<serde_json::Value> {
        self.recorded.lock().unwrap().clone()
    }

    fn build(provider: Provider, with_store: bool, record: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("rejection.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(1024));
        let events = bus.subscribe();
        let provider = Arc::new(provider);
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let mut executor = ToolExecutor::new(bus.clone());
        if record {
            executor = executor.with_policy(sandbox::ApprovalPolicy::allow_all());
            executor
                .register(Arc::new(Recorder(recorded.clone())))
                .unwrap();
        }
        let mut runtime = AgentRuntime::new(bus, Arc::new(executor), provider.clone());
        if with_store {
            runtime =
                runtime.with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        }
        Self {
            _dir: dir,
            _storage: storage,
            runtime,
            events,
            provider,
            recorded,
        }
    }

    /// Makes the checkpoint writes that match `condition` fail with a real SQLITE_FULL.
    fn fill_checkpoints(&self, condition: &str) {
        rusqlite::Connection::open(self._dir.path().join("rejection.db"))
            .unwrap()
            .execute_batch(&format!(
                "CREATE TABLE full_probe(id INTEGER PRIMARY KEY AUTOINCREMENT);
                 INSERT INTO full_probe(id) VALUES(9223372036854775807);
                 CREATE TRIGGER disk_full BEFORE UPDATE ON run_contexts
                 WHEN NEW.terminal_phase = 'Checkpoint' AND {condition}
                 BEGIN INSERT INTO full_probe(id) VALUES(NULL); END;"
            ))
            .unwrap();
    }

    fn chat(&self, config: RunConfig) -> RunId {
        self.runtime
            .delegate_chat(
                "rejection",
                Role::Worker,
                "go".into(),
                RunConfig {
                    conversation: true,
                    interactive: true,
                    keep_alive: true,
                    ..config
                },
            )
            .unwrap()
    }

    /// Waits for `run` to reach `phase` and returns the reason it gave.
    async fn until(&mut self, run: RunId, phase: AgentRunPhase) -> String {
        loop {
            let event = self.events.recv().await.expect("the bus stays open");
            if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) = event.kind
                && run_id == run.to_string()
            {
                if to == phase {
                    return reason.unwrap_or_default();
                }
                assert!(
                    !matches!(
                        to,
                        AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                    ),
                    "ended as {to:?} while waiting for {phase:?}: {reason:?}"
                );
            }
        }
    }

    /// The history the run saved last.
    fn saved(&self, run: RunId) -> Vec<Message> {
        let record = self
            .runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(run)
            .unwrap()
            .unwrap();
        serde_json::from_str(&record.messages_json).unwrap()
    }
}

// Given: a model whose first answer is a batch of the reserved name that the provider holds
// When: the run commits it and the provider is released
// Then: the history is the user's input, the pair and the answer to the release; the release
//       request carried exactly the committed history; the fence was armed once and the batch was
//       read from the provider once for each answer; nothing of it is pending any more
#[tokio::test]
async fn a_held_batch_is_committed_saved_and_released_once() {
    let provider = Provider::new(
        vec![batch(&["toolu_a", "toolu_b"], 0), text("done")],
        Some(held(&["toolu_a", "toolu_b"])),
    );
    let mut world = World::new(provider, true);
    let run = world.chat(RunConfig::default());
    world.until(run, AgentRunPhase::Waiting).await;
    let asked = world.provider.asked();
    assert_eq!(asked.len(), 2);
    assert_eq!(
        asked[1].len(),
        4,
        "the input, the batch and a result for each of its calls"
    );
    let saved = world.saved(run);
    assert_eq!(saved.len(), 5);
    assert_eq!(
        saved[..4],
        asked[1][..],
        "the release carried what was saved"
    );
    assert!(
        !pending(&saved, Extent::Whole),
        "the answer ended the window"
    );
    assert!(world.provider.fence().is_some());
    assert_eq!(world.provider.rejection_reads.load(Ordering::SeqCst), 2);
    world.runtime.stop(run, crate::StopScope::SelfOnly).unwrap();
    world.until(run, AgentRunPhase::Stopped).await;
}

// Given: an answer that is not the SDK's
// When: it is handled
// Then: the provider's hold is never read
#[tokio::test]
async fn only_an_sdk_answer_can_carry_a_held_batch() {
    let mut provider = Provider::new(vec![text("plain")], Some(held(&["toolu_a"])));
    provider.answered = false;
    let mut world = World::new(provider, true);
    let run = world.chat(RunConfig::default());
    world.until(run, AgentRunPhase::Waiting).await;
    assert_eq!(world.provider.rejection_reads.load(Ordering::SeqCst), 0);
    assert!(world.provider.fence().is_none());
    world.runtime.stop(run, crate::StopScope::SelfOnly).unwrap();
    world.until(run, AgentRunPhase::Stopped).await;
}

// Given: an SDK answer that uses the reserved name while the provider holds nothing, and one whose
//        calls are not the held ones
// When: it is handled
// Then: the run ends in an error, nothing of it enters the history and nothing is released
#[tokio::test]
async fn an_answer_that_does_not_match_the_held_batch_is_not_committed() {
    for (script, held) in [
        (batch(&["toolu_a"], 0), None),
        (batch(&["toolu_x"], 0), Some(held(&["toolu_a"]))),
        (
            reply(
                vec![
                    call("toolu_a", providers::SDK_UNAVAILABLE_TOOL),
                    call("toolu_b", "read"),
                ],
                FinishReason::ToolUse,
                0,
            ),
            Some(held(&["toolu_a"])),
        ),
    ] {
        let mut world = World::new(Provider::new(vec![script], held), true);
        let run = world.chat(RunConfig::default());
        let reason = world.until(run, AgentRunPhase::Error).await;
        assert!(reason.contains("has not been released"), "{reason}");
        assert_eq!(world.provider.asked().len(), 1);
        assert!(world.provider.fence().is_none());
        assert!(
            world
                .saved(run)
                .iter()
                .all(|message| message.content.iter().all(|block| !matches!(
                    block,
                    ContentBlock::ToolUse { name, .. } if name == providers::SDK_UNAVAILABLE_TOOL
                ))),
            "no pair in the saved history"
        );
    }
}

// Given: a run that has no store to save the pair in
// When: the provider's answer is a held batch
// Then: the pair is not confirmed saved, so it is not released: one request, nothing armed
#[tokio::test]
async fn a_pair_that_cannot_be_saved_is_not_released() {
    let mut world = World::new(
        Provider::new(vec![batch(&["toolu_a"], 0)], Some(held(&["toolu_a"]))),
        false,
    );
    let run = world
        .runtime
        .delegate_background(Role::Worker, "go".into(), RunConfig::default());
    let reason = world.until(run, AgentRunPhase::Error).await;
    assert!(reason.contains("not confirmed saved"), "{reason}");
    assert_eq!(world.provider.asked().len(), 1);
    assert!(world.provider.fence().is_none());
}

// Given: a store that is full for the checkpoint of the pair, or of the answer to the release
// When: the run ends because that save is not confirmed
// Then: the reason carries the storage error behind it
#[tokio::test]
async fn an_unsaved_rejection_names_the_storage_error() {
    for (release, expected) in [(false, NOT_SAVED), (true, RELEASE_NOT_SAVED)] {
        let mut provider = Provider::new(
            vec![batch(&["toolu_a"], 0), text("done")],
            Some(held(&["toolu_a"])),
        );
        provider.hold_release = release;
        let mut world = World::new(provider, true);
        if !release {
            // The initial context holds the input alone, so only the pair's save fails.
            world.fill_checkpoints("NEW.message_count > 1");
        }
        let run = world.chat(RunConfig::default());
        if release {
            world.provider.in_flight.notified().await;
            world.fill_checkpoints("1");
            world.provider.proceed.notify_one();
        }
        let reason = world.until(run, AgentRunPhase::Error).await;
        assert!(reason.starts_with(expected), "{reason}");
        assert!(
            reason.contains("SQLite error: database or disk is full"),
            "{reason}"
        );
        assert_eq!(world.provider.asked().len(), 1 + usize::from(release));
    }
}

// Given: a provider that no longer holds the batch when the release is armed
// When: the run is about to release
// Then: it ends in an error and sends nothing
#[tokio::test]
async fn a_release_that_cannot_be_armed_is_not_sent() {
    let mut provider = Provider::new(
        vec![batch(&["toolu_a"], 0), text("never")],
        Some(held(&["toolu_a"])),
    );
    provider.arm_succeeds = false;
    let mut world = World::new(provider, true);
    let run = world.chat(RunConfig::default());
    let reason = world.until(run, AgentRunPhase::Error).await;
    assert!(reason.contains("has not been released"), "{reason}");
    assert_eq!(world.provider.asked().len(), 1);
    assert!(
        pending(&world.saved(run), Extent::Whole),
        "the pair stays the end of the saved history"
    );
}

// Given: a release request that is in flight, its fence read the way the provider reads it
// When: the fence is evaluated before and after a Stop, a Cancel, or a clean retirement
// Then: it allows the release until then and never afterwards, whichever of them came, and the run
//       ends with the saved history still ending in the pair
#[tokio::test]
#[cfg_attr(
    not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))),
    ignore = "a clean stop needs Linux or aarch64-darwin"
)]
async fn the_fence_follows_stop_cancel_and_clean_retirement() {
    enum Stop {
        Operator,
        Cancel,
        Retire,
    }
    for how in [Stop::Operator, Stop::Cancel, Stop::Retire] {
        let mut provider = Provider::new(
            vec![batch(&["toolu_a"], 0), text("never answered")],
            Some(held(&["toolu_a"])),
        );
        provider.hold_release = true;
        let world = World::new(provider, true);
        let run = world.chat(RunConfig::default());
        world.provider.in_flight.notified().await;
        let fence = world.provider.fence().expect("armed");
        assert!(fence.reserve(), "nothing stopped yet");
        match how {
            Stop::Operator => world.runtime.stop(run, crate::StopScope::SelfOnly).unwrap(),
            Stop::Cancel => world.runtime.cancel(run).unwrap(),
            Stop::Retire => {
                let attempt = world.runtime.begin_clean_stop().unwrap();
                world.runtime.retire_clean_stop(&attempt).unwrap();
            }
        }
        assert!(!fence.reserve(), "stopped: the release must not be written");
        world.provider.proceed.notify_one();
        if matches!(how, Stop::Retire) {
            world.runtime.join_clean_stop_runs().await.unwrap();
        } else {
            world.runtime.wait(run).await.unwrap();
        }
        assert!(
            pending(&world.saved(run), Extent::Whole),
            "the saved history ends in the pair"
        );
        assert_eq!(
            world.provider.asked().len(),
            2,
            "no request after the one in flight"
        );
    }
}

// Given: a run whose token budget is spent by the answer that carried the batch
// When: the answer is handled
// Then: the run ends before the pair is committed: nothing is armed or asked again, and the saved
//       history holds no pair, so it is continued as any run that stopped on its budget
#[tokio::test]
async fn a_budget_spent_by_the_batch_answer_ends_the_run_before_the_pair_is_committed() {
    let mut world = World::new(
        Provider::new(
            vec![batch(&["toolu_a"], 1_000), text("never")],
            Some(held(&["toolu_a"])),
        ),
        true,
    );
    let run = world.chat(RunConfig {
        budget: crate::budget_tracker::BudgetSettings {
            max_tokens: crate::budget_tracker::ResourceLimit::Bounded(5),
            ..Default::default()
        },
        ..Default::default()
    });
    world.until(run, AgentRunPhase::Error).await;
    assert_eq!(world.provider.asked().len(), 1);
    assert!(world.provider.fence().is_none());
    let saved = world.saved(run);
    assert!(!pending(&saved, Extent::Whole), "{saved:?}");
}

// Given: an answer to the release that repeats a tool call ID
// When: it is handled
// Then: nothing of it is added to the history or dispatched, the run ends in an error and the saved
//       history still ends in the pair
#[tokio::test]
async fn an_answer_to_the_release_that_repeats_an_id_is_not_committed() {
    let repeated = reply(
        vec![call("toolu_dup", "read"), call("toolu_dup", "read")],
        FinishReason::ToolUse,
        0,
    );
    let mut world = World::new(
        Provider::new(
            vec![batch(&["toolu_a"], 0), repeated],
            Some(held(&["toolu_a"])),
        ),
        true,
    );
    let run = world.chat(RunConfig::default());
    let reason = world.until(run, AgentRunPhase::Error).await;
    assert!(reason.contains("repeats a tool call ID"), "{reason}");
    assert_eq!(world.provider.asked().len(), 2);
    let saved = world.saved(run);
    assert!(pending(&saved, Extent::Whole), "{saved:?}");
    assert_eq!(saved.len(), 3, "the input and the pair, nothing more");
}

// Given: an SDK answer sequence of a host call A, a held batch B, and after its release a host call C
//        and then a call that reuses A's ID with A's input
// When: the run handles the answers
// Then: A and C run once each and A is not run again, the run ends before the reused call is
//       recorded, and the saved history ends in C's result
#[tokio::test]
async fn an_sdk_answer_that_reuses_an_id_of_the_history_is_not_run() {
    let mut provider = Provider::new(
        vec![
            recorded_call("toolu_a", "A"),
            batch(&["toolu_b"], 0),
            recorded_call("toolu_c", "C"),
            recorded_call("toolu_a", "A"),
            text("never"),
        ],
        Some(held(&["toolu_b"])),
    );
    provider.held_at = 2;
    let mut world = World::recording(provider);
    let run = world.chat(RunConfig::default());
    let reason = world.until(run, AgentRunPhase::Error).await;
    assert_eq!(reason, SDK_REUSED_TOOL_ID);
    assert_eq!(
        world.recorded(),
        [
            serde_json::json!({"tag": "A"}),
            serde_json::json!({"tag": "C"})
        ],
        "A and C ran once each; the repeated A did not run"
    );
    assert_eq!(world.provider.asked().len(), 4, "nothing after the repeat");
    let saved = world.saved(run);
    let last = saved.last().expect("a history");
    assert!(
        matches!(&last.content[..], [ContentBlock::ToolResult { tool_call_id, .. }] if tool_call_id == "toolu_c"),
        "the history ends in C's result: {saved:?}"
    );
    assert_eq!(
        saved
            .iter()
            .flat_map(|message| &message.content)
            .filter(|block| matches!(block, ContentBlock::ToolUse { id, .. } if id == "toolu_a"))
            .count(),
        1,
        "the repeated call was not added to the history"
    );
}

// Given: the answer to a release that reuses the ID of the batch it released
// When: the run handles it
// Then: it ends with the release's own reason, nothing is run, and the saved history still ends in
//       the pair
#[tokio::test]
async fn the_answer_to_a_release_that_reuses_the_released_id_is_not_run() {
    let world_script = vec![batch(&["toolu_b"], 0), recorded_call("toolu_b", "B")];
    let mut world = World::recording(Provider::new(world_script, Some(held(&["toolu_b"]))));
    let run = world.chat(RunConfig::default());
    let reason = world.until(run, AgentRunPhase::Error).await;
    assert_eq!(reason, SDK_RELEASE_DUPLICATE_TOOL_ID);
    assert!(world.recorded().is_empty(), "nothing was run");
    assert!(pending(&world.saved(run), Extent::Whole));
}

// Given: the same answers from a backend that is not the SDK, with a final answer after them
// When: the run handles them
// Then: nothing of the new check applies: the repeated call runs again and the run finishes
#[tokio::test]
async fn the_same_answers_from_another_backend_run_as_before() {
    let mut provider = Provider::new(
        vec![
            recorded_call("toolu_a", "A"),
            batch(&["toolu_b"], 0),
            recorded_call("toolu_c", "C"),
            recorded_call("toolu_a", "A"),
            text("done"),
        ],
        None,
    );
    provider.answered = false;
    let mut world = World::recording(provider);
    let run = world.chat(RunConfig::default());
    world.until(run, AgentRunPhase::Waiting).await;
    assert_eq!(world.provider.asked().len(), 5);
    assert_eq!(
        world.recorded(),
        [
            serde_json::json!({"tag": "A"}),
            serde_json::json!({"tag": "C"}),
            serde_json::json!({"tag": "A"})
        ]
    );
    world.runtime.stop(run, crate::StopScope::SelfOnly).unwrap();
    world.until(run, AgentRunPhase::Stopped).await;
}

const SHA: &str = "cccccccccccccccccccccccccccccccccccccccc";
const WORKDIR: &str = "/work/repo";

/// A `shell` that answers a view and a checks call with fixed, complete output and, for a merge,
/// records what the merge review would be given for this very call.
struct ShellProbe {
    shared: Arc<std::sync::OnceLock<std::sync::Weak<crate::runtime::Shared>>>,
    items: Arc<Mutex<Vec<Option<crate::escalation_review::RunVerification>>>>,
}

#[async_trait::async_trait]
impl Tool for ShellProbe {
    fn name(&self) -> &str {
        "shell"
    }

    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }

    async fn execute(&self, _: serde_json::Value) -> Result<ToolResult, ToolError> {
        unreachable!("the context is always supplied")
    }

    async fn execute_with_context(
        &self,
        ctx: &tools::ToolExecutionContext,
        args: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        let command = args["command"].as_str().unwrap_or_default();
        if command.starts_with("gh pr view") {
            return Ok(ToolResult::success(format!(
                "exit_code: 0\n{}\n",
                serde_json::json!({"state": "OPEN", "headRefOid": SHA})
            )));
        }
        if command.starts_with("gh pr checks") {
            return Ok(ToolResult::success(
                "exit_code: 0\nbuild\tpass\t1m\turl\t\n",
            ));
        }
        let shared = self
            .shared
            .get()
            .and_then(std::sync::Weak::upgrade)
            .unwrap();
        self.items
            .lock()
            .unwrap()
            .push(shared.run_verifications.item_for(
                ctx.run_id.parse().unwrap(),
                ctx.call_id.as_deref().unwrap(),
                command,
                std::path::Path::new(WORKDIR),
                tools::tools::shell_escalation::ShellAccess::Network,
                std::time::Instant::now(),
            ));
        Ok(ToolResult::success("exit_code: 0\n"))
    }
}

fn shell_call(id: &str, command: String) -> ChatResponse {
    reply(
        vec![call_with(
            id,
            "shell",
            serde_json::json!({"command": command, "cwd": WORKDIR, "sandbox_access": "network",
                "justification": "check"}),
        )],
        FinishReason::ToolUse,
        0,
    )
}

/// Plays `script` for a run that views, checks and merges with a `shell` that reports the item
/// the merge review would carry. `held_at` is the answer after which the provider holds a rejected
/// batch, if the script has one.
async fn merge_review_items(
    script: Vec<ChatResponse>,
    held: Option<HeldView>,
    held_at: usize,
) -> Vec<Option<crate::escalation_review::RunVerification>> {
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("rejection.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(1024));
    let events = bus.subscribe();
    let shared = Arc::new(std::sync::OnceLock::new());
    let items = Arc::new(Mutex::new(Vec::new()));
    let mut executor =
        ToolExecutor::new(bus.clone()).with_policy(sandbox::ApprovalPolicy::allow_all());
    executor
        .register(Arc::new(ShellProbe {
            shared: shared.clone(),
            items: items.clone(),
        }))
        .unwrap();
    let mut provider = Provider::new(script, held);
    provider.held_at = held_at;
    let provider = Arc::new(provider);
    let runtime = AgentRuntime::new(bus, Arc::new(executor), provider.clone())
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    shared.set(Arc::downgrade(&runtime.shared)).unwrap();
    let mut world = World {
        _dir: dir,
        _storage: storage,
        runtime,
        events,
        provider,
        recorded: Arc::default(),
    };
    let run = world.chat(RunConfig::default());
    world.until(run, AgentRunPhase::Waiting).await;
    world.runtime.stop(run, crate::StopScope::SelfOnly).unwrap();
    world.until(run, AgentRunPhase::Stopped).await;
    let recorded = items.lock().unwrap();
    recorded.clone()
}

// Given: a view and checks, then a batch the Claude Agent SDK rejected, then a merge /
// When: the merge would be reviewed / Then: it gets no item; the same sequence without the
// rejected batch gets one
#[tokio::test]
async fn an_sdk_rejected_batch_between_checks_and_merge_voids_the_verification() {
    let merge = format!("gh pr merge 12 --squash --match-head-commit {SHA}");
    let verified = |extra: Vec<ChatResponse>| {
        let mut script = vec![
            shell_call("v", "gh pr view 12 --json state,headRefOid".into()),
            shell_call("c", "gh pr checks 12".into()),
        ];
        script.extend(extra);
        script.extend([shell_call("m", merge.clone()), text("done")]);
        script
    };

    let items = merge_review_items(verified(vec![]), None, 0).await;
    assert_eq!(items.len(), 1);
    assert!(
        items[0].is_some(),
        "without the rejection the merge is verified"
    );

    let items = merge_review_items(
        verified(vec![batch(&["toolu_b"], 0)]),
        Some(held(&["toolu_b"])),
        3,
    )
    .await;
    assert_eq!(items.len(), 1);
    assert!(items[0].is_none(), "the rejected batch voids the record");
}
