//! 1B-b2 S2-A / 6b-T1: the SDK host summary is opened by the run's own reasons (manual, automatic,
//! an agent's) toward the resident SDK backend. At a turn boundary the compaction prepares the
//! session that takes the run over before the host commits the checkpoint; in the middle of a
//! turn (a tool batch waits for its results) it is refused with a typed reason before anything is
//! prepared. Every other reason, and any other destination, keeps its earlier behaviour.

use super::continuity_tests::stored_fixture_in;
use super::*;
use crate::{PreparedSdkBoundary, SdkBoundaryRefusal, SdkBoundaryRequest};
use event_bus::CompactionReason;
use providers::sdk_boundary::BoundaryFact;
use providers::{Message, Role as MessageRole};
use std::sync::Mutex;

// Given: an invalid boundary (the typed error of the 3a-I constructor)
// When: it is converted into a compaction error
// Then: the message is the one a failed preparation always had, and the typed error stays the
//       source of the failure instead of being flattened into a string
#[test]
fn an_invalid_boundary_keeps_its_message_and_stays_the_source_of_the_failure() {
    use std::error::Error;
    let error =
        crate::compaction::CompactionError::from(providers::sdk_boundary::BoundaryError::EmptyId);
    assert_eq!(
        error.to_string(),
        "cannot prepare durable context boundary: a boundary needs an identity"
    );
    let source = error.source().expect("the boundary error is the source");
    assert_eq!(
        source.downcast_ref::<providers::sdk_boundary::BoundaryError>(),
        Some(&providers::sdk_boundary::BoundaryError::EmptyId)
    );
}

#[derive(Default)]
struct Seen {
    boundary_id: String,
    facts: Vec<BoundaryFact>,
    before: Vec<Message>,
    after: Vec<Message>,
}

/// A model that says whether the run's next request goes to the SDK backend and records what a
/// boundary is prepared for. It never starts anything: it refuses, as a backend that cannot
/// confirm the old session would.
struct Destination {
    sdk: bool,
    prepared: Mutex<Vec<Seen>>,
}

impl Destination {
    fn new(sdk: bool) -> Arc<Self> {
        Arc::new(Self {
            sdk,
            prepared: Mutex::default(),
        })
    }
}

#[async_trait::async_trait]
impl AgentModel for Destination {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "sdk/model".into()
    }

    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        unreachable!("a compaction asks no model")
    }

    async fn sdk_summary_destination(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[ToolSpec],
    ) -> Result<bool, crate::RuntimeError> {
        Ok(self.sdk)
    }

    async fn prepare_sdk_boundary(
        &self,
        request: SdkBoundaryRequest<'_>,
    ) -> Result<Option<PreparedSdkBoundary>, SdkBoundaryRefusal> {
        self.prepared.lock().unwrap().push(Seen {
            boundary_id: request.boundary.id().to_owned(),
            facts: request.boundary.facts().to_vec(),
            before: request.before.to_vec(),
            after: request.after.to_vec(),
        });
        Err(SdkBoundaryRefusal("the session cannot be stopped".into()))
    }
}

