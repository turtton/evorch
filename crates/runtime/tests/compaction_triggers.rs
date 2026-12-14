#[path = "support/compaction_context.rs"]
mod compaction_context;
mod support;

// allow: SIZE_OK — issue #63 requires independent end-to-end trigger scenarios in this
// single integration-test target; splitting would violate the requested auditable test surface.

use std::collections::BTreeSet;
use std::sync::Arc;

use agents::Role;
use config::{CompactionConfig, SummarizerKind};
use event_bus::{AgentRunPhase, CompactionEvent, CompactionReason, EventBus, EventKind};
use providers::{ContentBlock, FinishReason, Message, Role as MessageRole, ToolResultContent};
use runtime::{AgentRuntime, RunConfig, RunId, RuntimeError, SystemPromptCatalog};
use sandbox::DirectSandbox;
use tokio::sync::Notify;
use tokio::time::{Duration, timeout};
use tools::ToolExecutor;

use support::{ScriptedModel, text_response, tool_responses};

const CHECKPOINT_PREFIX: &str = "[COMPACTION CHECKPOINT ";
const SYSTEM_TEXT: &str = "stable-system-prefix";

fn runtime_with(
    model: Arc<ScriptedModel>,
    settings: CompactionConfig,
) -> (AgentRuntime, Arc<EventBus>) {
    runtime_with_executor(model, settings, |_| {})
}

fn runtime_with_executor(
    model: Arc<ScriptedModel>,
    settings: CompactionConfig,
    configure: impl FnOnce(&mut ToolExecutor),
) -> (AgentRuntime, Arc<EventBus>) {
    let bus = Arc::new(EventBus::new(4096));
    let mut executor = ToolExecutor::with_standard_tools(
        Arc::clone(&bus),
        Arc::new(DirectSandbox::new_unchecked()),
    );
    configure(&mut executor);
    let executor = Arc::new(executor);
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
    let runtime = AgentRuntime::new(Arc::clone(&bus), executor, model)
        .with_system_prompts(Arc::new(catalog.build().expect("complete test catalog")))
        .with_compaction(settings);
    (runtime, bus)
}

fn settings(window: u64, keep_recent_tokens: u64, cooldown_turns: u32) -> CompactionConfig {
    CompactionConfig {
        context_window_tokens: window,
        keep_recent_tokens,
        cooldown_turns,
        max_summary_bytes: 128,
        summarizer: SummarizerKind::Structural,
        ..CompactionConfig::default()
    }
}

fn text_message(role: MessageRole, text: &str) -> Message {
    Message {
        role,
        content: vec![ContentBlock::Text {
            text: text.to_string(),
        }],
    }
}

fn request_texts(messages: &[Message]) -> Vec<&str> {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            ContentBlock::Compaction { .. } => {
                tracing::warn!("この処理では compaction block をスキップします");
                None
            }
            ContentBlock::Image { .. }
            | ContentBlock::Reasoning { .. }
            | ContentBlock::ResponsesReasoning { .. }
            | ContentBlock::Anthropic { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::ToolResult { .. } => None,
        })
        .collect()
}

fn checkpoint_ids(messages: &[Message]) -> Vec<&str> {
    request_texts(messages)
        .into_iter()
        .filter_map(|text| {
            text.strip_prefix(CHECKPOINT_PREFIX)
                .and_then(|tail| tail.split_once(']'))
                .map(|(id, _)| id)
        })
        .collect()
}

fn tool_result(messages: &[Message], call_id: &str) -> Option<(String, bool)> {
    messages.iter().find_map(|message| {
        message.content.iter().find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } if tool_call_id == call_id => content.first().map(|item| match item {
                ToolResultContent::Text { text } => (text.clone(), *is_error),
                ToolResultContent::Image { .. } | ToolResultContent::Video { .. } => {
                    panic!("unexpected image result")
                }
            }),
            ContentBlock::Compaction { .. } => {
                tracing::warn!("この処理では compaction block をスキップします");
                None
            }
            ContentBlock::Text { .. }
            | ContentBlock::Image { .. }
            | ContentBlock::Reasoning { .. }
            | ContentBlock::ResponsesReasoning { .. }
            | ContentBlock::Anthropic { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::ToolResult { .. } => None,
        })
    })
}

