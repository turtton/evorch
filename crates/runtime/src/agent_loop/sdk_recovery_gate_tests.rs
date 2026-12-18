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
    /// The conversation before and the one the session would start from (System excluded), of
    /// each preparation asked for.
    seen: Mutex<Vec<(Vec<Message>, Vec<Message>)>>,
    asked: Mutex<usize>,
}

impl Proves {
    pub(crate) fn new(proved: Result<Option<SdkFirstRequest>, ()>) -> Arc<Self> {
        Arc::new(Self {
            proved,
            prepared: Mutex::default(),
            seen: Mutex::default(),
            asked: Mutex::default(),
        })
    }

    pub(crate) fn prepared(&self) -> Vec<bool> {
        self.prepared.lock().unwrap().clone()
    }

    fn seen(&self) -> Vec<(Vec<Message>, Vec<Message>)> {
        self.seen.lock().unwrap().clone()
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
        let without_system = |messages: &[Message]| {
            messages
                .iter()
                .filter(|message| message.role != MessageRole::System)
                .cloned()
                .collect::<Vec<_>>()
        };
        self.seen.lock().unwrap().push((
            without_system(request.before),
            without_system(request.after),
        ));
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
        cut: 3,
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

fn plain(text: &str) -> Message {
    Message {
        role: MessageRole::User,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

fn call(id: &str) -> Message {
    Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: id.into(),
            name: "read".into(),
            input: serde_json::json!({ "path": "a.txt" }),
        }],
    }
}

fn result(id: &str) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_call_id: id.into(),
        content: vec![providers::ToolResultContent::Text {
            text: "contents".into(),
        }],
        is_error: false,
    }
}

/// What a recovery attempt made of `state`, for a comparison with the same run without the input.
async fn attempt(
    model: &Arc<Proves>,
    messages: Vec<Message>,
    cut: usize,
) -> (String, Vec<(Vec<Message>, Vec<Message>)>) {
    let (_dir, _storage, runtime, mut state) = fixture(model).await;
    state.context.messages.clear();
    state.context.push_system("system");
    state.context.messages.extend(messages);
    let before = model.seen().len();
    let reason = stopped(recover(&mut state, &StoppedBoundary { cut, ..held() }).await);
    let run = state.caller_run_id().to_string();
    runtime.cancel(state.caller_run_id()).unwrap();
    // The checkpoint's identifier names the run: it is not what is compared between two runs.
    let anonymous = |messages: Vec<Message>| -> Vec<Message> {
        messages
            .into_iter()
            .map(|mut message| {
                for block in &mut message.content {
                    if let ContentBlock::Text { text } = block {
                        *text = text.replace(&run, "RUN");
                    }
                }
                message
            })
            .collect()
    };
    let seen = model
        .seen()
        .split_off(before)
        .into_iter()
        .map(|(before, after)| (anonymous(before), anonymous(after)))
        .collect();
    (reason, seen)
}

// Given: a boundary stopped with input saved after it, and the same run without that input
// When: both are completed
// Then: the session is asked to start from the stopped history alone (the projection of
//       the run without the input) followed by the input where no tool batch was open, and
//       from the projection alone where one was (its results reach the session in B); the
//       conversation before the boundary is the whole saved history, input included
#[tokio::test]
async fn input_saved_after_a_stopped_boundary_follows_the_projection_it_stopped_on() {
    let model = Proves::new(Ok(Some(proof())));
    let goal = || plain("the goal");
    let settled = vec![goal(), assistant("Decision: keep it"), plain("next")];
    let tail = || vec![plain("one"), plain("two")];

    let (_, without) = attempt(&model, settled.clone(), 3).await;
    let (_, with) = attempt(&model, [settled.clone(), tail()].concat(), 3).await;
    let (without, with) = (&without[0], &with[0]);
    assert_eq!(with.1, [without.1.clone(), tail()].concat(), "no batch");
    assert_eq!(with.0, [without.0.clone(), tail()].concat());

    let batch = vec![
        goal(),
        assistant("Decision: keep it"),
        plain("next"),
        call("c1"),
        Message {
            role: MessageRole::User,
            content: vec![result("c1")],
        },
    ];
    let (_, without) = attempt(&model, batch.clone(), 5).await;
    let (_, with) = attempt(&model, [batch, tail()].concat(), 5).await;
    let (without, with) = (&without[0], &with[0]);
    assert_eq!(
        with.1, without.1,
        "an open batch's results reach B, not the projection"
    );
    assert_eq!(with.0.len(), without.0.len() + 2);
}

