//! A parent's send to its SDK child saved mid-run (ADR 0048, case (2) for a child): which child
//! it reaches, what keeps the stop evidence it reads and the parent's execution from changing
//! until the admission, and what every other child keeps.

use super::sdk_finished::{pin, save_pins, saved, sdk_answered};
use super::*;
use crate::checkpoint::{CheckpointBoundary, RunCheckpoint, SnapshotReference};
use crate::escalation_review::support::SingleQuestion as _;
use crate::restore::revision::conflict_support::drain;
use crate::runtime::cancellation::HookPoint;
use crate::runtime::child_renewal::{ChildContinuation, ChildEntry};
use crate::sdk_boundary::{Activation, RestartOrigin};
use crate::sdk_test_support::{host_services, record_session};
use event_bus::{EventKind, LifecycleEvent};
use providers::provider::claude_agent_sdk::{
    current_refusal, hold_run_end_for_tests, refuse_stop_for_tests, run_copy_dir,
    stop_hold_for_tests,
};
use providers::sdk_boundary::BoundaryFactKind;
use providers::{ContentBlock, Message, Role as MessageRole, ToolResultContent};
use std::sync::Mutex;

pub(super) const CALL: &str = "call-1";

/// How the child's first run ends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ChildEnd {
    #[default]
    Done,
    Error,
}

/// The parent (its prompt is `ROOT`) never answers. Every other request is recorded and answered
/// at once (or fails, for a child that is to end in Error) until [`Self::hold`]: the request
/// after it is recorded, signalled on `reached` and left pending. A continuation goes to the SDK
/// backend when the run's pins name it, and every question about a restart summary is recorded
/// and finds nothing.
#[derive(Default)]
pub(super) struct HeldParent {
    asked: Mutex<Vec<Vec<Message>>>,
    end: ChildEnd,
    held: AtomicBool,
    pub(super) reached: tokio::sync::Notify,
    pub(super) questions: Mutex<Vec<Vec<BoundaryFactKind>>>,
}

impl HeldParent {
    pub(super) fn hold(&self) {
        self.held.store(true, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl AgentModel for HeldParent {
    async fn complete(
        &self,
        context: &crate::AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        let root = messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(block, ContentBlock::Text { text } if text == "ROOT"));
        if root {
            return std::future::pending().await;
        }
        self.asked.lock().unwrap().push(messages.to_vec());
        if self.held.load(Ordering::SeqCst) {
            self.reached.notify_one();
            return std::future::pending().await;
        }
        if self.end == ChildEnd::Error {
            return Err(RuntimeError::Model {
                reason: "the child's run fails".into(),
            });
        }
        CompletingModel
            .complete(context, role, messages, tools)
            .await
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }

    fn continuation_uses_sdk(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        pins: &[crate::RoutePinRecord],
    ) -> Result<bool, RuntimeError> {
        Ok(pins.iter().any(|pin| pin.model == "agent-sdk"))
    }

    async fn restart_summary_finding(
        &self,
        request: crate::SdkBoundaryRequest<'_>,
    ) -> Result<Option<providers::sdk_boundary::Finding>, crate::SdkBoundaryRefusal> {
        self.questions
            .lock()
            .unwrap()
            .push(request.boundary.kinds());
        Ok(None)
    }
}

/// Saves `run` as stopped mid-run after an answered tool call, with the restart intent naming
/// `boundary` (none: nothing of the stop is proven).
fn stop_mid_run(fixture: &Fixture, run: RunId, boundary: Option<CheckpointBoundary>) {
    let runtime = &fixture.runtime;
    let mut record = saved(fixture, run).0;
    let mut messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    if messages
        .last()
        .is_some_and(|message| message.role == MessageRole::Assistant)
    {
        messages.pop();
    }
    messages.push(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: CALL.into(),
            name: "read".into(),
            input: serde_json::json!({}),
        }],
    });
    messages.push(Message {
        role: MessageRole::User,
        content: vec![ContentBlock::ToolResult {
            tool_call_id: CALL.into(),
            content: vec![ToolResultContent::Text {
                text: "read it".into(),
            }],
            is_error: false,
        }],
    });
    record.messages_json = serde_json::to_string(&messages).unwrap();
    record.terminal_phase = "Checkpoint".into();
    fixture
        .storage
        .handle()
        .upsert_run_context(&record)
        .unwrap();
    let record = saved(fixture, run).0;
    let messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    let snapshot = SnapshotReference::RunContext {
        receipt: storage::RunContextReceipt {
            updated_at_ns: record.updated_at_ns,
            messages_end: messages.len(),
            sha256: {
                use sha2::{Digest, Sha256};
                format!("{:x}", Sha256::digest(record.messages_json.as_bytes()))
            },
        },
    };
    let incarnation = intent_of(fixture, run).incarnation;
    runtime
        .shared
        .quiesce
        .update(
            run,
            &incarnation,
            runtime.shared.run_store.get(),
            |intent| {
                intent.checkpoint = boundary.map(|boundary| RunCheckpoint {
                    snapshot: snapshot.clone(),
                    boundary,
                    checkpointed_at_ms: 1,
                });
                intent.snapshot = Some(snapshot);
            },
        )
        .unwrap();
}

