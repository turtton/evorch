//! A summary with a compactor chain tries its candidates one request at a time: each has its
//! own deadlines, its own verdict on an empty or cut-off answer, and its usage is counted.

use std::{sync::Arc, sync::Mutex, time::Duration};

use agents::Role;
use async_trait::async_trait;
use event_bus::{CompactionReason, EventBus};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec, Usage};

use super::{ModelSummarizer, SummarizeError, SummaryInput};
use crate::{AgentInvocationContext, AgentModel, RuntimeError, SummaryStage};

#[derive(Clone)]
enum Answer {
    Text(&'static str, FinishReason, u64),
    Hang,
    /// Takes this long (virtual time) and then answers.
    Slow(Duration, &'static str),
    Secret,
}

struct Candidates {
    answers: Vec<(SummaryStage, Answer)>,
    asked: Mutex<Vec<SummaryStage>>,
    staged: Vec<SummaryStage>,
}

fn response(text: &'static str, finish_reason: FinishReason, input_tokens: u64) -> ChatResponse {
    ChatResponse {
        usage_reported: true,
        message: Message {
            role: providers::Role::Assistant,
            content: vec![ContentBlock::Text { text: text.into() }],
        },
        usage: Usage {
            input_tokens,
            output_tokens: input_tokens / 10,
            ..Usage::default()
        },
        finish_reason,
    }
}

#[async_trait]
impl AgentModel for Candidates {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        panic!("summary must use streaming")
    }

    async fn complete_streaming(
        &self,
        invocation: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
        _: &EventBus,
    ) -> Result<ChatResponse, RuntimeError> {
        self.asked.lock().unwrap().push(invocation.summary_stage);
        let answer = self
            .answers
            .iter()
            .find(|(stage, _)| *stage == invocation.summary_stage)
            .map(|(_, answer)| answer.clone())
            .expect("the test scripts every candidate it asks");
        match answer {
            Answer::Text(text, finish_reason, input_tokens) => {
                Ok(response(text, finish_reason, input_tokens))
            }
            Answer::Hang => std::future::pending().await,
            Answer::Slow(delay, text) => {
                tokio::time::sleep(delay).await;
                Ok(response(text, FinishReason::Stop, 1))
            }
            Answer::Secret => Err(RuntimeError::ToolInputSecretDetected {
                reason: "secret".into(),
            }),
        }
    }

    fn summary_stages(&self, _: &AgentInvocationContext, _: Role) -> Vec<SummaryStage> {
        self.staged.clone()
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "candidates".into()
    }
}

const STAGES: [SummaryStage; 3] = [
    SummaryStage::Role(0),
    SummaryStage::Compactor(0),
    SummaryStage::Compactor(1),
];

fn summarizer(
    answers: Vec<(SummaryStage, Answer)>,
    preference: Option<crate::ModelPreference>,
) -> (ModelSummarizer, Arc<Candidates>) {
    let model = Arc::new(Candidates {
        answers,
        asked: Mutex::new(Vec::new()),
        staged: STAGES.to_vec(),
    });
    let summarizer = ModelSummarizer {
        review_basis: None,
        turn: None,
        model: model.clone(),
        role: Role::Worker,
        run_id: "run-stages".into(),
        category: None,
        model_preference: preference,
        idle_timeout: Duration::from_secs(60),
        timeout: Duration::from_secs(600),
    };
    (summarizer, model)
}

async fn run(
    summarizer: &ModelSummarizer,
    stages: &[SummaryStage],
) -> (
    Result<String, SummarizeError>,
    Option<Usage>,
    Vec<SummaryStage>,
) {
    let history = [Message {
        role: providers::Role::User,
        content: vec![ContentBlock::Text {
            text: "history".into(),
        }],
    }];
    let mut given_up = Vec::new();
    let (result, usage) = summarizer
        .summarize_in_stages(
            &SummaryInput {
                boundary: crate::compaction::cut::CutBoundary::User,
                goal: Some("goal"),
                compacted: &history,
            },
            false,
            stages,
            None,
            |stage, _| given_up.push(stage),
        )
        .await;
    (result, usage, given_up)
}

// Given: candidates that answer empty, cut off, and then well
// When: the summary runs / Then: each verdict is its own candidate's, the third is taken, and
// the budget is charged for all three requests, not only the last
#[tokio::test]
async fn an_empty_or_cut_off_answer_only_moves_on_and_every_request_is_charged() {
    let (summarizer, model) = summarizer(
        vec![
            (
                SummaryStage::Role(0),
                Answer::Text("", FinishReason::Stop, 100),
            ),
            (
                SummaryStage::Compactor(0),
                Answer::Text("partial", FinishReason::Length, 200),
            ),
            (
                SummaryStage::Compactor(1),
                Answer::Text("good summary", FinishReason::Stop, 300),
            ),
        ],
        None,
    );
    let (result, usage, given_up) = run(&summarizer, &STAGES).await;
    assert_eq!(result.unwrap(), "good summary");
    assert_eq!(*model.asked.lock().unwrap(), STAGES);
    assert_eq!(given_up, [STAGES[0], STAGES[1]]);
    let usage = usage.unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (600, 60));
}