fn assistant(text: &str) -> Message {
    Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

async fn fixture(
    model: &Arc<Destination>,
    tail: &[&str],
) -> (
    tempfile::TempDir,
    storage::Storage,
    crate::AgentRuntime,
    LoopState,
) {
    let (dir, storage, runtime, mut state) = stored_fixture_in("sdk-summary-gate.db", false).await;
    state.shared.model = model.clone();
    state.shared.compaction.summarizer = crate::compaction::policy::SummarizerKindSel::Structural;
    state.shared.compaction.max_summary_bytes = 16_384;
    state.shared.compaction.threshold = 0.0;
    state.context.messages.clear();
    state.context.push_system("system");
    state.context.push_user("the goal");
    state.context.push_assistant(assistant("Decision: keep it"));
    state.context.push_user("the latest instruction");
    for text in tail {
        state.context.push_assistant(assistant(text));
    }
    (dir, storage, runtime, state)
}

// Given: a manual compaction whose destination is the resident SDK backend, and a backend that
//        refuses to prepare the session
// When: the run compacts
// Then: the boundary was prepared once, before anything committed, for the compaction's own
//       checkpoint; it saw the whole history before the cut and a conversation of user input
//       only after it; and the refusal changes nothing (no checkpoint, the same raw history,
//       the projection switched off again)
#[tokio::test]
async fn a_manual_compaction_toward_the_sdk_prepares_before_the_commit_and_a_refusal_changes_nothing()
 {
    let model = Destination::new(true);
    let (_dir, _storage, runtime, mut state) = fixture(&model, &[]).await;
    let raw = state.context.messages.clone();

    let error = crate::compaction::compact_now(&mut state, CompactionReason::Manual)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("the session cannot be stopped"),
        "{error}"
    );
    assert!(state.context.checkpoints().is_empty());
    assert_eq!(state.context.messages, raw);
    assert!(!state.compaction.sdk_projection);

    let prepared = model.prepared.lock().unwrap();
    let [seen] = prepared.as_slice() else {
        panic!("one preparation expected, got {}", prepared.len());
    };
    assert_eq!(seen.before, state.context.visible_messages());
    let [BoundaryFact::Compaction { checkpoint }] = seen.facts.as_slice() else {
        panic!("one compaction fact expected: {:?}", seen.facts);
    };
    assert_eq!(*checkpoint, format!("ckpt-{}-0", state.caller_run_id()));
    // The checkpoint stands in for the purpose's successors; the latest instruction stays.
    let after: Vec<_> = seen
        .after
        .iter()
        .filter(|message| message.role != MessageRole::System)
        .collect();
    assert_eq!(after.len(), 3, "{after:?}");
    assert!(
        after
            .iter()
            .all(|message| message.role == MessageRole::User)
    );
    let text = |message: &Message| match &message.content[0] {
        ContentBlock::Text { text } => text.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(text(after[0]), "the goal");
    assert!(text(after[1]).starts_with(&format!("[COMPACTION CHECKPOINT {checkpoint}]")));
    assert_eq!(text(after[2]), "the latest instruction");
    // The identity the later request is declared under is the one prepared for.
    assert_eq!(state.sdk_boundary.reserve_id(), seen.boundary_id);
    runtime.cancel(state.caller_run_id()).unwrap();
}

// Given: a destination that is the SDK backend and a history whose cut would leave an assistant
//        message raw after the checkpoint
// When: the run compacts manually
// Then: nothing is prepared (a new session cannot be given an assistant turn) and nothing
//       commits
#[tokio::test]
async fn a_cut_that_leaves_an_assistant_message_is_refused_before_anything_is_prepared() {
    let model = Destination::new(true);
    let (_dir, _storage, runtime, mut state) = fixture(&model, &["a later answer"]).await;
    let raw = state.context.messages.clone();

    let error = crate::compaction::compact_now(&mut state, CompactionReason::Manual)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("more than user input"),
        "{error}"
    );
    assert!(model.prepared.lock().unwrap().is_empty());
    assert!(state.context.checkpoints().is_empty());
    assert_eq!(state.context.messages, raw);
    runtime.cancel(state.caller_run_id()).unwrap();
}