async fn wait_for_observed_calls(model: &ScriptedModel, expected: usize) {
    timeout(Duration::from_secs(5), async {
        loop {
            if model.observed().await.len() == expected {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("model call timeout");
}

async fn wait_for_phase(runtime: &AgentRuntime, run_id: RunId, phase: AgentRunPhase) {
    timeout(Duration::from_secs(5), async {
        loop {
            if runtime
                .inspect_agent(run_id)
                .expect("run remains inspectable")
                .phase
                == phase
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("phase transition timeout");
}

async fn finish_and_collect(
    runtime: &AgentRuntime,
    receiver: &mut event_bus::EventReceiver,
    run_id: RunId,
) -> Vec<CompactionEvent> {
    finish_and_collect_live(runtime, receiver, run_id).await.0
}

/// What a client of the bus sees of each compaction operation: `start:<id>` when one begins
/// (the `RunProgress` the live card is made from), and `done:<id>` / `aborted:<id>` when it
/// ends.
async fn finish_and_collect_live(
    runtime: &AgentRuntime,
    receiver: &mut event_bus::EventReceiver,
    run_id: RunId,
) -> (Vec<CompactionEvent>, Vec<String>) {
    assert_eq!(
        timeout(Duration::from_secs(30), runtime.wait(run_id)).await,
        Ok(Ok(AgentRunPhase::Done))
    );
    let mut compacted = Vec::new();
    let mut live = Vec::new();
    timeout(Duration::from_secs(5), async {
        loop {
            let event = receiver.recv().await.expect("event bus remains open");
            match event.kind {
                EventKind::Lifecycle(event_bus::LifecycleEvent::RunProgress {
                    activity: event_bus::RunActivity::Compaction,
                    compaction_operation_id: Some(operation),
                    ..
                }) => live.push(format!("start:{operation}")),
                EventKind::Compaction(CompactionEvent::Aborted { operation_id, .. }) => {
                    live.push(format!("aborted:{operation_id}"))
                }
                EventKind::Compaction(event @ CompactionEvent::Compacted { .. }) => {
                    if let CompactionEvent::Compacted { operation_id, .. } = &event {
                        live.push(format!("done:{operation_id}"));
                    }
                    compacted.push(event)
                }
                EventKind::Lifecycle(event_bus::LifecycleEvent::BackgroundTaskCompleted {
                    task_id,
                }) if task_id == run_id.to_string() => return,
                _ => {}
            }
        }
    })
    .await
    .expect("completion event timeout");
    (compacted, live)
}

/// Each started operation ends exactly once, and nothing ends that did not start.
fn assert_operations_pair_up(live: &[String]) {
    let starts: Vec<_> = live
        .iter()
        .filter_map(|e| e.strip_prefix("start:"))
        .collect();
    let ends: Vec<_> = live
        .iter()
        .filter_map(|e| {
            e.strip_prefix("done:")
                .or_else(|| e.strip_prefix("aborted:"))
        })
        .collect();
    assert_eq!(starts, ends, "{live:?}");
    let unique: BTreeSet<_> = starts.iter().collect();
    assert_eq!(
        unique.len(),
        starts.len(),
        "an operation starts once: {live:?}"
    );
}

#[tokio::test]
async fn automatic_fires_once_at_turn_boundary_and_provider_sees_compact_window() {
    let review_storage = support::ReviewStorage::new();
    // Given: the resumed boundary is exactly 75%, while the first request is below it.
    let request =
        compaction_context::probe(|model| runtime_with(model, settings(1_000_000, 1, 1))).await;
    // Keep exact percentage boundaries while allowing both instructions and schemas.
    let window = (request.tool_tokens + 400).div_ceil(100) * 200;
    let compaction_settings = settings(window, 1, 1);
    let system = request.system.clone();
    let old_request = "old-request-".repeat(8);
    let mut old_reply = String::new();
    let resume = "resume";
    let before_messages = |old_reply: &str| {
        vec![
            system.clone(),
            text_message(MessageRole::User, &old_request),
            text_message(MessageRole::Assistant, old_reply),
            text_message(MessageRole::User, resume),
        ]
    };
    while request.estimate(&before_messages(&old_reply)) < window * 3 / 4 {
        old_reply.push('x');
    }
    let boundary_tokens = request.estimate(&before_messages(&old_reply));
    assert_eq!(boundary_tokens * 4, window * 3);
    assert!(request.estimate(&before_messages(&old_reply)[..2]) * 4 < window * 3);
    let model = Arc::new(ScriptedModel::new([
        Ok(text_response(&old_reply, FinishReason::Stop)),
        Ok(text_response("done", FinishReason::Stop)),
    ]));
    let (runtime, bus) = runtime_with(Arc::clone(&model), compaction_settings);
    let mut receiver = bus.subscribe();
    let run_id = runtime.delegate_background(
        Role::Worker,
        old_request.clone(),
        RunConfig {
            interactive: true,
            ..RunConfig::default()
        },
    );
    wait_for_phase(&runtime, run_id, AgentRunPhase::Waiting).await;

    // When: the user resumes the run, opening the boundary at exactly 75%.
    review_storage.attach(&runtime);
    runtime
        .send_message(run_id, resume.to_string())
        .expect("waiting run resumes");
    let events = finish_and_collect(&runtime, &mut receiver, run_id).await;

    // Then: one automatic event precedes a compacted provider request with stable System prefix.
    assert_eq!(events.len(), 1);
    let CompactionEvent::Compacted {
        reason,
        threshold,
        context_window_tokens,
        estimated_tokens_before,
        estimated_tokens_after,
        compacted_range_start,
        compacted_range_end,
        checkpoint_id,
        ..
    } = &events[0]
    else {
        panic!("expected committed compaction");
    };
    assert_eq!(*reason, CompactionReason::Automatic);
    assert!((*threshold - 0.75).abs() < f64::EPSILON);
    assert_eq!(*context_window_tokens, window);
    assert_eq!(*estimated_tokens_before, boundary_tokens);
    assert!(
        boundary_tokens - request.tool_tokens < window * 3 / 4,
        "schemas are required to cross the threshold"
    );
    assert!(*estimated_tokens_after < *estimated_tokens_before);
    assert!(compacted_range_start < compacted_range_end);
    assert!(checkpoint_id.starts_with("ckpt-"));
    let observed = model.observed().await;
    assert_eq!(observed.len(), 2);
    assert_eq!(*estimated_tokens_after, request.estimate(&observed[1]));
    assert!(request_texts(&observed[0]).contains(&old_request.as_str()));
    assert!(checkpoint_ids(&observed[0]).is_empty());
    assert_eq!(checkpoint_ids(&observed[1]), vec![checkpoint_id.as_str()]);
    assert!(request_texts(&observed[1]).contains(&old_request.as_str()));
    assert!(!request_texts(&observed[1]).contains(&old_reply.as_str()));
    assert!(request_texts(&observed[1]).contains(&resume));
    for request in &observed {
        assert_eq!(request[0], observed[0][0]);
    }
}

#[tokio::test]
async fn below_threshold_never_fires() {
    let review_storage = support::ReviewStorage::new();
    // Given: the complete resumed request is exactly 74% of its configured window.
    let request =
        compaction_context::probe(|model| runtime_with(model, settings(1_000_000, 1, 1))).await;
    // Keep exact percentage boundaries while allowing both instructions and schemas.
    let window = (request.tool_tokens + 400).div_ceil(100) * 200;
    let compaction_settings = settings(window, 1, 1);
    let system = request.system.clone();
    let old_request = "below-request-".repeat(4);
    let mut old_reply = String::new();
    let resume = "below-resume";
    let raw_resumed = |old_reply: &str| {
        vec![
            system.clone(),
            text_message(MessageRole::User, &old_request),
            text_message(MessageRole::Assistant, old_reply),
            text_message(MessageRole::User, resume),
        ]
    };
    while request.estimate(&raw_resumed(&old_reply)) < window * 74 / 100 {
        old_reply.push('x');
    }
    let raw_resumed = raw_resumed(&old_reply);
    let raw_tokens = request.estimate(&raw_resumed);
    assert_eq!(raw_tokens * 100, window * 74);
    let model = Arc::new(ScriptedModel::new([
        Ok(text_response(&old_reply, FinishReason::Stop)),
        Ok(text_response("done", FinishReason::Stop)),
    ]));
    let (runtime, bus) = runtime_with(Arc::clone(&model), compaction_settings);
    let mut receiver = bus.subscribe();
    let run_id = runtime.delegate_background(
        Role::Worker,
        old_request,
        RunConfig {
            interactive: true,
            ..RunConfig::default()
        },
    );
    wait_for_phase(&runtime, run_id, AgentRunPhase::Waiting).await;

    // When: the run resumes below the inclusive automatic threshold.
    review_storage.attach(&runtime);
    runtime
        .send_message(run_id, resume.to_string())
        .expect("waiting run resumes");
    let (events, live) = finish_and_collect_live(&runtime, &mut receiver, run_id).await;

    // Then: no compaction occurs and the provider receives the exact raw history.
    assert!(events.is_empty());
    assert!(
        live.is_empty(),
        "a rejected check shows no operation: {live:?}"
    );
    let observed = model.observed().await;
    assert_eq!(observed.len(), 2);
    assert_eq!(observed[1], raw_resumed);
    assert!(
        observed
            .iter()
            .all(|request| checkpoint_ids(request).is_empty())
    );
}

#[tokio::test]
async fn manual_compact_on_waiting_run_runs_at_resume_boundary() {
    let review_storage = support::ReviewStorage::new();
    // Given: an interactive Waiting run with compactable history.
    let old_request = "manual-request-".repeat(12);
    let old_reply = "manual-reply-".repeat(12);
    let model = Arc::new(ScriptedModel::new([
        Ok(text_response(&old_reply, FinishReason::Stop)),
        Ok(text_response("done", FinishReason::Stop)),
    ]));
    let (runtime, bus) = runtime_with(Arc::clone(&model), settings(1_000_000, 1, 1));
    let mut receiver = bus.subscribe();
    let run_id = runtime.delegate_background(
        Role::Worker,
        old_request.clone(),
        RunConfig {
            interactive: true,
            ..RunConfig::default()
        },
    );
    wait_for_phase(&runtime, run_id, AgentRunPhase::Waiting).await;

    // When: manual compaction is requested before the Waiting run resumes.
    assert_eq!(runtime.compact(run_id), Ok(()));
    assert_eq!(
        runtime.compact(RunId::new(999_999)),
        Err(RuntimeError::UnknownRun {
            run_id: "run-999999".to_string()
        })
    );
    review_storage.attach(&runtime);
    runtime
        .send_message(run_id, "manual-resume".to_string())
        .expect("waiting run resumes");
    let events = finish_and_collect(&runtime, &mut receiver, run_id).await;

    // Then: the first post-resume completion sees the manual checkpoint and protected goal,
    // while the compacted assistant reply is absent.
    assert_eq!(events.len(), 1);
    assert!(matches!(
        events[0],
        CompactionEvent::Compacted {
            reason: CompactionReason::Manual,
            ..
        }
    ));
    let observed = model.observed().await;
    assert_eq!(observed.len(), 2);
    assert_eq!(checkpoint_ids(&observed[1]).len(), 1);
    assert!(request_texts(&observed[1]).contains(&old_request.as_str()));
    assert!(!request_texts(&observed[1]).contains(&old_reply.as_str()));
}

#[tokio::test]
async fn still_above_threshold_reports_once_and_never_loops() {
    let review_storage = support::ReviewStorage::new();
    let request =
        compaction_context::probe(|model| runtime_with(model, settings(1_000_000, 1, 1))).await;
    // Given: a window including tool schemas and a mid-session User boundary whose first
    // checkpoint and retained tail remain above the threshold, below the hard window.
    let huge_prompt = "huge-prompt-".repeat(40);
    let huge_turn = "huge-turn-".repeat(40);
    let model = Arc::new(ScriptedModel::new([
        Ok(text_response(&huge_turn, FinishReason::Stop)),
        Ok(text_response("turn-two", FinishReason::ToolUse)),
        Ok(text_response("turn-three", FinishReason::ToolUse)),
        Ok(text_response("turn-four", FinishReason::ToolUse)),
        Ok(text_response("done", FinishReason::Stop)),
    ]));
    let mut config = settings(request.tool_tokens + 1_000, 1, 10);
    config.threshold = 0.2;
    let (runtime, bus) = runtime_with(Arc::clone(&model), config);
    let mut receiver = bus.subscribe();

    // When: the waiting run resumes at that legal User boundary and crosses three later
    // provider boundaries.
    let run_id = runtime.delegate_background(
        Role::Worker,
        huge_prompt,
        RunConfig {
            interactive: true,
            ..RunConfig::default()
        },
    );
    wait_for_phase(&runtime, run_id, AgentRunPhase::Waiting).await;
    review_storage.attach(&runtime);
    runtime
        .send_message(run_id, "continue-large-session".to_string())
        .expect("waiting run resumes at a legal User boundary");
    let events = finish_and_collect(&runtime, &mut receiver, run_id).await;

    // Then: the still-above diagnostic is emitted once and one checkpoint persists without stacking.
    assert_eq!(events.len(), 1);
    let CompactionEvent::Compacted {
        estimated_tokens_after,
        context_window_tokens,
        threshold,
        checkpoint_id,
        ..
    } = &events[0]
    else {
        panic!("expected committed compaction");
    };
    assert!(*estimated_tokens_after as f64 / *context_window_tokens as f64 >= *threshold);
    assert!(*estimated_tokens_after < *context_window_tokens);
    let observed = model.observed().await;
    assert_eq!(observed.len(), 5);
    let ids: BTreeSet<&str> = observed
        .iter()
        .flat_map(|request| checkpoint_ids(request))
        .collect();
    assert_eq!(ids, BTreeSet::from([checkpoint_id.as_str()]));
    assert!(
        observed
            .iter()
            .all(|request| checkpoint_ids(request).len() <= 1)
    );
    assert_eq!(checkpoint_ids(&observed[0]).len(), 0);
    assert!(
        observed[1..]
            .iter()
            .all(|request| checkpoint_ids(request).len() == 1)
    );
}

#[tokio::test]
async fn duplicate_manual_requests_within_cooldown_boundary_coalesce() {
    let review_storage = support::ReviewStorage::new();
    // Given: a compactable run paused in Waiting.
    let model = Arc::new(ScriptedModel::new([
        Ok(text_response(
            &"coalesce-reply-".repeat(12),
            FinishReason::Stop,
        )),
        Ok(text_response("done", FinishReason::Stop)),
    ]));
    let (runtime, bus) = runtime_with(Arc::clone(&model), settings(1_000_000, 1, 10));
    let mut receiver = bus.subscribe();
    let run_id = runtime.delegate_background(
        Role::Worker,
        "coalesce-request-".repeat(12),
        RunConfig {
            interactive: true,
            ..RunConfig::default()
        },
    );
    wait_for_phase(&runtime, run_id, AgentRunPhase::Waiting).await;

    // When: duplicate manual generations arrive before the same resume boundary.
    assert_eq!(runtime.compact(run_id), Ok(()));
    assert_eq!(runtime.compact(run_id), Ok(()));
    review_storage.attach(&runtime);
    runtime
        .send_message(run_id, "coalesce-resume".to_string())
        .expect("waiting run resumes");
    let (events, live) = finish_and_collect_live(&runtime, &mut receiver, run_id).await;

    // Then: the boundary handles the latest generation once as a manual compaction.
    assert_eq!(events.len(), 1);
    assert_eq!(live.len(), 2, "{live:?}");
    assert!(live[0].starts_with("start:") && live[1].starts_with("done:"));
    assert_operations_pair_up(&live);
    assert!(matches!(
        events[0],
        CompactionEvent::Compacted {
            reason: CompactionReason::Manual,
            ..
        }
    ));
    let observed = model.observed().await;
    assert_eq!(checkpoint_ids(&observed[1]).len(), 1);
}

#[tokio::test]
async fn agent_double_compact_in_one_response_is_rejected_at_same_boundary() {
    let review_storage = support::ReviewStorage::new();
    // Given: one assistant response containing two compact calls and compactable history.
    let model = Arc::new(ScriptedModel::new([
        Ok(text_response(
            &"agent-old-answer ".repeat(40),
            FinishReason::Stop,
        )),
        Ok(tool_responses([
            ("compact-1", "compact", serde_json::json!({})),
            ("compact-2", "compact", serde_json::json!({})),
        ])),
        Ok(text_response("done", FinishReason::Stop)),
    ]));
    let (runtime, bus) = runtime_with(Arc::clone(&model), settings(1_000_000, 1, 100));
    let mut receiver = bus.subscribe();

    // When: both meta operations are dispatched sequentially in the same turn boundary.
    let run_id = runtime.delegate_background(
        Role::Orchestrator,
        "agent-double-compact ".repeat(40),
        RunConfig {
            interactive: true,
            ..RunConfig::default()
        },
    );
    wait_for_phase(&runtime, run_id, AgentRunPhase::Waiting).await;
    review_storage.attach(&runtime);
    runtime
        .send_message(run_id, "agent-resume".to_string())
        .expect("waiting run resumes");
    let events = finish_and_collect(&runtime, &mut receiver, run_id).await;

    // Then: only the first call compacts and the second receives an explicit boundary error.
    assert_eq!(events.len(), 1);
    assert!(matches!(
        events[0],
        CompactionEvent::Compacted {
            reason: CompactionReason::Agent,
            ..
        }
    ));
    let observed = model.observed().await;
    let final_turn = observed.last().expect("final provider request");
    let (_, first_is_error) = tool_result(final_turn, "compact-1").expect("first compact result");
    assert!(!first_is_error);
    assert_eq!(
        tool_result(final_turn, "compact-2"),
        Some((
            "compaction already completed at the current turn boundary".to_string(),
            true,
        ))
    );
}

#[tokio::test]
async fn failed_agent_compaction_consumes_attempt_and_boundary() {
    let review_storage = support::ReviewStorage::new();
    // Given: two compact calls share one response, and the first summary attempt fails:
    // the summary model errors and the structural fallback is truncated to nothing.
    let model = Arc::new(ScriptedModel::new([Err(RuntimeError::Model {
        reason: "summary unavailable".to_string(),
    })]));
    model
        .add_keyed(
            "agent-failed-double",
            [
                Ok(text_response(
                    &"agent-old-answer ".repeat(40),
                    FinishReason::Stop,
                )),
                Ok(tool_responses([
                    ("failed-compact-1", "compact", serde_json::json!({})),
                    ("failed-compact-2", "compact", serde_json::json!({})),
                ])),
                Ok(text_response("done", FinishReason::Stop)),
            ],
        )
        .await;
    let mut compaction_settings = settings(1_000_000, 1, 100);
    compaction_settings.summarizer = SummarizerKind::Model;
    compaction_settings.max_compactions_per_run = 1;
    compaction_settings.max_summary_bytes = 0;
    let (runtime, bus) = runtime_with(Arc::clone(&model), compaction_settings);
    let mut receiver = bus.subscribe();
    let mut diagnostics = bus.subscribe();
    let run_id = runtime.delegate_background(
        Role::Orchestrator,
        "agent-failed-double".to_string(),
        RunConfig {
            interactive: true,
            ..RunConfig::default()
        },
    );
    wait_for_phase(&runtime, run_id, AgentRunPhase::Waiting).await;

    // When: both agent compact operations execute sequentially at the same boundary.
    review_storage.attach(&runtime);
    runtime
        .send_message(run_id, "agent-resume".to_string())
        .expect("waiting run resumes");
    let (events, live) = finish_and_collect_live(&runtime, &mut receiver, run_id).await;

    // Then: no successful event escapes, and the second call is rejected at the already-attempted boundary.
    assert!(events.is_empty());
    // The attempt that did work is one started and aborted operation; the guard rejection of
    // the second call did none, so it shows nothing.
    assert_eq!(live.len(), 2, "{live:?}");
    assert!(live[0].starts_with("start:") && live[1].starts_with("aborted:"));
    assert_operations_pair_up(&live);
    let observed = model.observed().await;
    let final_turn = observed.last().expect("final provider request");
    assert_eq!(
        tool_result(final_turn, "failed-compact-1"),
        Some((
            "compaction summary failed: summary became empty after max_summary_bytes enforcement"
                .to_string(),
            true,
        ))
    );
    assert_eq!(
        tool_result(final_turn, "failed-compact-2"),
        Some((
            "compaction already completed at the current turn boundary".to_string(),
            true,
        ))
    );
    // The model failure and the attempted compaction are diagnosed; the guard rejection is
    // routine.
    let mut failures = Vec::new();
    while let Ok(Ok(event)) = timeout(Duration::from_millis(100), diagnostics.recv()).await {
        if let EventKind::Diagnostic(diagnostic) = event.kind
            && diagnostic.code == "CompactionFailed"
        {
            failures.push(diagnostic);
        }
    }
    assert_eq!(failures.len(), 2);
    for failure in &failures {
        assert_eq!(failure.run_id.as_deref(), Some(run_id.to_string().as_str()));
        assert!(
            failure.detail.contains("\nreason=Agent summarizer=Model"),
            "{}",
            failure.detail
        );
    }
    assert!(
        failures[0].detail.starts_with(
            "summary model failed; using the structural summary: summary model failed:"
        ),
        "{}",
        failures[0].detail
    );
    assert!(
        failures[1]
            .detail
            .starts_with("compaction summary failed: summary became empty"),
        "{}",
        failures[1].detail
    );
}

#[tokio::test]
async fn manual_compact_at_next_boundary_is_rejected_during_cooldown() {
    let review_storage = support::ReviewStorage::new();
    // Given: a run whose provider calls are held so manual generations can target boundaries.
    let gate = Arc::new(Notify::new());
    let model = Arc::new(ScriptedModel::gated(
        [
            Ok(text_response("old-answer", FinishReason::Stop)),
            Ok(text_response("turn-two", FinishReason::ToolUse)),
            Ok(text_response("done", FinishReason::Stop)),
        ],
        Arc::clone(&gate),
    ));
    let (runtime, bus) = runtime_with(Arc::clone(&model), settings(1_000_000, 1, 5));
    let mut receiver = bus.subscribe();
    let run_id = runtime.delegate_background(
        Role::Worker,
        "manual-cooldown ".repeat(40),
        RunConfig {
            interactive: true,
            ..RunConfig::default()
        },
    );
    wait_for_observed_calls(&model, 1).await;
    gate.notify_one();
    wait_for_phase(&runtime, run_id, AgentRunPhase::Waiting).await;
    runtime
        .compact(run_id)
        .expect("first manual request accepted");
    review_storage.attach(&runtime);
    runtime
        .send_message(run_id, "first-resume".to_string())
        .expect("waiting run resumes");
    wait_for_observed_calls(&model, 2).await;

    // When: another manual generation is requested for the immediately following boundary.
    runtime
        .compact(run_id)
        .expect("second manual request accepted");
    gate.notify_one();
    wait_for_observed_calls(&model, 3).await;
    gate.notify_one();
    let (events, live) = finish_and_collect_live(&runtime, &mut receiver, run_id).await;

    // Then: the generation is consumed without creating a second checkpoint event.
    assert_eq!(events.len(), 1);
    // The rejected request did no work, so no operation started for it: the one operation
    // is the first manual compaction, started once and done once.
    assert_eq!(live.len(), 2, "{live:?}");
    assert_operations_pair_up(&live);
    assert!(matches!(
        events[0],
        CompactionEvent::Compacted {
            reason: CompactionReason::Manual,
            ..
        }
    ));
}

#[tokio::test]
async fn manual_compact_reaches_cut_selection_after_cooldown_expires() {
    let review_storage = support::ReviewStorage::new();
    // Given: a first manual compaction at turn 2 and enough held turns to reach turn 8.
    let gate = Arc::new(Notify::new());
    let model = Arc::new(ScriptedModel::gated(
        [
            Ok(text_response("old-answer", FinishReason::Stop)),
            Ok(text_response("turn-two", FinishReason::ToolUse)),
            Ok(text_response("turn-three", FinishReason::ToolUse)),
            Ok(text_response("turn-four", FinishReason::ToolUse)),
            Ok(text_response("turn-five", FinishReason::ToolUse)),
            Ok(text_response("turn-six", FinishReason::ToolUse)),
            Ok(text_response("turn-seven", FinishReason::ToolUse)),
            Ok(text_response("done", FinishReason::Stop)),
        ],
        Arc::clone(&gate),
    ));
    let (runtime, bus) = runtime_with(Arc::clone(&model), settings(1_000_000, 1, 5));
    let mut receiver = bus.subscribe();
    let run_id = runtime.delegate_background(
        Role::Worker,
        "manual-expiry ".repeat(40),
        RunConfig {
            interactive: true,
            ..RunConfig::default()
        },
    );
    model.wait_for_request(0).await;
    gate.notify_one();
    single_turn_overflow::through(&mut receiver, run_id, |phase| {
        phase == AgentRunPhase::Waiting
    })
    .await;
    runtime
        .compact(run_id)
        .expect("first manual request accepted");
    review_storage.attach(&runtime);
    runtime
        .send_message(run_id, "first-resume".to_string())
        .expect("waiting run resumes");
    for expected in 2..=6 {
        model.wait_for_request(expected - 1).await;
        gate.notify_one();
    }
    model.wait_for_request(6).await;

    // When: a new manual generation is requested six turns after the first compaction.
    runtime
        .compact(run_id)
        .expect("later manual request accepted");
    gate.notify_one();
    let last_request = model.wait_for_request(7).await;
    gate.notify_one();
    assert_eq!(runtime.wait(run_id).await, Ok(AgentRunPhase::Done));
    let events =
        single_turn_overflow::through(&mut receiver, run_id, |phase| phase == AgentRunPhase::Done)
            .await;

    // The second attempt was not blocked by cooldown; the history has no newer cut.
    assert!(events.iter().any(|event| matches!(
        &event.kind,
        EventKind::Diagnostic(d)
            if d.code == event_bus::event::diagnostic_codes::COMPACTION_NOTHING_TO_COMPACT
                && d.detail.contains("reason=Manual")
    )));
    let commits = single_turn_overflow::compacted(&events);
    let [
        CompactionEvent::Compacted {
            reason: CompactionReason::Manual,
            checkpoint_id,
            ..
        },
    ] = commits.as_slice()
    else {
        panic!("only the first manual attempt can commit: {commits:?}");
    };
    assert_eq!(checkpoint_ids(&last_request), [checkpoint_id.as_str()]);
}

#[tokio::test]
async fn context_limit_retries_compaction_during_cooldown_before_stopping() {
    let review_storage = support::ReviewStorage::new();
    let probe =
        compaction_context::probe(|model| runtime_with(model, settings(1_000_000, 1, 1))).await;
    let initial = [
        probe.system.clone(),
        text_message(MessageRole::User, "goal"),
    ];
    let window = probe.estimate(&initial) + 600;
    let old_reply = "old-".repeat(1500);
    let new_reply = "new-".repeat(1500);
    let model = Arc::new(ScriptedModel::new([
        Ok(text_response(&old_reply, FinishReason::Stop)),
        Ok(text_response(&new_reply, FinishReason::ToolUse)),
    ]));
    let mut config = settings(window, 1, 10);
    config.threshold = 1.0;
    let (runtime, bus) = runtime_with(Arc::clone(&model), config);
    let mut receiver = bus.subscribe();
    let run = runtime.delegate_background(
        Role::Worker,
        "goal".into(),
        RunConfig {
            interactive: true,
            ..RunConfig::default()
        },
    );
    wait_for_phase(&runtime, run, AgentRunPhase::Waiting).await;
    runtime
        .compact(run)
        .expect("first manual compaction requested");
    review_storage.attach(&runtime);
    runtime.send_message(run, "continue".into()).unwrap();

    // The new reply crosses the hard limit before the next provider call.
    // A cooldown must not prevent a last compaction attempt. This fixture
    // cannot shrink its protected tail, so it must stop with the window error.
    assert_eq!(runtime.wait(run).await, Ok(AgentRunPhase::Error));
    let mut compacted = Vec::new();
    let mut nothing_to_compact = false;
    let failure_reason = loop {
        let event = receiver.recv().await.expect("event bus remains open");
        match event.kind {
            EventKind::Compaction(event @ CompactionEvent::Compacted { .. }) => {
                compacted.push(event)
            }
            EventKind::Diagnostic(d)
                if d.code == event_bus::event::diagnostic_codes::COMPACTION_NOTHING_TO_COMPACT
                    && d.detail.contains("reason=Automatic") =>
            {
                nothing_to_compact = true;
            }
            EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                run_id,
                to: AgentRunPhase::Error,
                reason,
                ..
            }) if run_id == run.to_string() => break reason,
            _ => {}
        }
    };
    assert!(
        failure_reason
            .unwrap_or_default()
            .contains("ContextWindowExhausted")
    );
    assert_eq!(compacted.len(), 1, "the only boundary cannot advance");
    assert!(
        nothing_to_compact,
        "the hard-limit attempt bypassed cooldown"
    );
    assert!(matches!(
        compacted[0],
        CompactionEvent::Compacted {
            reason: CompactionReason::Manual,
            ..
        }
    ));
    assert_eq!(model.observed().await.len(), 2);
}

// Issue #1203: a goal turn made of a long tool loop and an oversized final answer has no
// completed earlier turn to cut at, until the next instruction arrives.
mod single_turn_overflow {
    use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, EventReceiver, LifecycleEvent};
    use providers::{ChatResponse, Usage};
    use serde_json::json;
    use tools::{Permissions, Tool, ToolError, ToolResult};

    use super::*;

    const FIXTURE_BODY: &str = "fixture-secret-body";
    const FOLLOW_UP: &str = "follow-up-instruction";
    const NOTHING_TO_COMPACT: &str = "CompactionNothingToCompact";
    const PREFLIGHT_EXHAUSTED: &str = "ContextPreflightExhausted";

    struct FixtureRead {
        repeats: usize,
    }

    #[async_trait::async_trait]
    impl Tool for FixtureRead {
        fn name(&self) -> &str {
            "read"
        }
        fn schema(&self) -> serde_json::Value {
            json!({"type": "object", "properties": {"index": {"type": "integer"}}})
        }
        fn permissions(&self) -> Permissions {
            Permissions::read_only()
        }
        async fn execute(&self, _input: serde_json::Value) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::success(
                format!("{FIXTURE_BODY} ").repeat(self.repeats),
            ))
        }
    }

    fn runtime_reading(
        model: Arc<ScriptedModel>,
        settings: CompactionConfig,
        repeats: usize,
    ) -> (AgentRuntime, Arc<EventBus>) {
        runtime_with_executor(model, settings, |executor| {
            executor
                .register(Arc::new(FixtureRead { repeats }))
                .expect("fixture read registers");
        })
    }

    fn loop_messages(pairs: usize, repeats: usize) -> Vec<Message> {
        (0..pairs)
            .flat_map(|index| {
                let id = format!("call-{index}");
                [
                    Message {
                        role: MessageRole::Assistant,
                        content: vec![ContentBlock::ToolUse {
                            id: id.clone(),
                            name: "read".into(),
                            input: json!({"index": index}),
                        }],
                    },
                    Message {
                        role: MessageRole::User,
                        content: vec![ContentBlock::ToolResult {
                            tool_call_id: id,
                            content: vec![ToolResultContent::Text {
                                text: format!("{FIXTURE_BODY} ").repeat(repeats),
                            }],
                            is_error: false,
                        }],
                    },
                ]
            })
            .collect()
    }

    fn read_call(index: usize) -> ChatResponse {
        support::tool_response(&format!("call-{index}"), "read", json!({"index": index}))
    }

    fn with_usage(mut response: ChatResponse, input: u64, output: u64) -> ChatResponse {
        response.usage = Usage {
            input_tokens: input,
            output_tokens: output,
            ..Usage::default()
        };
        response
    }

    async fn estimate_with<T>(
        repeats: usize,
        settings: &CompactionConfig,
        history: impl FnOnce(&compaction_context::RequestContext) -> T,
    ) -> T {
        let probe =
            compaction_context::probe(|model| runtime_reading(model, settings.clone(), repeats))
                .await;
        history(&probe)
    }

    /// Events up to and including the first phase change of `run` that `stop` accepts.
    pub(super) async fn through(
        receiver: &mut EventReceiver,
        run: RunId,
        stop: fn(AgentRunPhase) -> bool,
    ) -> Vec<Event> {
        let mut events = Vec::new();
        loop {
            let event = receiver.recv().await.expect("event bus remains open");
            let reached = matches!(
                &event.kind,
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. })
                    if run_id == &run.to_string() && stop(*to)
            );
            events.push(event);
            if reached {
                return events;
            }
        }
    }

    fn is_waiting(phase: AgentRunPhase) -> bool {
        phase == AgentRunPhase::Waiting
    }

    fn is_terminal(phase: AgentRunPhase) -> bool {
        matches!(
            phase,
            AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
        )
    }

    fn terminal(events: &[Event]) -> (AgentRunPhase, Option<String>) {
        events
            .iter()
            .rev()
            .find_map(|event| match &event.kind {
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    to, reason, ..
                }) if is_terminal(*to) => Some((*to, reason.clone())),
                _ => None,
            })
            .expect("the run reached a terminal phase")
    }

    pub(super) fn compacted(events: &[Event]) -> Vec<&CompactionEvent> {
        events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Compaction(event @ CompactionEvent::Compacted { .. }) => Some(event),
                _ => None,
            })
            .collect()
    }

    fn diagnostics<'a>(events: &'a [Event], code: &str) -> Vec<&'a DiagnosticEvent> {
        events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Diagnostic(diagnostic) if diagnostic.code == code => Some(diagnostic),
                _ => None,
            })
            .collect()
    }

    async fn goal_then_follow_up(
        runtime: &AgentRuntime,
        receiver: &mut EventReceiver,
        follow_up: &str,
    ) -> (RunId, Vec<Event>) {
        let review_storage = support::ReviewStorage::new();
        review_storage.attach(runtime);
        let run = runtime.delegate_background(
            Role::Worker,
            "goal".into(),
            RunConfig {
                interactive: true,
                ..RunConfig::default()
            },
        );
        let mut events = through(receiver, run, |phase| {
            is_waiting(phase) || is_terminal(phase)
        })
        .await;
        assert_eq!(terminal_or_waiting(&events), AgentRunPhase::Waiting);
        runtime
            .send_message(run, follow_up.into())
            .expect("waiting run resumes");
        events.extend(through(receiver, run, is_terminal).await);
        (run, events)
    }

    fn terminal_or_waiting(events: &[Event]) -> AgentRunPhase {
        events
            .iter()
            .rev()
            .find_map(|event| match &event.kind {
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { to, .. }) => Some(*to),
                _ => None,
            })
            .expect("a phase change was observed")
    }

    struct Store {
        _directory: tempfile::TempDir,
        config: storage::StorageConfig,
        writer: recorder::storage_bridge::OwnedStorageBridge,
    }

    impl Store {
        fn attach(bus: &Arc<EventBus>) -> Self {
            let directory = tempfile::tempdir().expect("temporary directory");
            let config = storage::StorageConfig {
                db_path: directory.path().join("runs.db"),
                ..Default::default()
            };
            let storage = storage::Storage::open(config.clone()).expect("storage opens");
            let writer = recorder::storage_bridge::OwnedStorageBridge::spawn(
                Arc::clone(bus),
                storage,
                |handle| recorder::storage_bridge::StorageBridge::new(handle, "compaction"),
                Duration::from_secs(1),
            )
            .expect("storage bridge starts");
            Self {
                _directory: directory,
                config,
                writer,
            }
        }

        /// What `evorch inspect events --run` shows: the persisted diagnostics of a run.
        fn diagnostics(&mut self, run: RunId) -> Vec<DiagnosticEvent> {
            self.writer.flush().expect("storage bridge flushes");
            let database = storage::Database::open(&self.config).expect("store opens");
            let (inspected, truncated) = database
                .inspect_events(storage::inspect::EventScope::Run(&run.to_string()), 10_000)
                .expect("events are inspectable");
            assert!(!truncated);
            let stored: Vec<_> = database
                .events_all_ordered()
                .expect("events are readable")
                .into_iter()
                .filter_map(|row| match row.event.kind {
                    EventKind::Diagnostic(diagnostic)
                        if diagnostic.run_id.as_deref() == Some(run.to_string().as_str()) =>
                    {
                        Some(diagnostic)
                    }
                    _ => None,
                })
                .collect();
            let inspected_diagnostics = inspected
                .iter()
                .filter(|event| event.kind == "Diagnostic")
                .count();
            assert_eq!(inspected_diagnostics, stored.len());
            stored
        }
    }

    // Given: a goal, a tool loop, an answer larger than the keep target, then a follow-up,
    // and a provider that reports no usage / When: the resumed request would exceed the
    // window / Then: the turn is summarized up to the follow-up, which is sent as is
    #[tokio::test]
    async fn follow_up_after_oversized_answer_compacts_and_finishes() {
        let final_answer = "answer-line ".repeat(500);
        let mut config = settings(1_000_000, 50, 1);
        config.threshold = 1.0;
        let before_answer = estimate_with(100, &config, |probe| {
            let mut history = vec![
                probe.system.clone(),
                text_message(MessageRole::User, "goal"),
            ];
            history.extend(loop_messages(2, 100));
            probe.estimate(&history)
        })
        .await;
        config.context_window_tokens = before_answer + 700;
        let model = Arc::new(ScriptedModel::new([
            Ok(read_call(0)),
            Ok(read_call(1)),
            Ok(text_response(&final_answer, FinishReason::Stop)),
            Ok(text_response("resumed-and-done", FinishReason::Stop)),
        ]));
        let (runtime, bus) = runtime_reading(Arc::clone(&model), config, 100);
        let mut receiver = bus.subscribe();

        let (_, events) = goal_then_follow_up(&runtime, &mut receiver, FOLLOW_UP).await;

        assert_eq!(terminal(&events).0, AgentRunPhase::Done);
        let compacted = compacted(&events);
        assert_eq!(compacted.len(), 1);
        let CompactionEvent::Compacted {
            reason,
            compacted_range_start,
            compacted_range_end,
            checkpoint_id,
            ..
        } = compacted[0]
        else {
            unreachable!("filtered to Compacted");
        };
        assert_eq!(*reason, CompactionReason::Automatic);
        // system, goal | use, result, use, result, answer | follow-up
        assert_eq!((*compacted_range_start, *compacted_range_end), (2, 7));
        let observed = model.observed().await;
        assert_eq!(observed.len(), 4);
        let resumed = request_texts(&observed[3]);
        assert!(resumed.contains(&"goal"));
        assert!(resumed.contains(&FOLLOW_UP));
        assert!(!resumed.contains(&final_answer.as_str()));
        assert_eq!(checkpoint_ids(&observed[3]), vec![checkpoint_id.as_str()]);
    }

    // Given: the same shape, but the provider reports a small positive usage whose
    // measurement plus the follow-up fits the window while the byte estimate does not
    // When: the run resumes / Then: nothing is compacted and the request only appends
    #[tokio::test]
    async fn fresh_measured_usage_replaces_the_oversized_byte_estimate() {
        let final_answer = "answer-line ".repeat(500);
        let mut config = settings(1_000_000, 50, 1);
        config.threshold = 1.0;
        let before_answer = estimate_with(100, &config, |probe| {
            let mut history = vec![
                probe.system.clone(),
                text_message(MessageRole::User, "goal"),
            ];
            history.extend(loop_messages(2, 100));
            probe.estimate(&history)
        })
        .await;
        let window = before_answer + 700;
        config.context_window_tokens = window;
        let model = Arc::new(ScriptedModel::new([
            Ok(with_usage(read_call(0), 100, 10)),
            Ok(with_usage(read_call(1), 200, 10)),
            Ok(with_usage(
                text_response(&final_answer, FinishReason::Stop),
                window - 600,
                100,
            )),
            Ok(with_usage(
                text_response("resumed-and-done", FinishReason::Stop),
                window - 500,
                10,
            )),
        ]));
        let (runtime, bus) = runtime_reading(Arc::clone(&model), config, 100);
        let mut receiver = bus.subscribe();

        let (_, events) = goal_then_follow_up(&runtime, &mut receiver, FOLLOW_UP).await;

        assert_eq!(terminal(&events), (AgentRunPhase::Done, None));
        assert!(compacted(&events).is_empty());
        let observed = model.observed().await;
        assert_eq!(observed.len(), 4);
        let (previous, resumed) = (&observed[2], &observed[3]);
        assert_eq!(&resumed[..previous.len()], previous.as_slice());
        assert_eq!(
            request_texts(std::slice::from_ref(&resumed[previous.len()])),
            vec![final_answer.as_str()]
        );
        assert_eq!(resumed[previous.len()].role, MessageRole::Assistant);
        assert!(request_texts(&resumed[previous.len() + 1..]).contains(&FOLLOW_UP));
    }

    // Given: a single turn that grows past the window with no earlier completed turn
    // When: the next request is prepared / Then: no oversized request is sent, the
    // nothing-to-compact warning is reported once, and the stored run explains the stop
    #[tokio::test]
    async fn no_safe_cut_stops_without_sending_and_is_explained_in_the_store() {
        let mut config = settings(1_000_000, 50, 1);
        config.threshold = 1.0;
        let base = estimate_with(400, &config, |probe| {
            probe.estimate(&[
                probe.system.clone(),
                text_message(MessageRole::User, "goal"),
            ])
        })
        .await;
        config.context_window_tokens = base + 500;
        let model = Arc::new(ScriptedModel::new([
            Ok(read_call(0)),
            Ok(text_response("never-requested", FinishReason::Stop)),
        ]));
        let (runtime, bus) = runtime_reading(Arc::clone(&model), config, 400);
        let mut store = Store::attach(&bus);
        let mut receiver = bus.subscribe();
        let run = runtime.delegate_background(Role::Worker, "goal".into(), RunConfig::default());

        let events = through(&mut receiver, run, is_terminal).await;

        let (phase, reason) = terminal(&events);
        assert_eq!(phase, AgentRunPhase::Error);
        let reason = reason.expect("terminal reason");
        assert!(reason.starts_with("ContextWindowExhausted:"), "{reason}");
        assert!(
            reason.contains(
                "compaction did not run or commit: compaction has no safe message range to replace"
            ),
            "{reason}"
        );
        assert!(!reason.contains("committed but"), "{reason}");
        assert!(
            reason.contains("estimate basis: serialized byte estimate"),
            "{reason}"
        );
        assert!(reason.contains("tool_results="), "{reason}");
        assert!(
            reason.contains("largest visible message: index=3 serialized_bytes="),
            "{reason}"
        );
        assert!(!reason.contains(FIXTURE_BODY));
        assert_eq!(
            model.observed().await.len(),
            1,
            "the oversized input was not sent"
        );
        let live = diagnostics(&events, NOTHING_TO_COMPACT);
        assert_eq!(
            live.len(),
            1,
            "the repeated automatic attempt is not repeated"
        );
        assert_eq!(live[0].severity, DiagnosticSeverity::Warning);
        assert!(
            live[0].detail.contains("reason=Automatic"),
            "{}",
            live[0].detail
        );

        let stored = store.diagnostics(run);
        let exhausted: Vec<_> = stored
            .iter()
            .filter(|diagnostic| diagnostic.code == PREFLIGHT_EXHAUSTED)
            .collect();
        assert_eq!(exhausted.len(), 1);
        assert_eq!(exhausted[0].severity, DiagnosticSeverity::Error);
        assert_eq!(exhausted[0].detail, reason);
        assert_eq!(
            stored
                .iter()
                .filter(|diagnostic| diagnostic.code == NOTHING_TO_COMPACT)
                .count(),
            1
        );
        assert!(stored.iter().all(|d| !d.detail.contains(FIXTURE_BODY)));
    }

    // Given: a follow-up so large that even the compacted history exceeds the window
    // When: compaction commits but cannot make the request fit / Then: the stop names the
    // commits (before -> after) apart from a non-run, and nothing oversized is sent
    #[tokio::test]
    async fn insufficient_compaction_is_distinguished_from_no_compaction() {
        let mut config = settings(1_000_000, 50, 1);
        config.threshold = 1.0;
        config.max_compactions_per_run = 2;
        let base = estimate_with(1, &config, |probe| {
            probe.estimate(&[
                probe.system.clone(),
                text_message(MessageRole::User, "goal"),
            ])
        })
        .await;
        config.context_window_tokens = base + 800;
        let answer = "answer-line ".repeat(300);
        let huge_follow_up = format!("{FOLLOW_UP} {}", "padding ".repeat(500));
        let model = Arc::new(ScriptedModel::new([
            Ok(text_response(&answer, FinishReason::Stop)),
            Ok(text_response("never-requested", FinishReason::Stop)),
        ]));
        let (runtime, bus) = runtime_reading(Arc::clone(&model), config, 1);
        let mut store = Store::attach(&bus);
        let mut receiver = bus.subscribe();

        let (run, events) = goal_then_follow_up(&runtime, &mut receiver, &huge_follow_up).await;

        let (phase, reason) = terminal(&events);
        assert_eq!(phase, AgentRunPhase::Error);
        let reason = reason.expect("terminal reason");
        assert!(reason.starts_with("ContextWindowExhausted:"), "{reason}");
        let commits = compacted(&events);
        assert!(!commits.is_empty());
        assert_eq!(
            reason
                .matches("compaction committed but the context is still too large: ")
                .count(),
            commits.len(),
            "{reason}"
        );
        for commit in commits {
            let CompactionEvent::Compacted {
                estimated_tokens_before,
                estimated_tokens_after,
                ..
            } = commit
            else {
                unreachable!("filtered to Compacted");
            };
            assert!(
                reason.contains(&format!(
                    "still too large: {estimated_tokens_before} -> {estimated_tokens_after} tokens"
                )),
                "{reason}"
            );
        }
        assert!(!reason.contains("not attempted"), "{reason}");
        assert!(!reason.contains("padding"), "{reason}");
        assert_eq!(
            model.observed().await.len(),
            1,
            "the oversized input was not sent"
        );
        let stored = store.diagnostics(run);
        assert!(stored.iter().any(|diagnostic| {
            diagnostic.code == PREFLIGHT_EXHAUSTED
                && diagnostic.severity == DiagnosticSeverity::Error
                && diagnostic.detail == reason
        }));
    }

    // Given: a single turn above the automatic threshold for four request boundaries,
    // with nothing to cut / When: each boundary retries compaction / Then: one warning
    #[tokio::test]
    async fn nothing_to_compact_is_reported_once_across_boundaries() {
        // Cross the trigger, but let the keep target cover the entire tool loop.
        let mut config = settings(1_000_000, 1_000_000, 1);
        let [one, two, five] = estimate_with(40, &config, |probe| {
            // Boundary estimates after 1, 2 and 5 completed tool calls.
            [1, 2, 5].map(|pairs| {
                let mut history = vec![
                    probe.system.clone(),
                    text_message(MessageRole::User, "goal"),
                ];
                history.extend(loop_messages(pairs, 40));
                probe.estimate(&history)
            })
        })
        .await;
        let window = five + 300;
        config.context_window_tokens = window;
        config.threshold = f64::midpoint(one as f64, two as f64) / window as f64;
        let model = Arc::new(ScriptedModel::new(
            (0..5)
                .map(|index| Ok(read_call(index)))
                .chain([Ok(text_response("finished", FinishReason::Stop))]),
        ));
        let (runtime, bus) = runtime_reading(Arc::clone(&model), config, 40);
        let mut receiver = bus.subscribe();
        let run = runtime.delegate_background(Role::Worker, "goal".into(), RunConfig::default());

        let events = through(&mut receiver, run, is_terminal).await;

        assert_eq!(terminal(&events), (AgentRunPhase::Done, None));
        assert_eq!(model.observed().await.len(), 6);
        assert!(compacted(&events).is_empty());
        let warnings = diagnostics(&events, NOTHING_TO_COMPACT);
        assert_eq!(warnings.len(), 1, "four boundaries exceeded the threshold");
        assert_eq!(warnings[0].severity, DiagnosticSeverity::Warning);
        assert_eq!(
            warnings[0].run_id.as_deref(),
            Some(run.to_string().as_str())
        );
    }

    #[tokio::test]
    async fn automatic_compaction_finishes_a_tool_loop_without_another_user_instruction() {
        let mut config = settings(1_000_000, 1, 1);
        config.threshold = 1.0;
        let repeats = 160;
        let [two, three] = estimate_with(repeats, &config, |probe| {
            [2, 3].map(|pairs| {
                let mut history = vec![
                    probe.system.clone(),
                    text_message(MessageRole::User, "goal"),
                ];
                history.extend(loop_messages(pairs, repeats));
                probe.estimate(&history)
            })
        })
        .await;
        config.context_window_tokens = u64::midpoint(two, three);
        let window = config.context_window_tokens;
        let model = Arc::new(ScriptedModel::new(
            (0..4)
                .map(|index| Ok(read_call(index)))
                .chain([Ok(text_response("finished", FinishReason::Stop))]),
        ));
        let (runtime, bus) = runtime_reading(Arc::clone(&model), config, repeats);
        let mut receiver = bus.subscribe();
        let run = runtime.delegate_background(Role::Worker, "goal".into(), RunConfig::default());

        let events = through(&mut receiver, run, is_terminal).await;

        assert_eq!(terminal(&events), (AgentRunPhase::Done, None));
        let commits = compacted(&events);
        let [
            CompactionEvent::Compacted {
                reason: CompactionReason::Automatic,
                checkpoint_id,
                compacted_range_start: 2,
                compacted_range_end: 6,
                estimated_tokens_before,
                estimated_tokens_after,
                ..
            },
        ] = commits.as_slice()
        else {
            panic!("expected one automatic cut through the first two reads: {commits:?}");
        };
        assert!(*estimated_tokens_before >= window);
        assert!(*estimated_tokens_after < window);
        let observed = model.observed().await;
        assert_eq!(observed.len(), 5);
        assert_eq!(observed[3][0..2], observed[2][0..2]);
        assert_eq!(checkpoint_ids(&observed[3]), [checkpoint_id.as_str()]);
        assert_eq!(observed[3][3..], loop_messages(3, repeats)[4..]);
        assert_eq!(observed[4][..observed[3].len()], observed[3]);
        assert!(tool_result(&observed[4], "call-3").is_some());
    }

    #[tokio::test]
    async fn tool_round_checkpoints_advance_in_generated_inputs() {
        async fn wait_for_interactive_boundary(
            receiver: &mut event_bus::EventReceiver,
            run: RunId,
        ) -> Vec<Event> {
            let events = through(receiver, run, |phase| {
                is_waiting(phase) || is_terminal(phase)
            })
            .await;
            assert_eq!(terminal_or_waiting(&events), AgentRunPhase::Waiting);
            events
        }
        for close_turn in [false, true] {
            let review_storage = support::ReviewStorage::new();
            let gate = Arc::new(Notify::new());
            let model = Arc::new(ScriptedModel::gated(
                [
                    Ok(text_response("ack", FinishReason::Stop)),
                    Ok(read_call(0)),
                    Ok(read_call(1)),
                    Ok(if close_turn {
                        text_response(&"final answer ".repeat(300), FinishReason::Stop)
                    } else {
                        read_call(2)
                    }),
                    Ok(text_response("finished", FinishReason::Stop)),
                ],
                gate.clone(),
            ));
            let (runtime, bus) =
                runtime_reading(Arc::clone(&model), settings(1_000_000, 64, 0), 40);
            review_storage.attach(&runtime);
            let mut receiver = bus.subscribe();
            let run = runtime.delegate_background(
                Role::Worker,
                "goal".into(),
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..RunConfig::default()
                },
            );

            gate.notify_one();
            wait_for_interactive_boundary(&mut receiver, run).await;
            runtime.send_message(run, "instruction 2".into()).unwrap();
            model.wait_for_request(1).await;
            gate.notify_one();
            model.wait_for_request(2).await;
            runtime.compact(run).unwrap();
            gate.notify_one();
            let first = model.wait_for_request(3).await;
            assert!(tool_result(&first, "call-0").is_none());
            assert!(tool_result(&first, "call-1").is_some());
            let mut events = if close_turn {
                gate.notify_one();
                let events = wait_for_interactive_boundary(&mut receiver, run).await;
                runtime.compact(run).unwrap();
                runtime.send_message(run, "instruction 3".into()).unwrap();
                events
            } else {
                runtime.compact(run).unwrap();
                gate.notify_one();
                Vec::new()
            };
            let second = model.wait_for_request(4).await;
            gate.notify_one();
            events.extend(wait_for_interactive_boundary(&mut receiver, run).await);
            runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
            assert_eq!(runtime.wait(run).await, Ok(AgentRunPhase::Stopped));

            let commits = compacted(&events);
            let [
                CompactionEvent::Compacted {
                    checkpoint_id: first_id,
                    compacted_range_start: 2,
                    compacted_range_end: 6,
                    ..
                },
                CompactionEvent::Compacted {
                    checkpoint_id: second_id,
                    compacted_range_start: 2,
                    compacted_range_end: second_end,
                    ..
                },
            ] = commits.as_slice()
            else {
                panic!("expected two compactions with advancing ranges: {commits:?}");
            };
            assert_eq!(*second_end, if close_turn { 9 } else { 8 });
            assert_eq!(checkpoint_ids(&first), [first_id.as_str()]);
            assert_eq!(checkpoint_ids(&second), [second_id.as_str()]);
            assert!(tool_result(&second, "call-0").is_none());
            assert!(tool_result(&second, "call-1").is_none());
            if close_turn {
                assert!(request_texts(&second).contains(&"instruction 3"));
            } else {
                assert!(tool_result(&second, "call-2").is_some());
            }
        }
    }

    #[tokio::test]
    async fn saved_manual_compaction_does_not_cut_an_unfinished_tool_loop() {
        let review_storage = support::ReviewStorage::new();
        let gate = Arc::new(Notify::new());
        let model = Arc::new(ScriptedModel::gated(
            [Ok(read_call(0)), Ok(read_call(1))],
            gate.clone(),
        ));
        let (runtime, bus) = runtime_reading(Arc::clone(&model), settings(1_000_000, 1, 1), 40);
        review_storage.attach(&runtime);
        let mut events = bus.subscribe();
        let run = runtime.delegate_background(Role::Worker, "goal".into(), RunConfig::default());
        model.wait_for_request(0).await;
        gate.notify_one();
        model.wait_for_request(1).await;
        gate.notify_one();
        let before_stop = model.wait_for_request(2).await;
        assert_eq!(before_stop[2..], loop_messages(2, 40));
        runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
        assert_eq!(runtime.wait(run).await, Ok(AgentRunPhase::Stopped));

        let error = runtime
            .compact_saved_chat(run, RunConfig::default())
            .await
            .unwrap_err();
        assert!(matches!(error, RuntimeError::SavedCompactionFailed { .. }));
        assert!(
            error
                .to_string()
                .contains("no safe message range to replace"),
            "{error}"
        );
        assert!(compacted(&events.drain_pending_snapshot()).is_empty());
        assert_eq!(model.observed().await.len(), 3);
    }
}