/// The restart intent stored for `run`.
pub(super) fn intent_of(fixture: &Fixture, run: RunId) -> crate::quiesce::ResumeIntent {
    fixture
        .runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .unwrap()
}

/// What the restart intent of a run saved mid-run proves of the record a restore then finds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Evidence {
    Applied,
    Absent,
    BeforeModelRequest,
    /// `ToolsApplied` was proven of a snapshot the record has since moved past.
    Stale,
}

impl Evidence {
    /// Saves `run` as stopped mid-run with this evidence.
    pub(super) fn plant(self, fixture: &Fixture, run: RunId) {
        let boundary = match self {
            Self::Applied | Self::Stale => Some(CheckpointBoundary::ToolsApplied),
            Self::BeforeModelRequest => Some(CheckpointBoundary::BeforeModelRequest),
            Self::Absent => None,
        };
        stop_mid_run(fixture, run, boundary);
        if self == Self::Stale {
            append_message(fixture, run);
        }
    }

    /// The mark a restore without a restart activation leaves.
    pub(super) fn mark(self) -> Option<Vec<String>> {
        (self != Self::Applied).then(|| vec![CALL.to_owned()])
    }
}

/// Writes the saved record of `run` again with one more message after its batch.
fn append_message(fixture: &Fixture, run: RunId) {
    let mut record = saved(fixture, run).0;
    let mut messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    messages.push(Message {
        role: MessageRole::User,
        content: vec![ContentBlock::Text {
            text: "saved later".into(),
        }],
    });
    record.messages_json = serde_json::to_string(&messages).unwrap();
    fixture
        .storage
        .handle()
        .upsert_run_context(&record)
        .unwrap();
}

/// Stops a run whose request is held.
pub(super) async fn stop_held(runtime: &AgentRuntime, run: RunId) {
    runtime.stop(run, StopScope::SelfOnly).unwrap();
    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Stopped);
}

/// A live parent and its finished child.
struct Lab {
    fixture: Fixture,
    model: Arc<HeldParent>,
    parent: RunId,
    child: RunId,
}

impl Lab {
    async fn new(pins: Vec<crate::RoutePinRecord>) -> Self {
        Self::with_child_end(pins, ChildEnd::Done).await
    }

    async fn with_child_end(pins: Vec<crate::RoutePinRecord>, end: ChildEnd) -> Self {
        host_services();
        let model = Arc::new(HeldParent {
            end,
            ..Default::default()
        });
        let fixture = Fixture::with_model(model.clone());
        let runtime = &fixture.runtime;
        let parent =
            runtime.delegate_background(Role::Orchestrator, "ROOT".into(), RunConfig::default());
        let child = runtime
            .delegate_background_as_child(parent, Role::Worker, "CHILD", RunConfig::default())
            .unwrap();
        let phase = match end {
            ChildEnd::Done => AgentRunPhase::Done,
            ChildEnd::Error => AgentRunPhase::Error,
        };
        assert_eq!(runtime.wait(child).await.unwrap(), phase);
        save_pins(&fixture, child, pins);
        Self {
            fixture,
            model,
            parent,
            child,
        }
    }

    fn runtime(&self) -> &AgentRuntime {
        &self.fixture.runtime
    }

    fn store(&self) -> &crate::RunStore {
        self.runtime().shared.run_store.get().unwrap()
    }

    fn intent(&self) -> crate::quiesce::ResumeIntent {
        intent_of(&self.fixture, self.child)
    }

