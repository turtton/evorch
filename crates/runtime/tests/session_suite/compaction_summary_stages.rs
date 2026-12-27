//! The order in which a model summary tries models when `agents.roles.compactor` has a
//! chain: the run's own model, then the compactor's chain, then the rest of the role's chain,
//! then the structural summary. Without a compactor chain it is the one request it always was.

use crate::support;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use agents::Role;
use async_trait::async_trait;
use config::{CompactionConfig, SummarizerKind};
use event_bus::{AgentRunPhase, CompactionEvent, EventBus, EventKind, LifecycleEvent};
use providers::{ChatResponse, FinishReason, Message, ToolSpec};
use runtime::{
    AgentInvocationContext, AgentModel, AgentRuntime, RunConfig, RunId, RuntimeError, SummaryStage,
    SystemPromptCatalog,
};
use sandbox::DirectSandbox;
use tools::ToolExecutor;

use support::text_response;

const SYSTEM_TEXT: &str = "stable-system-prefix";

#[derive(Clone, Copy)]
enum Step {
    /// The stage answers with this summary.
    Summary(&'static str),
    /// The stage fails like a provider that is down.
    Fail,
    /// The stage never answers; only its deadline ends it.
    Hang,
}

/// A model whose summary requests are answered per [`SummaryStage`] and whose agent requests
/// follow a script. It records the stages it was asked for, in order.
struct StagedModel {
    stages_offered: Vec<SummaryStage>,
    steps: Vec<(SummaryStage, Step)>,
    agent_script: Mutex<VecDeque<ChatResponse>>,
    stages: Mutex<Vec<SummaryStage>>,
}

impl StagedModel {
    fn new(stages_offered: Vec<SummaryStage>, steps: Vec<(SummaryStage, Step)>) -> Arc<Self> {
        Arc::new(Self {
            stages_offered,
            steps,
            agent_script: Mutex::new(
                [
                    text_response(&"old-reply ".repeat(20), FinishReason::Stop),
                    text_response("done", FinishReason::Stop),
                ]
                .into(),
            ),
            stages: Mutex::new(Vec::new()),
        })
    }

    fn stages(&self) -> Vec<SummaryStage> {
        self.stages.lock().unwrap().clone()
    }
}

#[async_trait]
impl AgentModel for StagedModel {
    fn summary_stages(
        &self,
        _invocation: &AgentInvocationContext,
        _role: Role,
    ) -> Vec<SummaryStage> {
        self.stages_offered.clone()
    }

    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        _role: Role,
        _messages: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        if invocation.purpose != event_bus::RequestPurpose::Compaction {
            return Ok(self
                .agent_script
                .lock()
                .unwrap()
                .pop_front()
                .expect("agent script is not exhausted"));
        }
        self.stages.lock().unwrap().push(invocation.summary_stage);
        let step = self
            .steps
            .iter()
            .find(|(stage, _)| *stage == invocation.summary_stage)
            .map(|(_, step)| *step)
            .expect("the test scripts every stage it expects");
        match step {
            Step::Summary(text) => Ok(text_response(text, FinishReason::Stop)),
            Step::Fail => Err(RuntimeError::Model {
                reason: "summary model unavailable".into(),
            }),
            Step::Hang => std::future::pending().await,
        }
    }

    fn selected_model(&self, _role: Role, _category: Option<&str>) -> String {
        "staged-model".into()
    }
}

