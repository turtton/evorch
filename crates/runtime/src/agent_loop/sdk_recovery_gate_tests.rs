//! #1855: the completion of a boundary that stopped the run's SDK session and was not committed
//! is asked for the session's own preparation under none of the rules that hold a new
//! compaction back, never falls back to another summary, and stops before anything is prepared
//! when the run's next request is not proved to go to the stopped session.

use super::continuity_tests::stored_fixture_in;
use super::*;
use crate::compaction::sdk_stopped::{Recovery, recover};
use crate::{PreparedSdkBoundary, SdkBoundaryRefusal, SdkBoundaryRequest, SdkFirstRequest};
use providers::provider::claude_agent_sdk::StoppedBoundary;
use providers::{Message, Role as MessageRole};
use std::sync::Mutex;

/// A model whose proof of the run's next request is `proved`, that refuses to prepare the
/// session (as a backend that cannot confirm the old session would) and records what it was asked.
pub(crate) struct Proves {
    proved: Result<Option<SdkFirstRequest>, ()>,
    prepared: Mutex<Vec<bool>>,
    asked: Mutex<usize>,
}

impl Proves {
    pub(crate) fn new(proved: Result<Option<SdkFirstRequest>, ()>) -> Arc<Self> {
        Arc::new(Self {
            proved,
            prepared: Mutex::default(),
            asked: Mutex::default(),
        })
    }

    pub(crate) fn prepared(&self) -> Vec<bool> {
        self.prepared.lock().unwrap().clone()
    }

    fn asked(&self) -> usize {
        *self.asked.lock().unwrap()
    }
}

#[async_trait::async_trait]
impl AgentModel for Proves {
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
        *self.asked.lock().unwrap() += 1;
        Ok(false)
    }

    async fn sdk_recovery_request(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
        _: &crate::ResponsesReplayState,
    ) -> Result<Option<SdkFirstRequest>, crate::RuntimeError> {
        self.proved
            .clone()
            .map_err(|()| crate::RuntimeError::Model {
                reason: "the pinned member is unavailable".into(),
            })
    }

    async fn prepare_sdk_boundary(
        &self,
        request: SdkBoundaryRequest<'_>,
    ) -> Result<Option<PreparedSdkBoundary>, SdkBoundaryRefusal> {
        self.prepared.lock().unwrap().push(request.recovery);
        Err(SdkBoundaryRefusal("the session cannot be stopped".into()))
    }
}

pub(crate) fn proof() -> SdkFirstRequest {
    SdkFirstRequest {
        route: routing::ResolvedRoute {
            profile: "sdk".into(),
            model_id: "model".into(),
            attributes: config::ModelAttributes::default(),
        },
        max_tokens: None,
        reasoning_effort: None,
        edit_tool: config::EditToolConfig::Edit,
        tools: Vec::new(),
    }
}

pub(crate) fn held() -> StoppedBoundary {
    StoppedBoundary {
        boundary_id: "boundary-1".into(),
        checkpoint: "ckpt-1".into(),
        refusal: None,
    }
}