    fn record(&self) -> storage::RunContextRecord {
        saved(&self.fixture, self.child).0
    }

    /// [`stop_mid_run`] of the child.
    fn stopped_mid_run(&self, boundary: Option<CheckpointBoundary>) {
        stop_mid_run(&self.fixture, self.child, boundary);
    }

    /// Saves the child as stopped mid-run after a turn that ended in its reply.
    fn stopped_between_turns(&self) {
        let mut record = self.record();
        let messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
        assert!(
            crate::sdk_boundary::last_batch_calls(&messages).is_none(),
            "{messages:?}"
        );
        record.terminal_phase = "Checkpoint".into();
        self.fixture
            .storage
            .handle()
            .upsert_run_context(&record)
            .unwrap();
    }

    /// The parent's own `send`.
    fn send(&self) -> Result<String, RuntimeError> {
        let token = self
            .runtime()
            .execution_snapshot(self.parent)
            .unwrap()
            .publication();
        self.runtime().send_agent_message_as(
            self.parent,
            &token,
            self.child,
            event_bus::AgentMessageKind::Send,
            "follow up",
            None,
        )
    }

    /// Runs `hook` on the sending thread once the child's restore is prepared, before the locks
    /// of its admission.
    fn at_prepared(&self, hook: impl FnOnce() + Send + 'static) {
        self.runtime().on_execution(
            HookPoint::RestoreMessagePrepared,
            &self.runtime().execution_snapshot(self.child).unwrap(),
            hook,
        );
    }

    /// Replaces the parent's execution at [`Self::at_prepared`], so the execution that sends is
    /// no longer the parent's current one.
    fn replace_parent_execution_at_prepared(&self) {
        let runtime = self.runtime().clone();
        let parent = self.parent;
        self.at_prepared(move || {
            runtime
                .shared
                .spawn_intents
                .lock()
                .unwrap()
                .entry(parent)
                .or_default()
                .execution = Some(crate::runtime::cancellation::ExecutionControl::new(false));
        });
    }

    fn judged(&self, entry: ChildEntry) -> Result<ChildContinuation, String> {
        let bundle = self.store().restore_bundle(self.child).unwrap().unwrap();
        let descriptor = serde_json::from_str(&bundle.record.config_json).unwrap();
        self.runtime()
            .renew_child(&bundle, &descriptor, entry)
            .map(|(_, _, judged)| judged)
            .map_err(|error| match error {
                RuntimeError::RunRestoreFailed {
                    reason: RunRestoreFailure::UnsupportedConfig(reason),
                    ..
                } => reason,
                other => panic!("unexpected refusal: {other:?}"),
            })
    }

    fn gate_is_free(&self) -> bool {
        self.runtime()
            .stop_restore_gate(self.child)
            .try_lock()
            .is_ok()
    }
}

fn native() -> Vec<crate::RoutePinRecord> {
    vec![pin("@backend", 0, "native")]
}