// Given: a model that routes to the SDK backend, and the reasons a compaction is made for
// When: the run's own reasons (manual, automatic, an agent's) compact at a turn boundary and
//       idle and a model switch are not asked here
// Then: the three own reasons prepare a session for their own checkpoint before anything
//       commits (the refusing backend changes nothing, the projection and turn-boundary switches
//       are back off); the agent's is refused as the tool batch it is
#[tokio::test]
async fn the_runs_own_reasons_open_the_sdk_summary_and_an_agents_waits_for_a_turn_boundary() {
    for reason in [CompactionReason::Manual, CompactionReason::Automatic] {
        let model = Destination::new(true);
        let (_dir, _storage, runtime, mut state) = fixture(&model, &[]).await;
        let raw = state.context.messages.clone();
        let before = state.compaction.clone();

        let error = crate::compaction::compact_now(&mut state, reason)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("the session cannot be stopped"),
            "{reason:?}: {error}"
        );
        let prepared = model.prepared.lock().unwrap();
        let [seen] = prepared.as_slice() else {
            panic!(
                "{reason:?}: one preparation expected, got {}",
                prepared.len()
            );
        };
        let [BoundaryFact::Compaction { checkpoint }] = seen.facts.as_slice() else {
            panic!("{reason:?}: one compaction fact expected: {:?}", seen.facts);
        };
        assert_eq!(*checkpoint, format!("ckpt-{}-0", state.caller_run_id()));
        assert!(state.context.checkpoints().is_empty(), "{reason:?}");
        assert_eq!(state.context.messages, raw, "{reason:?}");
        assert!(!state.compaction.sdk_projection, "{reason:?}");
        assert!(!state.compaction.sdk_turn_boundary_only, "{reason:?}");
        assert_eq!(
            (
                state.compaction.compaction_count,
                state.compaction.checkpoint_seq
            ),
            (before.compaction_count, before.checkpoint_seq),
            "{reason:?}: a refused preparation counts for nothing"
        );
        runtime.cancel(state.caller_run_id()).unwrap();
    }

    let model = Destination::new(true);
    let (_dir, _storage, runtime, mut state) = fixture(&model, &[]).await;
    let raw = state.context.messages.clone();
    let before = state.compaction.clone();
    let error = crate::compaction::compact_now(&mut state, CompactionReason::Agent)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        crate::compaction::CompactionError::SdkOpenTurn(crate::compaction::SdkOpenTurn::AgentCall)
    );
    assert!(model.prepared.lock().unwrap().is_empty());
    assert!(state.context.checkpoints().is_empty());
    assert_eq!(state.context.messages, raw);
    assert_eq!(state.compaction.compaction_count, before.compaction_count);
    assert!(!state.compaction.sdk_projection);
    assert!(!state.compaction.sdk_turn_boundary_only);
    runtime.cancel(state.caller_run_id()).unwrap();
}

fn tool_round(state: &mut LoopState, id: &str, results: bool) {
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: id.into(),
            name: "read".into(),
            input: serde_json::json!({"path": "a.txt"}),
        }],
    });
    if results {
        state
            .context
            .push_tool_result(id, tools::ToolResult::success("contents of a.txt"));
    }
}

fn diagnostics_of(receiver: &mut event_bus::EventReceiver) -> Vec<String> {
    receiver
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            event_bus::EventKind::Diagnostic(diagnostic)
                if diagnostic.code == event_bus::event::diagnostic_codes::COMPACTION_FAILED =>
            {
                Some(diagnostic.detail)
            }
            _ => None,
        })
        .collect()
}