fn assistant(text: &str) -> Message {
    Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

pub(crate) async fn fixture(
    model: &Arc<Proves>,
) -> (
    tempfile::TempDir,
    storage::Storage,
    crate::AgentRuntime,
    LoopState,
) {
    let (dir, storage, runtime, mut state) = stored_fixture_in("sdk-recovery-gate.db", false).await;
    state.shared.model = model.clone();
    state.shared.compaction.summarizer = crate::compaction::policy::SummarizerKindSel::Structural;
    state.shared.compaction.max_summary_bytes = 16_384;
    state.shared.compaction.threshold = 0.0;
    state.context.messages.clear();
    state.context.push_system("system");
    state.context.push_user("the goal");
    state.context.push_assistant(assistant("Decision: keep it"));
    state.context.push_user("the latest instruction");
    (dir, storage, runtime, state)
}

fn stopped(outcome: Recovery) -> String {
    match outcome {
        Recovery::Stopped(reason) => reason,
        Recovery::Recovered(_) | Recovery::Committed(_) => panic!("nothing can be completed here"),
        Recovery::Secret => panic!("no secret"),
    }
}

// Given: a stopped boundary whose next request is proved to go to the SDK backend, a backend
//        that refuses to prepare the session, and each rule that holds a new compaction back
//        (the setting, the cooldown, the run's limit, the same boundary, the threshold, the pause
//        of automatic compaction)
// When: the boundary is completed
// Then: the session is prepared once under none of the rules, for the completion of the stopped
//       boundary; the refusal ends the attempt with nothing committed (no checkpoint, the same raw
//       history, no other summary written in its place); the loop state is as it was, the
//       completion's own allowance is gone, and a compaction asked afterwards is held back by the
//       same rule as before
#[tokio::test]
async fn a_stopped_boundarys_completion_reaches_the_session_under_every_rule_that_holds_a_new_compaction()
 {
    type Hold = (&'static str, Box<dyn Fn(&mut LoopState)>);
    let holds: Vec<Hold> = vec![
        (
            "disabled",
            Box::new(|state| state.shared.compaction.enabled = false),
        ),
        (
            "cooldown",
            Box::new(|state| state.compaction.retry_after_turn = 99),
        ),
        (
            "the run's limit",
            Box::new(|state| state.compaction.compaction_count = 10_000),
        ),
        (
            "the same boundary",
            Box::new(|state| state.compaction.compacted_this_boundary = true),
        ),
        (
            "the threshold",
            Box::new(|state| state.shared.compaction.threshold = 1_000.0),
        ),
        (
            "a pause",
            Box::new(|state| state.compaction.auto_suspended = true),
        ),
    ];
    for (what, hold) in holds {
        let model = Proves::new(Ok(Some(proof())));
        let (_dir, _storage, runtime, mut state) = fixture(&model).await;
        hold(&mut state);
        let (raw, before) = (state.context.messages.clone(), state.compaction.clone());

        let reason = stopped(recover(&mut state, &held()).await);
        assert!(
            reason.contains("could not be completed") && reason.contains("Nothing was committed"),
            "{what}: {reason}"
        );
        assert_eq!(
            model.prepared(),
            [true],
            "{what}: prepared once, as a recovery"
        );
        assert!(state.context.checkpoints().is_empty(), "{what}");
        assert_eq!(state.context.messages, raw, "{what}");
        assert_eq!(
            state.compaction, before,
            "{what}: the loop state is as it was"
        );
        assert_eq!(model.asked(), 0, "{what}: the destination is the proof's");

        let held_back =
            crate::compaction::compact_now(&mut state, CompactionReason::Automatic).await;
        assert!(held_back.is_err(), "{what}");
        assert_eq!(model.prepared(), [true], "{what}: the rule holds again");
        runtime.cancel(state.caller_run_id()).unwrap();
    }
}

// Given: a stopped boundary whose next request is not proved to go to the stopped session: it
//        does not go to the SDK backend, or its pinned member cannot serve it
// When: the boundary is completed
// Then: nothing is prepared and nothing is committed or summarized another way (the summarizer
//       is structural here, and no checkpoint is written); the reason says where the run has to
//       go, and the history and loop state are untouched
#[tokio::test]
async fn a_stopped_boundarys_completion_never_falls_back_to_another_summary() {
    for (what, proved) in [
        ("another backend", Ok(None)),
        ("an unavailable member", Err(())),
    ] {
        let model = Proves::new(proved);
        let (_dir, _storage, runtime, mut state) = fixture(&model).await;
        let (raw, before) = (state.context.messages.clone(), state.compaction.clone());

        let reason = stopped(recover(&mut state, &held()).await);
        assert!(
            reason.contains("select the Claude Agent SDK model")
                && reason.contains("nothing was sent"),
            "{what}: {reason}"
        );
        assert!(model.prepared().is_empty(), "{what}");
        assert!(state.context.checkpoints().is_empty(), "{what}");
        assert_eq!(state.context.messages, raw, "{what}");
        assert_eq!(state.compaction, before, "{what}");
        runtime.cancel(state.caller_run_id()).unwrap();
    }
}

// Given: a stopped boundary whose model selection has not produced a request yet, with nothing
//        in the run's records that says which member the stopped session was started for
// When: the boundary is completed
// Then: the run stops before the session is prepared, with the selection's reason; a selection
//       that is already prepared goes on to the session's preparation
#[tokio::test]
async fn an_unproven_selection_stops_before_the_boundary_is_prepared() {
    let model = Proves::new(Ok(Some(proof())));
    let (_dir, _storage, runtime, mut state) = fixture(&model).await;
    state.input_selection_transition = Some(crate::restore::InputSelectionTransition {
        previous_preference: None,
        prepared: false,
    });
    let (raw, before) = (state.context.messages.clone(), state.compaction.clone());

    let reason = stopped(recover(&mut state, &held()).await);
    assert!(
        reason.contains("not proven to be that session's")
            && reason.contains("nothing records the member"),
        "{reason}"
    );
    assert!(model.prepared().is_empty());
    assert!(state.context.checkpoints().is_empty());
    assert_eq!(state.context.messages, raw);
    assert_eq!(state.compaction, before);
    assert!(state.input_selection_transition.is_some(), "kept as it was");

    state.input_selection_transition = Some(crate::restore::InputSelectionTransition {
        previous_preference: None,
        prepared: true,
    });
    let reason = stopped(recover(&mut state, &held()).await);
    assert!(reason.contains("could not be completed"), "{reason}");
    assert_eq!(
        model.prepared(),
        [true],
        "a prepared selection is not in question"
    );
    runtime.cancel(state.caller_run_id()).unwrap();
}