// Given: a child saved mid-run, in each state of its pins, session record, run end and route
// When: its parent's send, any other delivery and both reads of its availability judge it
// Then: only the parent's send of an SDK child with a session record is a restore under its stop
//       evidence; a child answered on the SDK without a readable record is refused; every other
//       child keeps the judgement it had
#[tokio::test]
async fn only_a_parents_send_judges_an_sdk_child_saved_mid_run() {
    let lab = Lab::new(sdk_answered()).await;
    lab.stopped_mid_run(Some(CheckpointBoundary::ToolsApplied));
    let (parent, child) = (lab.parent, lab.child);
    let check = |expected: Result<ChildContinuation, String>, what: &str| {
        assert_eq!(lab.judged(ChildEntry::ParentSend), expected, "{what}");
        assert_eq!(
            lab.judged(ChildEntry::Other),
            Ok(ChildContinuation::Ordinary),
            "{what}: other deliveries"
        );
        let shown = expected.map(drop);
        assert_eq!(
            lab.runtime().continuation_availability(parent, child),
            shown,
            "{what}"
        );
        assert_eq!(
            lab.runtime()
                .saved_child_continuation_availability(parent, child),
            shown,
            "{what}"
        );
    };
    let unanswered_pins = vec![pin("@backend", 0, "agent-sdk")];

    record_session(child);
    check(Ok(ChildContinuation::SdkCheckpoint), "a session record");
    save_pins(&lab.fixture, child, unanswered_pins.clone());
    check(
        Ok(ChildContinuation::SdkCheckpoint),
        "a session record and no pin of a first answer",
    );
    save_pins(&lab.fixture, child, native());
    check(Ok(ChildContinuation::Ordinary), "not served by the SDK");

    std::fs::remove_file(
        run_copy_dir(&child.to_string())
            .unwrap()
            .join("binding.json"),
    )
    .unwrap();
    save_pins(&lab.fixture, child, unanswered_pins.clone());
    check(
        Ok(ChildContinuation::Ordinary),
        "no record and no pin of a first answer",
    );
    save_pins(&lab.fixture, child, sdk_answered());
    check(
        Err(crate::sdk_entry::checkpoint_child_without_record(
            &child.to_string(),
        )),
        "answered, the record gone",
    );
    {
        let id = child.to_string();
        let _end = hold_run_end_for_tests(&id);
        check(Err(crate::sdk_finished::RELEASING.into()), "being released");
        save_pins(&lab.fixture, child, unanswered_pins);
        check(
            Ok(ChildContinuation::Ordinary),
            "being released, no pin of a first answer",
        );
    }

    // The run's directory is a file, so whether it holds a record cannot be looked at.
    save_pins(&lab.fixture, child, sdk_answered());
    let dir = run_copy_dir(&child.to_string()).unwrap();
    std::fs::remove_dir_all(&dir).ok();
    std::fs::write(&dir, "").unwrap();
    let unread = lab.judged(ChildEntry::ParentSend).unwrap_err();
    assert!(unread.contains("could not be looked at"), "{unread}");
    check(Err(unread), "an unreadable record");
    std::fs::remove_file(dir).unwrap();
}

// Given: an SDK child saved mid-run after a batch, with and without the proof that it was
//        applied, and one saved between turns
// When: the parent's execution is replaced after the restore read the stop evidence, before the
//       admission
// Then: a send that would summarize the batch is refused and the evidence and record stay; the
//       child saved between turns is restored as before
#[tokio::test]
async fn a_replaced_parent_execution_admits_no_child_on_the_stop_evidence() {
    for (batch, boundary) in [
        (true, Some(CheckpointBoundary::ToolsApplied)),
        (true, None),
        (false, None),
    ] {
        let lab = Lab::new(sdk_answered()).await;
        if batch {
            lab.stopped_mid_run(boundary);
        } else {
            lab.stopped_between_turns();
        }
        record_session(lab.child);
        let (record, intent) = (lab.record(), lab.intent());
        lab.replace_parent_execution_at_prepared();

        let sent = lab.send();

        if batch {
            assert!(
                matches!(&sent, Err(RuntimeError::RunTerminated { run_id }) if *run_id == lab.parent.to_string()),
                "{sent:?}"
            );
            assert_eq!(lab.record(), record);
            assert_eq!(lab.intent(), intent);
        } else {
            sent.unwrap();
            assert_eq!(
                lab.runtime().wait(lab.child).await.unwrap(),
                AgentRunPhase::Done
            );
        }
        assert!(lab.gate_is_free());
    }
}

