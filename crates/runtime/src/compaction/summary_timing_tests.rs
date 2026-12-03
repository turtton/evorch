use std::{sync::Arc, time::Duration};

use agents::Role;
use async_trait::async_trait;
use event_bus::{Event, EventBus, MessageEvent};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec, Usage};

use super::{ModelSummarizer, SummarizeError, Summarizer, SummaryInput};
use crate::compaction::policy::CompactionSettings;
use crate::{AgentInvocationContext, AgentModel, RuntimeError};

struct SlowStream {
    interval: Duration,
    chunks: u32,
}

#[async_trait]
impl AgentModel for SlowStream {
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
        tools: &[ToolSpec],
        bus: &EventBus,
    ) -> Result<ChatResponse, RuntimeError> {
        assert!(tools.is_empty());
        assert_eq!(invocation.category.as_deref(), Some("coding"));
        assert_eq!(
            invocation.model_preference.as_ref().unwrap().profile,
            "kimi"
        );
        for _ in 0..self.chunks {
            tokio::time::sleep(self.interval).await;
            bus.emit(Event::new(MessageEvent::ReasoningDelta {
                run_id: Some(invocation.run_id.clone()),
                delta: "summary reasoning".into(),
            }));
        }
        Ok(ChatResponse {
            usage_reported: true,
            message: Message {
                role: providers::Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "continuation summary".into(),
                }],
            },
            usage: Usage {
                input_tokens: 1200,
                output_tokens: 40,
                cache_read_tokens: 1000,
                ..Usage::default()
            },
            finish_reason: FinishReason::Stop,
        })
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "slow-stream".into()
    }
}

fn summarizer(interval: u64, chunks: u32) -> ModelSummarizer {
    let settings = CompactionSettings::from(&config::CompactionConfig::default());
    assert_eq!(settings, CompactionSettings::default());
    ModelSummarizer {
        review_basis: None,
        turn: None,
        model: Arc::new(SlowStream {
            interval: Duration::from_secs(interval),
            chunks,
        }),
        role: Role::Worker,
        run_id: "run-summary".into(),
        category: Some("coding".into()),
        model_preference: Some(crate::ModelPreference {
            profile: "kimi".into(),
            model: None,
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        idle_timeout: Duration::from_secs(settings.summary_idle_timeout_secs),
        timeout: Duration::from_secs(settings.summary_timeout_secs),
    }
}

#[tokio::test(start_paused = true)]
async fn streaming_summary_survives_former_three_hundred_second_deadline() {
    let start = tokio::time::Instant::now();
    let summary = summarizer(30, 11)
        .summarize(&SummaryInput {
            boundary: crate::compaction::cut::CutBoundary::User,
            goal: Some("goal"),
            compacted: &[],
        })
        .await
        .unwrap();
    assert_eq!(summary, "continuation summary");
    assert_eq!(start.elapsed(), Duration::from_secs(330));
}

#[tokio::test(start_paused = true)]
async fn silent_summary_is_cancelled_at_idle_deadline() {
    let result = summarizer(91, 1)
        .summarize(&SummaryInput {
            boundary: crate::compaction::cut::CutBoundary::User,
            goal: None,
            compacted: &[],
        })
        .await;
    assert!(matches!(
        result,
        Err(SummarizeError::IdleTimeout { seconds: 90 })
    ));
}

#[tokio::test(start_paused = true)]
async fn active_summary_still_has_overall_deadline() {
    let result = summarizer(30, 21)
        .summarize(&SummaryInput {
            boundary: crate::compaction::cut::CutBoundary::User,
            goal: None,
            compacted: &[],
        })
        .await;
    assert!(matches!(
        result,
        Err(SummarizeError::Deadline { seconds: 600 })
    ));
}

#[tokio::test(start_paused = true)]
async fn summary_exposes_reported_usage_for_run_budget_accounting() {
    let (summary, usage) = summarizer(1, 1)
        .summarize_with_usage(&SummaryInput {
            boundary: crate::compaction::cut::CutBoundary::User,
            goal: None,
            compacted: &[],
        })
        .await;
    assert_eq!(summary.unwrap(), "continuation summary");
    let usage = usage.unwrap();
    assert_eq!(usage.input_tokens, 1200);
    assert_eq!(usage.output_tokens, 40);
    assert_eq!(usage.cache_read_tokens, 1000);
}

/// Records what the summarizer actually sent and answers without reporting usage.
struct Capturing {
    sent: std::sync::Mutex<Vec<Message>>,
    usage_reported: bool,
}

#[async_trait]
impl AgentModel for Capturing {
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
        _: &AgentInvocationContext,
        _: Role,
        messages: &[Message],
        _: &[ToolSpec],
        _: &EventBus,
    ) -> Result<ChatResponse, RuntimeError> {
        *self.sent.lock().unwrap() = messages.to_vec();
        Ok(ChatResponse {
            usage_reported: self.usage_reported,
            message: Message {
                role: providers::Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "continuation summary".into(),
                }],
            },
            usage: Usage::default(),
            finish_reason: FinishReason::Stop,
        })
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "capturing".into()
    }
}

async fn summarize_with(usage_reported: bool, goal: &str) -> (Usage, Vec<Message>) {
    let model = Arc::new(Capturing {
        sent: std::sync::Mutex::new(Vec::new()),
        usage_reported,
    });
    let summarizer = ModelSummarizer {
        review_basis: None,
        model: model.clone(),
        ..summarizer(1, 0)
    };
    let history = [Message {
        role: providers::Role::User,
        content: vec![ContentBlock::Text {
            text: "history ".repeat(500),
        }],
    }];
    let (summary, usage) = summarizer
        .summarize_with_usage(&SummaryInput {
            boundary: crate::compaction::cut::CutBoundary::User,
            goal: Some(goal),
            compacted: &history,
        })
        .await;
    summary.unwrap();
    let sent = model.sent.lock().unwrap().clone();
    (usage.unwrap(), sent)
}

// Given: a summary model that reports no usage and a very long session goal
// When: the summary runs / Then: the budget is charged for the request as actually assembled
// (system prompt, converted history and the goal-bearing final prompt) plus the reply, not zero
#[tokio::test(start_paused = true)]
async fn unreported_summary_usage_is_estimated_from_the_assembled_request() {
    let goal = "long goal ".repeat(5_000);
    let (usage, sent) = summarize_with(false, &goal).await;
    let sent_tokens = super::super::estimator::estimate_tokens(&sent);
    assert!(
        sent_tokens > u64::try_from(goal.len()).unwrap() / 4,
        "the goal is in the request"
    );
    assert_eq!(usage.input_tokens, sent_tokens);
    assert!(usage.output_tokens > 0);
    assert_eq!(usage.cache_read_tokens, 0);
}

// Given: the same summary with a reported (measured) zero usage / When: it runs
// Then: the measurement is kept as is
#[tokio::test(start_paused = true)]
async fn reported_zero_summary_usage_is_not_replaced_by_an_estimate() {
    let (usage, _) = summarize_with(true, &"long goal ".repeat(5_000)).await;
    assert_eq!(usage, Usage::default());
}