// Given: every candidate answers empty
// When: the summary runs / Then: it fails with the last verdict and still reports the usage of
// all of them, so the structural fallback is charged like the requests that preceded it
#[tokio::test]
async fn every_candidate_failing_reports_the_usage_of_all_of_them() {
    let (summarizer, _) = summarizer(
        STAGES
            .iter()
            .map(|stage| (*stage, Answer::Text("", FinishReason::Stop, 100)))
            .collect(),
        None,
    );
    let (result, usage, _) = run(&summarizer, &STAGES).await;
    assert!(matches!(result, Err(SummarizeError::EmptySummary)));
    assert_eq!(usage.unwrap().input_tokens, 300);
}

// Given: a first candidate that never answers, and a second that needs 50 s of a 60 s idle limit
// When: the summary runs in virtual time / Then: the first is given up at its own idle limit and
// the second gets a fresh one, so it finishes; one timer over both would have fired in it
#[tokio::test(start_paused = true)]
async fn each_candidate_has_its_own_deadlines() {
    let (summarizer, model) = summarizer(
        vec![
            (SummaryStage::Role(0), Answer::Hang),
            (
                SummaryStage::Compactor(0),
                Answer::Slow(Duration::from_secs(50), "slow summary"),
            ),
        ],
        None,
    );
    let (result, _, given_up) = run(&summarizer, &STAGES[..2]).await;
    assert_eq!(result.unwrap(), "slow summary");
    assert_eq!(given_up.len(), 1);
    assert_eq!(model.asked.lock().unwrap().len(), 2);
}

// Given: a candidate whose request carried a tool input secret
// When: the summary runs / Then: no other model is asked
#[tokio::test]
async fn a_tool_input_secret_stops_at_once() {
    let (summarizer, model) = summarizer(
        vec![
            (SummaryStage::Role(0), Answer::Secret),
            (
                SummaryStage::Compactor(0),
                Answer::Text("never", FinishReason::Stop, 1),
            ),
        ],
        None,
    );
    let (result, _, _) = run(&summarizer, &STAGES[..2]).await;
    assert!(matches!(
        result,
        Err(SummarizeError::Model(
            RuntimeError::ToolInputSecretDetected { .. }
        ))
    ));
    assert_eq!(*model.asked.lock().unwrap(), [SummaryStage::Role(0)]);
}

// Given: a model that offers the candidates
// When: the candidates of a summary are chosen / Then: a model-switch re-summary and an explicit
// model keep the one unstaged request; an ordinary summary gets the candidates
#[test]
fn a_model_switch_resummary_and_an_explicit_model_are_not_staged() {
    let (ordinary, _) = summarizer(Vec::new(), None);
    assert_eq!(
        crate::compaction::summary_stages(CompactionReason::Agent, &ordinary),
        STAGES
    );
    assert_eq!(
        crate::compaction::summary_stages(CompactionReason::ModelSwitch, &ordinary),
        [SummaryStage::Whole]
    );
    let (explicit, _) = summarizer(
        Vec::new(),
        Some(crate::ModelPreference {
            profile: "kimi".into(),
            model: None,
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
    );
    assert_eq!(
        crate::compaction::summary_stages(CompactionReason::Agent, &explicit),
        [SummaryStage::Whole]
    );
}