// Given: an SDK child saved mid-run after an applied batch, its restart intent held by the store
//        alone, as a core started after the stop finds it
// When: its parent sends, and the intent is replaced under another incarnation after the stop
//       evidence was read
// Then: the run's stop gate is held from the evidence on; the send is refused as stale, nothing
//       is registered or consumed, and the gate is free again
// When: nothing replaces the intent
// Then: the child is restored and the gate is free once the send returned
#[tokio::test]
async fn the_stop_evidence_is_read_and_consumed_under_the_childs_stop_gate() {
    for replace in [true, false] {
        let lab = Lab::new(sdk_answered()).await;
        lab.stopped_mid_run(Some(CheckpointBoundary::ToolsApplied));
        record_session(lab.child);
        let record = lab.record();
        // The admission then reads the intent it replaces from the store, where only the
        // evidence's incarnation tells that it is not the one that was judged.
        lab.runtime()
            .shared
            .quiesce
            .forget_released(lab.child, &lab.intent().incarnation);
        let held = Arc::new(AtomicBool::new(false));
        {
            let (runtime, child, held) = (lab.runtime().clone(), lab.child, held.clone());
            let handle = lab.fixture.storage.handle();
            let mut successor = lab.intent();
            lab.at_prepared(move || {
                let gate = runtime.stop_restore_gate(child);
                held.store(
                    matches!(gate.try_lock(), Err(std::sync::TryLockError::WouldBlock)),
                    Ordering::SeqCst,
                );
                if !replace {
                    return;
                }
                let predecessor = std::mem::replace(
                    &mut successor.incarnation,
                    runtime.reserve_run_id().to_string(),
                );
                handle
                    .save_resume_intent(
                        storage::resume_intent::ResumeIntentRecord {
                            run_id: child.to_string(),
                            incarnation: successor.incarnation.clone(),
                            payload: serde_json::to_string(&successor).unwrap(),
                        },
                        Some(predecessor),
                    )
                    .unwrap();
            });
        }
        let bus = lab.runtime().shared.bus.clone();
        let mut subscriber = bus.subscribe();

        let sent = lab.send();

        assert!(held.load(Ordering::SeqCst), "the gate was not held");
        assert!(lab.gate_is_free());
        if replace {
            let Err(RuntimeError::RunRestoreFailed {
                reason: RunRestoreFailure::SnapshotConsumeFailed(reason),
                ..
            }) = sent
            else {
                panic!("a replaced intent must refuse the send: {sent:?}");
            };
            assert!(
                reason.contains("stale resume intent incarnation"),
                "{reason}"
            );
            assert_eq!(lab.record(), record);
            let child = lab.child.to_string();
            let events = drain(&bus, &mut subscriber).await;
            assert!(
                !events.iter().any(|event| matches!(
                    &event.kind,
                    EventKind::Lifecycle(LifecycleEvent::AgentRunRestored { run_id, .. })
                        if *run_id == child
                )),
                "{events:?}"
            );
        } else {
            sent.unwrap();
            assert_eq!(
                lab.runtime().wait(lab.child).await.unwrap(),
                AgentRunPhase::Done
            );
        }
    }
}

// Given: a child of another backend saved mid-run at the same stop point
// When: its parent sends, and the parent's execution is replaced before the admission
// Then: the child is not judged as an SDK child, its stop gate is not taken, and it is restored
//       and answers over its saved tool result as before
#[tokio::test]
async fn a_child_of_another_backend_keeps_its_restore() {
    let lab = Lab::new(native()).await;
    lab.stopped_mid_run(Some(CheckpointBoundary::ToolsApplied));
    record_session(lab.child);
    assert_eq!(
        lab.judged(ChildEntry::ParentSend),
        Ok(ChildContinuation::Ordinary)
    );
    let free = Arc::new(AtomicBool::new(false));
    {
        let (runtime, child, parent, free) =
            (lab.runtime().clone(), lab.child, lab.parent, free.clone());
        lab.at_prepared(move || {
            free.store(
                runtime.stop_restore_gate(child).try_lock().is_ok(),
                Ordering::SeqCst,
            );
            runtime
                .shared
                .spawn_intents
                .lock()
                .unwrap()
                .entry(parent)
                .or_default()
                .execution = Some(crate::runtime::cancellation::ExecutionControl::new(false));
        });
    }
    lab.model.asked.lock().unwrap().clear();

    lab.send().unwrap();

    assert!(free.load(Ordering::SeqCst), "the stop gate was taken");
    assert_eq!(
        lab.runtime().wait(lab.child).await.unwrap(),
        AgentRunPhase::Done
    );
    let asked = lab.model.asked.lock().unwrap();
    assert!(
        asked[0]
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(
                block,
                ContentBlock::ToolResult { tool_call_id, .. } if tool_call_id == CALL
            )),
        "{asked:?}"
    );
}