fn runtime_with(model: Arc<StagedModel>) -> (AgentRuntime, Arc<EventBus>) {
    let bus = Arc::new(EventBus::new(4096));
    let executor = Arc::new(ToolExecutor::with_standard_tools(
        Arc::clone(&bus),
        Arc::new(DirectSandbox::new_unchecked()),
    ));
    let mut catalog = SystemPromptCatalog::builder();
    for role in [
        Role::Orchestrator,
        Role::Explorer,
        Role::Worker,
        Role::Reviewer,
    ] {
        catalog = catalog.role_baseline(role, SYSTEM_TEXT);
    }
    for family in [
        "family-claude",
        "family-openai-reasoning",
        "family-gpt",
        "family-gemini",
        "family-kimi",
        "family-generic",
    ] {
        catalog = catalog.family_section(family, "family");
    }
    let settings = CompactionConfig {
        context_window_tokens: 1_000_000,
        keep_recent_tokens: 1,
        cooldown_turns: 1,
        max_summary_bytes: 4096,
        summarizer: SummarizerKind::Model,
        ..CompactionConfig::default()
    };
    let runtime = AgentRuntime::new(Arc::clone(&bus), executor, model)
        .with_system_prompts(Arc::new(catalog.build().expect("complete test catalog")))
        .with_compaction(settings);
    (runtime, bus)
}

async fn through_waiting(receiver: &mut event_bus::EventReceiver, run: RunId) {
    loop {
        let event = receiver.recv().await.expect("event bus remains open");
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            &event.kind
            && run_id == &run.to_string()
        {
            match to {
                AgentRunPhase::Waiting => return,
                AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped => {
                    panic!("run ended before it waited: {to:?}")
                }
                AgentRunPhase::Pending | AgentRunPhase::Running => {}
            }
        }
    }
}

/// Compacts an interactive run once and returns the summary the checkpoint kept.
async fn compact_once(model: &Arc<StagedModel>) -> String {
    let review_storage = support::ReviewStorage::new();
    let (runtime, bus) = runtime_with(Arc::clone(model));
    let mut receiver = bus.subscribe();
    let run_id = runtime.delegate_background(
        Role::Worker,
        "summary-stage-request ".repeat(12),
        RunConfig {
            interactive: true,
            ..RunConfig::default()
        },
    );
    through_waiting(&mut receiver, run_id).await;
    assert_eq!(runtime.compact(run_id), Ok(()));
    review_storage.attach(&runtime);
    runtime
        .send_message(run_id, "summary-stage-resume".to_string())
        .expect("waiting run resumes");
    assert_eq!(runtime.wait(run_id).await, Ok(AgentRunPhase::Done));
    let mut summaries = receiver
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Compaction(CompactionEvent::Compacted { summary, .. }) => Some(summary),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(summaries.len(), 1, "{summaries:?}");
    summaries.remove(0)
}

const CHAIN: [SummaryStage; 4] = [
    SummaryStage::Role(0),
    SummaryStage::Compactor(0),
    SummaryStage::Compactor(1),
    SummaryStage::Role(1),
];

fn steps(
    own: Step,
    compactor_first: Step,
    compactor_second: Step,
    rest: Step,
) -> Vec<(SummaryStage, Step)> {
    vec![
        (SummaryStage::Whole, own),
        (CHAIN[0], own),
        (CHAIN[1], compactor_first),
        (CHAIN[2], compactor_second),
        (CHAIN[3], rest),
    ]
}

#[tokio::test]
async fn without_a_compactor_the_summary_is_the_single_request_it_always_was() {
    // Given: a model that offers no candidates.
    let model = StagedModel::new(
        vec![SummaryStage::Whole],
        steps(Step::Summary("whole"), Step::Fail, Step::Fail, Step::Fail),
    );
    // When: the run is compacted.
    let summary = compact_once(&model).await;
    // Then: one unstaged request answered.
    assert_eq!(model.stages(), [SummaryStage::Whole]);
    assert!(summary.contains("whole"), "{summary}");
}

#[tokio::test]
async fn without_a_compactor_a_failed_summary_goes_straight_to_the_structural_summary() {
    // Given: a model that offers no candidates, and the summary model fails.
    let model = StagedModel::new(
        vec![SummaryStage::Whole],
        steps(
            Step::Fail,
            Step::Summary("unused"),
            Step::Summary("unused"),
            Step::Summary("unused"),
        ),
    );
    // When
    let summary = compact_once(&model).await;
    // Then: no other candidate was asked for.
    assert_eq!(model.stages(), [SummaryStage::Whole]);
    assert!(summary.contains("Goal / Contract"), "{summary}");
}

