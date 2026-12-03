#![cfg(target_os = "linux")]
//! The `agent-sdk` backend of `anthropic-subscription` through the real routing
//! factory, runtime and agent loop (ADR 0048, PR 1B-a). Every upstream byte is an
//! offline loopback mock; the bundle, bwrap and the egress relay are the product's.
//!
//! No test here waits on a clock: each one waits for an event (a phase, a request
//! reaching the mock, an approval request, the ledger accounting for its children).
mod claude_agent_sdk_support;

use std::sync::Arc;
use std::time::Duration;

use claude_agent_sdk_support::*;
use event_bus::{AgentRunPhase, Event, EventKind, EventReceiver, ProviderEvent, ToolEvent};
use sandbox::approval::{ApprovalDecision, ApprovalProvenance};
use sandbox::{ApprovalGate, ApprovalMode, ApprovalPolicy, PolicyDecision};
use serde_json::json;

fn read_call(path: &str) -> String {
    format!(r#"go [call-tool:{READ}:{{"path":"{path}"}}]"#)
}

/// The CLI appends a `system-reminder` of its own to every MCP result it forwards; that
/// envelope is SDK-owned (ADR 0048), so the host's content is what comes before it.
fn host_part(text: &str) -> &str {
    text.split("\n\n<").next().unwrap_or(text)
}

async fn until_approval(events: &mut EventReceiver) {
    loop {
        let event: Event = events.recv().await.unwrap();
        if matches!(
            event.kind,
            EventKind::Tool(ToolEvent::ApprovalRequested { .. })
        ) {
            return;
        }
    }
}

fn gate_on_read(
    registry: &mut Option<Arc<sandbox::approval::ApprovalRegistry>>,
) -> impl FnOnce(&mut tools::ToolExecutor, &Arc<event_bus::EventBus>) + '_ {
    move |executor, bus| {
        let gate = ApprovalGate::new(bus.clone(), Duration::from_secs(300));
        *registry = Some(gate.registry());
        executor.set_approval_gate(gate);
        executor.set_policy(
            ApprovalPolicy::standard(ApprovalMode::OnRequest)
                .with_override(READ, PolicyDecision::Ask),
        );
    }
}

fn failures(events: &[Event]) -> Vec<event_bus::ProviderFailureKind> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestFailed { failure, .. }) => Some(*failure),
            _ => None,
        })
        .collect()
}