// Given: a finished child of another backend beside a refusal of its old session's stop that
//        this core holds
// When: it is judged for a held retry, and its parent sends
// Then: only a child the SDK serves, with a hold, takes the parent's wake for a retry; the child
//       of the other backend continues as before and the hold is as it was
#[tokio::test]
async fn a_hold_gives_a_child_of_another_backend_no_new_wake() {
    let lab = Lab::new(native()).await;
    let held_retry = || {
        let record = lab.record();
        let descriptor = serde_json::from_str(&record.config_json).unwrap();
        lab.runtime().sdk_held_retry(
            &record,
            &descriptor,
            ChildEntry::ParentSend,
            ChildContinuation::Ordinary,
        )
    };
    save_pins(&lab.fixture, lab.child, sdk_answered());
    assert!(!held_retry(), "no hold");
    let refusal = refuse_stop_for_tests(&lab.child.to_string());
    assert!(held_retry(), "an SDK child with a hold");
    save_pins(&lab.fixture, lab.child, native());
    assert!(!held_retry(), "another backend");
    let hold = stop_hold_for_tests(&lab.child.to_string());
    lab.model.asked.lock().unwrap().clear();

    lab.send().unwrap();

    assert_eq!(
        lab.runtime().wait(lab.child).await.unwrap(),
        AgentRunPhase::Done
    );
    let asked = lab.model.asked.lock().unwrap();
    assert!(
        asked[0]
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(
                block,
                ContentBlock::Text { text } if text.contains("follow up")
            )),
        "{asked:?}"
    );
    assert_eq!(current_refusal(&lab.child.to_string()), Some(refusal));
    assert_eq!(stop_hold_for_tests(&lab.child.to_string()), hold);
}

// Given: an SDK child saved mid-run that a paused recovery component holds
// When: its parent sends
// Then: it is refused as paused, the message and intent are untouched and the gate is free
#[tokio::test]
async fn a_paused_child_saved_mid_run_is_refused_without_a_write() {
    let lab = Lab::new(sdk_answered()).await;
    lab.stopped_mid_run(Some(CheckpointBoundary::ToolsApplied));
    record_session(lab.child);
    let db = lab.fixture._dir.path().join("goal.sqlite3");
    let ownership = lab.fixture._dir.path().join("ownership");
    let leases = storage::shared_with_wait(&db, &ownership, std::time::Duration::ZERO).unwrap();
    let startup = Arc::new(leases.recovery_startup_complete(&db, &ownership).unwrap());
    let (record, intent) = (lab.record(), lab.intent());
    lab.runtime().pause_recovery_for_test(
        lab.child,
        "paused-claim",
        &intent.incarnation,
        startup,
        ownership,
    );

    let refused = lab.send().unwrap_err().to_string();

    assert!(
        refused.contains("run belongs to a paused recovery component"),
        "{refused}"
    );
    assert_eq!(lab.record(), record);
    assert_eq!(lab.intent(), intent);
    assert!(lab.gate_is_free());
}

// Given: an SDK child saved mid-run and a restart activation noted for its saved incarnation
// When: its parent's send restores it
// Then: the restored execution has another incarnation, so the activation is not handed to it
#[tokio::test]
async fn a_parents_send_takes_no_restart_activation() {
    let lab = Lab::new(sdk_answered()).await;
    lab.stopped_mid_run(Some(CheckpointBoundary::ToolsApplied));
    record_session(lab.child);
    let old = lab.intent().incarnation;
    lab.runtime().shared.sdk_restarts.lock().unwrap().note(
        [(
            lab.child,
            old.clone(),
            Some(CheckpointBoundary::ToolsApplied),
        )],
        &Activation {
            origin: RestartOrigin::Cold,
            old_build: None,
            new_build: None,
            stopped_at: None,
        },
    );

    lab.send().unwrap();

    // Nothing was awaited: the restored child's task has not run yet.
    assert_eq!(
        *lab.runtime().entry(lab.child).unwrap().phase_rx.borrow(),
        AgentRunPhase::Pending
    );
    assert_ne!(lab.runtime().run_incarnation(lab.child).unwrap(), old);
    assert_eq!(lab.runtime().take_activated_restart(lab.child), None);
}