// Given: a boundary stopped on a history that now holds, after it, tool results and plain
//        input together, plain input after a tool batch without its results, text beside a
//        block the SDK cannot deliver as user input, model output, or nothing like the cut
//        it recorded
// When: the boundary is completed
// Then: the run is refused before anything is prepared, with a reason that says continuing
//       does not help; the history, the checkpoints and the loop state are as they were
#[tokio::test]
async fn a_stopped_boundary_is_refused_with_input_it_cannot_follow() {
    let goal = || plain("the goal");
    let anthropic = Message {
        role: MessageRole::User,
        content: vec![
            ContentBlock::Text { text: "x".into() },
            ContentBlock::Anthropic {
                block: serde_json::json!({ "type": "thinking" }),
                prefix_hash: None,
            },
        ],
    };
    let cases: Vec<(&str, Vec<Message>, usize)> = vec![
        (
            "results and text in one message",
            vec![
                goal(),
                assistant("a"),
                Message {
                    role: MessageRole::User,
                    content: vec![ContentBlock::Text { text: "x".into() }, result("c1")],
                },
            ],
            2,
        ),
        (
            "plain input after a batch without its results",
            vec![goal(), call("c1"), plain("late")],
            2,
        ),
        (
            "a block of the SDK's own",
            vec![goal(), assistant("a"), anthropic],
            2,
        ),
        (
            "model output",
            vec![goal(), assistant("a"), assistant("b")],
            2,
        ),
        ("a cut beyond the history", vec![goal(), assistant("a")], 9),
    ];
    for (what, messages, cut) in cases {
        let model = Proves::new(Ok(Some(proof())));
        let (_dir, _storage, runtime, mut state) = fixture(&model).await;
        state.context.messages.clear();
        state.context.push_system("system");
        state.context.messages.extend(messages);
        let (raw, before) = (state.context.messages.clone(), state.compaction.clone());

        let reason = stopped(recover(&mut state, &StoppedBoundary { cut, ..held() }).await);
        assert!(
            reason.contains("does not change this")
                && reason.contains("Nothing was committed")
                && !reason.contains("try the same boundary again"),
            "{what}: {reason}"
        );
        assert!(model.prepared().is_empty(), "{what}");
        assert!(state.context.checkpoints().is_empty(), "{what}");
        assert_eq!(state.context.messages, raw, "{what}");
        assert_eq!(state.compaction, before, "{what}");
        runtime.cancel(state.caller_run_id()).unwrap();
    }
}

// Given: a stopped boundary with plain input after it that, with the projection, no longer
//        fits the context window
// When: the boundary is completed, and then again without that input
// Then: the first is refused before the session is prepared, with the window as the reason and
//       the history and loop state unchanged; the second reaches the session's preparation
#[tokio::test]
async fn input_that_does_not_fit_the_window_after_a_stopped_boundary_is_refused() {
    let model = Proves::new(Ok(Some(proof())));
    let (_dir, _storage, runtime, mut state) = fixture(&model).await;
    state.shared.compaction.context_window_tokens = 4_000;
    state.context.push_user(&"w".repeat(4 * 4_000));
    let (raw, before) = (state.context.messages.clone(), state.compaction.clone());

    let reason = stopped(recover(&mut state, &held()).await);
    assert!(
        reason.contains("does not fit the context window")
            && reason.contains("does not change this"),
        "{reason}"
    );
    assert!(model.prepared().is_empty());
    assert!(state.context.checkpoints().is_empty());
    assert_eq!(state.context.messages, raw);
    assert_eq!(state.compaction, before);

    state.context.messages.pop();
    let reason = stopped(recover(&mut state, &held()).await);
    assert!(reason.contains("could not be completed"), "{reason}");
    assert_eq!(model.prepared(), [true]);
    runtime.cancel(state.caller_run_id()).unwrap();
}

// Given: a boundary stopped on a history up to a tool call, whose results (all of them) were
//        saved after it and nothing else
// When: the boundary is completed
// Then: it takes the path it always took: the session's preparation is reached with the
//       whole history before the boundary
#[tokio::test]
async fn results_alone_after_a_stopped_boundary_take_the_existing_path() {
    let model = Proves::new(Ok(Some(proof())));
    let batch = vec![
        plain("the goal"),
        assistant("Decision: keep it"),
        plain("next"),
        call("c1"),
        Message {
            role: MessageRole::User,
            content: vec![result("c1")],
        },
    ];
    let (reason, seen) = attempt(&model, batch.clone(), 4).await;
    assert!(reason.contains("could not be completed"), "{reason}");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, batch);
}