// Given: a run toward the SDK backend whose last step called tools (the batch has no result yet,
//        or has all of them: the SDK session still waits for them), over the threshold
// When: the automatic compaction is asked at each request boundary, then the batch is answered,
//       the model answers and a new input arrives
// Then: every ask in the middle of the turn is refused with the typed reason before anything
//       is prepared (no session, no checkpoint, the same raw history, the same loop state) and
//       is shown once; the ask at the next turn boundary prepares the boundary and commits no
//       other way
#[tokio::test]
async fn an_automatic_compaction_in_the_middle_of_a_turn_is_refused_and_the_turn_boundary_still_compacts()
 {
    for answered in [false, true] {
        let model = Destination::new(true);
        let (_dir, _storage, runtime, mut state) = fixture(&model, &[]).await;
        let mut diagnostics = state.shared.bus.subscribe();
        tool_round(&mut state, "call-1", answered);
        let raw = state.context.messages.clone();
        let before = state.compaction.clone();

        for ask in 0..3 {
            let error = crate::compaction::compact_now(&mut state, CompactionReason::Automatic)
                .await
                .unwrap_err();
            assert_eq!(
                error,
                crate::compaction::CompactionError::SdkOpenTurn(
                    crate::compaction::SdkOpenTurn::ToolBatch
                ),
                "answered={answered} ask={ask}"
            );
            assert!(model.prepared.lock().unwrap().is_empty());
            assert!(state.context.checkpoints().is_empty());
            assert_eq!(state.context.messages, raw);
            assert_eq!(
                state.compaction,
                crate::compaction::policy::CompactionLoopState {
                    sdk_open_turn_reported: true,
                    ..before.clone()
                },
                "answered={answered} ask={ask}: only the report mark changed"
            );
        }
        assert_eq!(
            diagnostics_of(&mut diagnostics).len(),
            1,
            "answered={answered}: shown once"
        );

        // The turn ends, and the next input is a turn boundary.
        if !answered {
            state
                .context
                .push_tool_result("call-1", tools::ToolResult::success("contents of a.txt"));
        }
        state.context.push_assistant(assistant("the answer"));
        state.context.push_user("the next input");
        let error = crate::compaction::compact_now(&mut state, CompactionReason::Automatic)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("the session cannot be stopped"),
            "answered={answered}: {error}"
        );
        let prepared = model.prepared.lock().unwrap();
        let [seen] = prepared.as_slice() else {
            panic!("the turn boundary prepares once, got {}", prepared.len());
        };
        assert_eq!(seen.before, state.context.visible_messages());
        assert!(
            seen.after
                .iter()
                .filter(|message| message.role != MessageRole::System)
                .all(|message| message.role == MessageRole::User),
            "a new session is given user input only"
        );
        runtime.cancel(state.caller_run_id()).unwrap();
    }
}

// Given: a run toward the SDK backend at a turn boundary and each reason the compaction is held
//        back (disabled, cooldown, run limit, below the threshold, nothing safe to cut)
// When: the automatic compaction is asked
// Then: it ends with that reason, and no session was prepared, no checkpoint was made and the
//       raw history is as it was: a held-back compaction makes no boundary
#[tokio::test]
async fn a_held_back_automatic_compaction_toward_the_sdk_makes_no_boundary() {
    use crate::compaction::CompactionError as E;
    type Hold = fn(&mut LoopState);
    let cases: [(&str, Hold, E); 6] = [
        (
            "disabled",
            |state| state.shared.compaction.enabled = false,
            E::Disabled,
        ),
        (
            "cooldown",
            |state| {
                state.compaction.last_compaction_turn = Some(state.compaction.turn_counter);
                state.shared.compaction.cooldown_turns = 5;
            },
            E::Cooldown,
        ),
        (
            "run limit",
            |state| {
                state.compaction.compaction_count = 2;
                state.shared.compaction.max_compactions_per_run = 2;
            },
            E::BudgetExhausted,
        ),
        (
            "same boundary",
            |state| state.compaction.compacted_this_boundary = true,
            E::AlreadyThisBoundary,
        ),
        (
            "below the threshold",
            |state| state.shared.compaction.threshold = 1.0,
            E::TooSmall,
        ),
        (
            "nothing to cut",
            |state| state.context.messages.truncate(2),
            E::NothingToCompact,
        ),
    ];
    for (name, hold, expected) in cases {
        let model = Destination::new(true);
        let (_dir, _storage, runtime, mut state) = fixture(&model, &[]).await;
        hold(&mut state);
        let raw = state.context.messages.clone();
        let error = crate::compaction::compact_now(&mut state, CompactionReason::Automatic)
            .await
            .unwrap_err();
        assert_eq!(error, expected, "{name}");
        assert!(model.prepared.lock().unwrap().is_empty(), "{name}");
        assert!(state.context.checkpoints().is_empty(), "{name}");
        assert_eq!(state.context.messages, raw, "{name}");
        assert!(!state.compaction.sdk_projection, "{name}");
        assert!(!state.compaction.sdk_turn_boundary_only, "{name}");
        runtime.cancel(state.caller_run_id()).unwrap();
    }
}