// Given: a child saved mid-run after a batch, admitted with the proof asked of the admission,
//        with each evidence its intent can hold and with a record saved again after it was read
// When: the admission replaces the intent
// Then: only a committed admission of an intent that proves `ToolsApplied` for the record read
//       reports it, and it consumes that intent; a refused one reports nothing and keeps it
#[tokio::test]
async fn an_admission_proves_tools_applied_only_for_the_intent_it_replaces() {
    for (evidence, lost_to_a_newer_save) in [
        (Evidence::Applied, false),
        (Evidence::Absent, false),
        (Evidence::BeforeModelRequest, false),
        (Evidence::Stale, false),
        (Evidence::Applied, true),
    ] {
        let what = format!("{evidence:?} {lost_to_a_newer_save}");
        let lab = Lab::new(sdk_answered()).await;
        evidence.plant(&lab.fixture, lab.child);
        let bundle = lab.store().restore_bundle(lab.child).unwrap().unwrap();
        let write = crate::restore::RestoredState::for_conversation_bundle(&bundle)
            .unwrap()
            .provenance
            .write(bundle.record.clone(), bundle.snapshot_revision)
            .unwrap();
        if lost_to_a_newer_save {
            append_message(&lab.fixture, lab.child);
        }
        let tools_applied = std::cell::Cell::new(false);
        let admitted = lab.runtime().admit_intent_with_snapshot(
            lab.child,
            lab.runtime().reserve_run_id().to_string(),
            Some(lab.parent),
            Role::Worker,
            "",
            &RunConfig::default(),
            true,
            false,
            Some(crate::quiesce::SnapshotAdmission {
                write: &write,
                predecessor: None,
                stop_proof: Some(crate::quiesce::StopProof {
                    record: &bundle.record,
                    tools_applied: &tools_applied,
                }),
            }),
        );

        assert_eq!(admitted.is_ok(), !lost_to_a_newer_save, "{what}");
        assert_eq!(
            tools_applied.get(),
            evidence == Evidence::Applied && !lost_to_a_newer_save,
            "{what}"
        );
        assert_eq!(
            lab.intent().checkpoint.is_some(),
            lost_to_a_newer_save,
            "{what}"
        );
    }
}

// Given: an SDK child saved mid-run after a batch, with each evidence, and one without a session
//        record
// When: a delivery that is not its parent's own send restores it
// Then: its batch is marked unless its admission proves it applied or it holds no session record;
//       the intent is consumed and the only question asked is the catalog's
#[tokio::test]
async fn an_other_delivery_marks_a_childs_batch_unless_its_admission_proves_it_applied() {
    for (evidence, session) in [
        (Evidence::Applied, true),
        (Evidence::Absent, true),
        (Evidence::BeforeModelRequest, true),
        (Evidence::Stale, true),
        (Evidence::Absent, false),
    ] {
        let what = format!("{evidence:?} session {session}");
        let lab = Lab::new(sdk_answered()).await;
        evidence.plant(&lab.fixture, lab.child);
        if session {
            record_session(lab.child);
        }
        lab.model.hold();

        lab.runtime()
            .send_agent_message(
                lab.parent,
                lab.child,
                event_bus::AgentMessageKind::Send,
                "x",
                None,
            )
            .unwrap();
        lab.model.reached.notified().await;
        stop_held(lab.runtime(), lab.child).await;

        assert_eq!(
            saved(&lab.fixture, lab.child).1.sdk_batch_return_unknown,
            evidence.mark().filter(|_| session),
            "{what}"
        );
        assert_eq!(
            *lab.model.questions.lock().unwrap(),
            [vec![BoundaryFactKind::Unactivated]],
            "{what}"
        );
        assert_eq!(lab.intent().checkpoint, None, "{what}");
    }
}

// Given: an SDK child that ended in Error, asked a question, saved mid-run after a batch with
//        each evidence
// When: its parent's answer restores it
// Then: its batch is marked unless its admission proves it applied
#[tokio::test]
async fn an_answered_question_marks_a_childs_batch_only_without_its_stop_evidence() {
    for evidence in [Evidence::Applied, Evidence::Absent, Evidence::Stale] {
        let what = format!("{evidence:?}");
        let lab = Lab::with_child_end(sdk_answered(), ChildEnd::Error).await;
        let question = lab
            .runtime()
            .request_user_question(lab.child, "Which one?".into(), vec![], false)
            .unwrap();
        evidence.plant(&lab.fixture, lab.child);
        record_session(lab.child);
        lab.model.hold();

        lab.runtime()
            .answer_subagent_question(lab.parent, &question.id, "A")
            .await
            .unwrap();
        lab.model.reached.notified().await;
        stop_held(lab.runtime(), lab.child).await;

        assert_eq!(
            saved(&lab.fixture, lab.child).1.sdk_batch_return_unknown,
            evidence.mark(),
            "{what}"
        );
        assert_eq!(
            *lab.model.questions.lock().unwrap(),
            [vec![BoundaryFactKind::Unactivated]],
            "{what}"
        );
    }
}