fn completed_requests(events: &[Event]) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                EventKind::Provider(ProviderEvent::RequestCompleted { .. })
            )
        })
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_with_a_tool_call_completes_and_leaves_nothing_behind() {
    let rig = Rig::start().await;
    let mut events = rig.bus.subscribe();
    let run = rig.spawn(&read_call("a.txt"));
    assert_eq!(rig.finish(run).await, AgentRunPhase::Done);
    let seen = events.drain_pending_snapshot();

    // The agent loop ran the tool once, with the arguments the model gave.
    assert_eq!(
        rig.executed.calls(),
        [(READ.to_owned(), json!({"path":"a.txt"}))]
    );
    // Two inference steps, each one host request, one completion event apiece.
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(completed_requests(&seen), 2);
    // The result reached the SDK's next request under the call's own ID.
    let results = &requests[1].tool_results;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, "toolu_mock1a");
    assert_eq!(host_part(&results[0].text), "contents of a.txt");
    assert!(!results[0].is_error);
    // The SDK has no tool of its own: the CLI offered the model the host catalog only.
    assert!(
        requests[0].body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["name"].as_str().unwrap().starts_with("mcp__evorch__")),
        "{:?}",
        requests[0].tools
    );

    rig.settle().await;
    assert_eq!(providers::provider::claude_agent_sdk::live_sessions(), 0);
    assert!(rig.session_dirs().is_empty(), "{:?}", rig.session_dirs());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_of_calls_is_one_host_step_with_each_result_on_its_own_call() {
    let rig = Rig::start().await;
    let mut events = rig.bus.subscribe();
    let run = rig.spawn(&format!(r#"go [call-two:{READ}:{{"path":"same.txt"}}]"#));
    assert_eq!(rig.finish(run).await, AgentRunPhase::Done);
    let seen = events.drain_pending_snapshot();

    // Same name, same arguments, two calls: both ran, and both results came back.
    assert_eq!(rig.executed.count(), 2);
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2);
    let ids: Vec<_> = requests[1]
        .tool_results
        .iter()
        .map(|r| r.id.as_str())
        .collect();
    assert_eq!(ids, ["toolu_mock1a", "toolu_mock1b"]);
    // The SDK issued the two MCP calls one at a time, but the host saw one step.
    assert_eq!(completed_requests(&seen), 2);
    rig.settle().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_an_image_and_a_huge_output_keep_their_meaning_across_the_sdk() {
    let rig = Rig::start().await;
    let mut results = Vec::new();
    for (tool, expect_error) in [(FAIL, true), (SHOT, false), (BIG, false)] {
        let run = rig.spawn(&format!(r#"go [call-tool:{tool}:{{"path":"x"}}]"#));
        assert_eq!(rig.finish(run).await, AgentRunPhase::Done);
        let requests = rig.mock.requests();
        let last = requests.last().unwrap();
        assert_eq!(last.tool_results.len(), 1);
        assert_eq!(last.tool_results[0].is_error, expect_error);
        results.push(last.tool_results[0].clone());
    }
    assert_eq!(host_part(&results[0].text), "could not read x");
    // The image is the tool's own result image, not a new user input.
    assert_eq!(results[1].images, 1);
    assert!(results[1].text.contains("a screenshot"));
    // The output was bounded when the result was made, before the SDK saw it.
    let huge = "line of a long output\n".len() * 60_000;
    assert!(
        results[2].text.len() < huge / 4,
        "{} of {huge} bytes",
        results[2].text.len()
    );
    rig.settle().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_denied_call_runs_nothing_and_the_model_gets_one_error_for_that_id() {
    let mut registry = None;
    let rig = Rig::start_with(gate_on_read(&mut registry)).await;
    let registry = registry.unwrap();
    let mut events = rig.bus.subscribe();
    let run = rig.spawn(&read_call("secret.txt"));
    until_approval(&mut events).await;
    // The SDK is blocked on the MCP call; the host has not run anything.
    assert_eq!(rig.executed.count(), 0);
    assert_eq!(rig.mock.requests().len(), 1);
    let pending = registry.list_pending(None, 1).pop().unwrap();
    registry
        .resolve(
            &pending.id,
            pending.revision,
            ApprovalDecision::Deny,
            ApprovalProvenance::DESKTOP,
        )
        .unwrap();
    assert_eq!(rig.finish(run).await, AgentRunPhase::Done);

    assert_eq!(rig.executed.count(), 0, "a denied call never runs");
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].tool_results.len(), 1);
    assert_eq!(requests[1].tool_results[0].id, "toolu_mock1a");
    assert!(requests[1].tool_results[0].is_error);
    rig.settle().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_run_that_waits_for_approval_ends_its_session_without_a_continuation() {
    let mut registry = None;
    let rig = Rig::start_with(gate_on_read(&mut registry)).await;
    let mut events = rig.bus.subscribe();
    let run = rig.spawn(&read_call("a.txt"));
    until_approval(&mut events).await;
    assert!(!rig.children().is_empty(), "the session is up and blocked");
    rig.runtime.cancel(run).unwrap();
    let phase = rig.finish(run).await;
    assert_ne!(phase, AgentRunPhase::Done);

    rig.settle().await;
    assert_eq!(rig.executed.count(), 0);
    assert_eq!(
        rig.mock.requests().len(),
        1,
        "no inference after the cancel"
    );
    assert_eq!(providers::provider::claude_agent_sdk::live_sessions(), 0);
    assert!(rig.session_dirs().is_empty());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_during_an_inference_kills_the_session_and_removes_its_copy() {
    let rig = Rig::start().await;
    let run = rig.spawn("[hold] go");
    rig.mock.wait_requests(1).await;
    assert!(!rig.children().is_empty());
    rig.runtime.cancel(run).unwrap();
    let phase = rig.finish(run).await;
    assert_ne!(phase, AgentRunPhase::Done);

    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), 1);
    assert_eq!(rig.executed.count(), 0);
    assert!(rig.session_dirs().is_empty(), "{:?}", rig.session_dirs());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bridge_that_dies_mid_inference_ends_only_its_own_run() {
    let rig = Rig::start().await;
    let mut events = rig.bus.subscribe();
    let doomed = rig.spawn("[hold] doomed");
    rig.mock.wait_requests(1).await;
    // The bridge is the parent of the Claude Code process.
    let all = rig.children();
    let bridge: Vec<u32> = all
        .iter()
        .filter(|p| p.comm == "claude")
        .map(|p| p.ppid)
        .collect();
    assert_eq!(bridge.len(), 1, "{all:?}");
    let neighbour = rig.spawn("[hold] neighbour");
    rig.mock.wait_requests(2).await;

    let killed = std::process::Command::new("kill")
        .args(["-KILL", &bridge[0].to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    // The abnormal end of the pipe is a transport failure, never a normal stop.
    assert_eq!(rig.finish(doomed).await, AgentRunPhase::Error);

    // The neighbour, started before the crash, is unaffected and finishes.
    rig.mock.release();
    assert_eq!(rig.finish(neighbour).await, AgentRunPhase::Done);
    let seen = events.drain_pending_snapshot();
    assert_eq!(
        failures(&seen),
        [event_bus::ProviderFailureKind::Transport],
        "exactly the doomed run's request failed"
    );
    rig.settle().await;
    assert!(rig.session_dirs().is_empty());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limit_is_a_rate_limit_for_routing_and_nothing_is_retried() {
    let rig = Rig::start().await;
    let mut events = rig.bus.subscribe();
    let run = rig.spawn("[http-429] go");
    assert_eq!(rig.finish(run).await, AgentRunPhase::Error);
    let seen = events.drain_pending_snapshot();
    assert_eq!(
        failures(&seen),
        [event_bus::ProviderFailureKind::RateLimited]
    );
    assert_eq!(
        rig.mock.requests().len(),
        1,
        "neither the SDK nor the host sent a second request"
    );
    assert_eq!(rig.executed.count(), 0);
    rig.settle().await;
    assert!(rig.session_dirs().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_runs_use_two_sessions_and_never_see_each_others_results() {
    let rig = Rig::start().await;
    let first = rig.spawn(&read_call("one.txt"));
    let second = rig.spawn(&read_call("two.txt"));
    assert_eq!(rig.finish(first).await, AgentRunPhase::Done);
    assert_eq!(rig.finish(second).await, AgentRunPhase::Done);
    let mut seen: Vec<String> = rig
        .mock
        .requests()
        .iter()
        .flat_map(|r| {
            r.tool_results
                .iter()
                .map(|t| host_part(&t.text).to_owned())
                .collect::<Vec<_>>()
        })
        .collect();
    seen.sort();
    assert_eq!(seen, ["contents of one.txt", "contents of two.txt"]);
    rig.settle().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_keeps_one_session_across_turns_and_stopping_it_reclaims_everything() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-chat", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let first = rig.children();
    assert_eq!(providers::provider::claude_agent_sdk::live_sessions(), 1);
    assert_eq!(rig.session_dirs().len(), 1);

    rig.runtime
        .send_message(run, "second question".into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    // The same processes served both turns: nothing was started again or re-seeded.
    let pids = |procs: &[tree::Proc]| procs.iter().map(|p| p.pid).collect::<Vec<_>>();
    assert_eq!(pids(&rig.children()), pids(&first));
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].message_count, requests[0].message_count + 2);

    // Stopping an idle chat is what thread retention does to a deleted thread's run
    // (`stop_retention_idle` delivers the same stop between turns).
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
    assert_eq!(providers::provider::claude_agent_sdk::live_sessions(), 0);
    assert!(rig.session_dirs().is_empty(), "{:?}", rig.session_dirs());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}