// Given: a refused compaction in the middle of a turn that left the run over its window
// When: the loop gives the reason a run stops with
// Then: it names the typed refusal (and the run's own text, not a provider's), so the stop is
//       not mistaken for a failed summary
#[test]
fn a_run_over_its_window_in_an_open_turn_stops_with_the_typed_refusal_named() {
    let mut boundary = crate::compaction::diagnostics::BoundaryCompactions::default();
    boundary.observe(&Err(crate::compaction::CompactionError::SdkOpenTurn(
        crate::compaction::SdkOpenTurn::ToolBatch,
    )));
    let reason = crate::compaction::diagnostics::exhausted_reason(
        300_000,
        200_000,
        crate::compaction::estimator::EstimateBasis::SerializedBytes,
        &boundary,
        &crate::compaction::diagnostics::ContextBreakdown::measure(&[], &[]),
    );
    assert!(reason.starts_with("ContextWindowExhausted:"), "{reason}");
    assert!(
        reason.contains(&crate::compaction::SdkOpenTurn::ToolBatch.to_string()),
        "{reason}"
    );
}

// Given: a model that does not route to the SDK backend
// When: the run's own reasons compact
// Then: each is the ordinary compaction (the agent's too): nothing is prepared, no SDK
//       projection is made and no typed refusal applies, in the middle of a turn as well
#[tokio::test]
async fn the_runs_own_reasons_toward_another_destination_are_the_ordinary_compaction() {
    for reason in [
        CompactionReason::Manual,
        CompactionReason::Automatic,
        CompactionReason::Agent,
    ] {
        let model = Destination::new(false);
        let (_dir, _storage, runtime, mut state) = fixture(&model, &[]).await;
        tool_round(&mut state, "call-1", true);
        crate::compaction::compact_now(&mut state, reason)
            .await
            .unwrap();
        assert!(model.prepared.lock().unwrap().is_empty(), "{reason:?}");
        assert!(
            state
                .context
                .latest_checkpoint()
                .unwrap()
                .sdk_projection
                .is_none(),
            "{reason:?}"
        );
        runtime.cancel(state.caller_run_id()).unwrap();
    }
}

// Given: a manual compaction whose destination is not the SDK backend
// When: the run compacts
// Then: it is the ordinary compaction: nothing is prepared and no SDK projection is made
#[tokio::test]
async fn a_manual_compaction_toward_another_destination_is_the_ordinary_one() {
    let model = Destination::new(false);
    let (_dir, _storage, runtime, mut state) = fixture(&model, &[]).await;
    crate::compaction::compact_now(&mut state, CompactionReason::Manual)
        .await
        .unwrap();
    assert!(model.prepared.lock().unwrap().is_empty());
    assert!(
        state
            .context
            .latest_checkpoint()
            .unwrap()
            .sdk_projection
            .is_none()
    );
    runtime.cancel(state.caller_run_id()).unwrap();
}

// Given: a manual compaction whose destination is the SDK backend, and a history that holds
//        nothing a cut could replace (the purpose alone, or the purpose and its answer)
// When: the run compacts
// Then: the compaction ends as `NothingToCompact` and that is a boundary of none: nothing is
//       prepared, no checkpoint exists, the raw history and the projection switch are as they
//       were, and the boundary identity the run would use next was not taken
#[tokio::test]
async fn a_manual_compaction_with_nothing_to_cut_makes_no_boundary() {
    for kept in [2, 3] {
        let model = Destination::new(true);
        let (_dir, _storage, runtime, mut state) = fixture(&model, &[]).await;
        state.context.messages.truncate(kept);
        let raw = state.context.messages.clone();
        let next_id = state.sdk_boundary.reserve_id();

        let error = crate::compaction::compact_now(&mut state, CompactionReason::Manual)
            .await
            .unwrap_err();
        assert_eq!(
            error,
            crate::compaction::CompactionError::NothingToCompact,
            "{kept} messages"
        );
        assert!(model.prepared.lock().unwrap().is_empty(), "{kept}");
        assert!(state.context.checkpoints().is_empty(), "{kept}");
        assert_eq!(state.context.messages, raw, "{kept}");
        assert!(!state.compaction.sdk_projection, "{kept}");
        assert_eq!(state.sdk_boundary.reserve_id(), next_id, "{kept}");
        runtime.cancel(state.caller_run_id()).unwrap();
    }
}