#[tokio::test]
async fn the_runs_own_model_summarizes_before_the_compactor() {
    // Given: a compactor chain, and the run's own model answers.
    let model = StagedModel::new(
        CHAIN.to_vec(),
        steps(
            Step::Summary("own"),
            Step::Summary("compactor"),
            Step::Summary("compactor-second"),
            Step::Summary("rest"),
        ),
    );
    // When
    let summary = compact_once(&model).await;
    // Then: the compactor is not used.
    assert_eq!(model.stages(), [CHAIN[0]]);
    assert!(summary.contains("own"), "{summary}");
}

#[tokio::test]
async fn a_failed_run_model_moves_on_to_the_compactor_before_the_rest_of_the_chain() {
    // Given: the run's own model fails and the compactor answers.
    let model = StagedModel::new(
        CHAIN.to_vec(),
        steps(
            Step::Fail,
            Step::Summary("compactor"),
            Step::Summary("compactor-second"),
            Step::Summary("rest"),
        ),
    );
    // When
    let summary = compact_once(&model).await;
    // Then: neither the compactor's second model nor the rest of the role's chain is reached.
    assert_eq!(model.stages(), [CHAIN[0], CHAIN[1]]);
    assert!(summary.contains("compactor"), "{summary}");
}

#[tokio::test]
async fn a_compactor_model_that_answers_empty_hands_over_to_the_next_compactor_model() {
    // Given: the run's own model fails, and the compactor's first model answers nothing.
    let model = StagedModel::new(
        CHAIN.to_vec(),
        steps(
            Step::Fail,
            Step::Summary(""),
            Step::Summary("compactor-second"),
            Step::Summary("rest"),
        ),
    );
    // When
    let summary = compact_once(&model).await;
    // Then: the verdict on the empty summary is the first model's, and the second is asked.
    assert_eq!(model.stages(), [CHAIN[0], CHAIN[1], CHAIN[2]]);
    assert!(summary.contains("compactor-second"), "{summary}");
}

#[tokio::test(start_paused = true)]
async fn a_compactor_model_that_hangs_hands_over_to_the_next_at_its_own_deadline() {
    // Given: the run's own model fails and the compactor's first model never answers, so only its
    // idle deadline ends it, in virtual time.
    let model = StagedModel::new(
        CHAIN.to_vec(),
        steps(
            Step::Fail,
            Step::Hang,
            Step::Summary("compactor-second"),
            Step::Summary("rest"),
        ),
    );
    // When
    let summary = compact_once(&model).await;
    // Then: the compactor's second model still got its own request.
    assert_eq!(model.stages(), [CHAIN[0], CHAIN[1], CHAIN[2]]);
    assert!(summary.contains("compactor-second"), "{summary}");
}

#[tokio::test]
async fn the_rest_of_the_role_chain_follows_a_failed_compactor() {
    // Given: the run's own model and the whole compactor chain fail.
    let model = StagedModel::new(
        CHAIN.to_vec(),
        steps(Step::Fail, Step::Fail, Step::Fail, Step::Summary("rest")),
    );
    // When
    let summary = compact_once(&model).await;
    // Then
    assert_eq!(model.stages(), CHAIN);
    assert!(summary.contains("rest"), "{summary}");
}

#[tokio::test]
async fn every_candidate_failing_leaves_the_structural_summary() {
    // Given: every candidate fails.
    let model = StagedModel::new(
        CHAIN.to_vec(),
        steps(Step::Fail, Step::Fail, Step::Fail, Step::Fail),
    );
    // When
    let summary = compact_once(&model).await;
    // Then: each was tried once, and the checkpoint is the structural summary.
    assert_eq!(model.stages(), CHAIN);
    assert!(summary.contains("Goal / Contract"), "{summary}");
}
