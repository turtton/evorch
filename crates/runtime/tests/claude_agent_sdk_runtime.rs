#![cfg(target_os = "linux")]
//! The `agent-sdk` backend of `anthropic-subscription` through the real routing
//! factory, runtime and agent loop (ADR 0048, PR 1B-a). Every upstream byte is an
//! offline loopback mock; the bundle, bwrap and the egress relay are the product's.
//!
//! No test here waits on a clock: each one waits for an event (a phase, a request
//! reaching the mock, an approval request, the ledger accounting for its children).
mod claude_agent_sdk_support;
mod support;

use claude_agent_sdk_support::*;
use event_bus::{AgentRunPhase, Event, EventKind, ProviderEvent};
use sandbox::approval::{ApprovalDecision, ApprovalProvenance};
use serde_json::json;

fn read_call(path: &str) -> String {
    format!(r#"go [call-tool:{READ}:{{"path":"{path}"}}]"#)
}

/// The CLI appends a `system-reminder` of its own to every MCP result it forwards; that
/// envelope is SDK-owned (ADR 0048), so the host's content is what comes before it.
fn host_part(text: &str) -> &str {
    text.split("\n\n<").next().unwrap_or(text)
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
    assert!(
        rig.session_dirs().is_empty(),
        "left behind: {:?}",
        rig.session_dir_files()
    );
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
    assert!(
        rig.session_dirs().is_empty(),
        "left behind: {:?}",
        rig.session_dir_files()
    );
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
    assert!(
        rig.session_dirs().is_empty(),
        "left behind: {:?}",
        rig.session_dir_files()
    );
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
    // (`stop_retention_idle` delivers the same stop between turns). That entry point needs
    // the workbench host's persistence bridge to be flushed first (its gate counts the
    // bridge's pending writes), so the real deletion path is exercised by the host's own
    // retention tests; the reclaim of this backend is checked here through the same stop.
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
    assert_eq!(providers::provider::claude_agent_sdk::live_sessions(), 0);
    assert!(rig.session_dirs().is_empty(), "{:?}", rig.session_dirs());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

/// Every text of the conversation of a request, tool-result content included.
fn all_texts(request: &mock::Recorded) -> Vec<String> {
    let messages = request.body["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    collect_texts(&serde_json::Value::Array(messages), &mut out);
    out
}

fn collect_texts(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            if map.get("type").and_then(|t| t.as_str()) == Some("text")
                && let Some(text) = map.get("text").and_then(|t| t.as_str())
            {
                out.push(text.to_owned());
            }
            map.values().for_each(|v| collect_texts(v, out));
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| collect_texts(v, out)),
        _ => {}
    }
}

/// The texts that follow the assistant's tool call (the SDK's own envelope included).
fn texts_after_the_call(request: &mock::Recorded) -> Vec<String> {
    let messages = request.body["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let call = messages
        .iter()
        .rposition(|message| message["role"] == "assistant")
        .expect("the request carries the assistant's call");
    let mut out = Vec::new();
    collect_texts(
        &serde_json::Value::Array(messages[call + 1..].to_vec()),
        &mut out,
    );
    out
}

// Given: a tool call waiting for approval, and two follow-ups the user asked to have
// delivered at the next turn
// When: the call is approved
// Then: the result is returned once under its own call ID; both follow-ups reach the
// model in order in the very inference that carries the result; the tool ran once, no
// extra inference ran, and the SDK confirmed taking the input (it is not lost).
#[tokio::test(flavor = "multi_thread")]
async fn follow_ups_that_come_with_a_tool_result_reach_the_same_inference_in_order() {
    let mut registry = None;
    let rig = Rig::start_with(gate_on_read(&mut registry)).await;
    let registry = registry.unwrap();
    let storage = support::ReviewStorage::new();
    storage.attach(&rig.runtime);
    let mut events = rig.bus.subscribe();
    let run = rig.spawn(&read_call("a.txt"));
    until_approval(&mut events).await;
    rig.runtime
        .send_message(run, "first follow-up".into())
        .unwrap();
    rig.runtime
        .send_message(run, "second follow-up".into())
        .unwrap();
    rig.runtime.deliver_follow_ups_next_turn(run).unwrap();
    let pending = registry.list_pending(None, 1).pop().unwrap();
    registry
        .resolve(
            &pending.id,
            pending.revision,
            ApprovalDecision::Approve,
            ApprovalProvenance::DESKTOP,
        )
        .unwrap();
    assert_eq!(rig.finish(run).await, AgentRunPhase::Done);

    assert_eq!(rig.executed.count(), 1, "the tool ran once");
    let requests = rig.mock.requests();
    assert_eq!(
        requests.len(),
        2,
        "the follow-ups ride the result's inference"
    );
    assert_eq!(
        requests[1].tool_results.len(),
        1,
        "the result is returned once"
    );
    assert_eq!(requests[1].tool_results[0].id, "toolu_mock1a");
    assert_eq!(
        host_part(&requests[1].tool_results[0].text),
        "contents of a.txt"
    );
    let texts = texts_after_the_call(&requests[1]);
    let joined = texts.join("\n");
    let first = joined
        .find("first follow-up")
        .expect("the first follow-up arrived");
    let second = joined
        .find("second follow-up")
        .expect("the second follow-up arrived");
    assert!(first < second, "host order is kept: {texts:?}");
    assert_eq!(joined.matches("first follow-up").count(), 1);
    assert!(
        all_texts(&requests[0])
            .iter()
            .all(|text| !text.contains("follow-up")),
        "nothing was delivered before the result"
    );
    rig.settle().await;
}

/// The image part of the (only) tool result of a request, as the CLI sent it.
fn result_image(request: &mock::Recorded) -> (String, String, String) {
    let result = request.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .find(|block| block["type"] == "tool_result")
        .expect("the result block");
    let image = result["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["type"] == "image")
        .expect("the image part");
    (
        result["tool_use_id"].as_str().unwrap().to_owned(),
        image["source"]["media_type"].as_str().unwrap().to_owned(),
        image["source"]["data"].as_str().unwrap().to_owned(),
    )
}

// Given: a tool result image the host's own tools accept (a PNG of about 3.9 MB, 5.2 MB
// as base64: more than one IPC frame), and a small one
// When: each is delivered through the SDK
// Then: neither ends the run; the small one reaches the model byte for byte with its
// MIME type, and the large one under its call ID as an image. (Claude Code itself
// re-encodes a large image before it goes to the model; the bridge's own byte-exact
// transfer of the large one is the unit tests of both ends of the frames.)
#[tokio::test(flavor = "multi_thread")]
async fn an_image_near_the_host_limit_is_delivered_and_a_small_one_arrives_unchanged() {
    let png = huge_png();
    assert!(
        png.len() > 3_800_000 && png.len() <= 3_932_160,
        "{}",
        png.len()
    );
    let sent = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png);
    assert!(sent.len() > providers::provider::claude_agent_sdk::MAX_FRAME_BYTES);
    let rig = Rig::start().await;

    let run = rig.spawn(&format!(r#"go [call-tool:{SHOT}:{{"path":"huge.png"}}]"#));
    assert_eq!(rig.finish(run).await, AgentRunPhase::Done);
    let requests = rig.mock.requests();
    let (id, media_type, data) = result_image(requests.last().unwrap());
    assert_eq!(id, "toolu_mock1a");
    assert!(
        ["image/png", "image/jpeg"].contains(&media_type.as_str()),
        "{media_type}"
    );
    assert!(!data.is_empty());

    let run = rig.spawn(&format!(r#"go [call-tool:{SHOT}:{{"path":"small.png"}}]"#));
    assert_eq!(rig.finish(run).await, AgentRunPhase::Done);
    let requests = rig.mock.requests();
    let (id, media_type, data) = result_image(requests.last().unwrap());
    assert_eq!(id, "toolu_mock3a");
    assert_eq!(media_type, "image/png");
    assert_eq!(data, PNG, "the host's own bytes");
    assert_eq!(rig.executed.count(), 2);
    rig.settle().await;
}

/// Why the run ended in the error phase, as the lifecycle event says.
fn error_reason(events: &[Event]) -> String {
    events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                to: AgentRunPhase::Error,
                reason,
                ..
            }) => reason.clone(),
            _ => None,
        })
        .expect("the run ended in the error phase")
}

// Given: an output limit and a reasoning effort the SDK can honour
// When: a run asks for them
// Then: the request the Claude Code process really sends carries both.
#[tokio::test(flavor = "multi_thread")]
async fn the_output_limit_and_the_reasoning_effort_reach_the_request() {
    let rig = Rig::start_configured(|config| {
        config
            .model_presets
            .get_mut("output-limit")
            .unwrap()
            .max_output_tokens = Some(12_345);
    })
    .await;
    for effort in ["low", "high", "max"] {
        let run = rig.spawn_with_effort("hello", Some(effort));
        assert_eq!(rig.finish(run).await, AgentRunPhase::Done);
        let request = rig.mock.requests().pop().unwrap();
        let body = &request.body;
        assert_eq!(
            body["max_tokens"], 12_345,
            "the limit is the host's, not the CLI's"
        );
        assert_eq!(body["output_config"]["effort"], effort);
    }
    rig.settle().await;
}

// Given: settings the SDK cannot honour (an effort the model lacks or `none`, a
// temperature)
// When: a run asks for one
// Then: it is refused before anything is sent, with the reason, and nothing started.
#[tokio::test(flavor = "multi_thread")]
async fn settings_the_sdk_cannot_honour_are_refused_before_anything_is_sent() {
    for effort in ["none", "turbo"] {
        let rig = Rig::start().await;
        let mut events = rig.bus.subscribe();
        let run = rig.spawn_with_effort("hello", Some(effort));
        assert_eq!(rig.finish(run).await, AgentRunPhase::Error, "{effort}");
        let reason = error_reason(&events.drain_pending_snapshot());
        assert!(
            reason.contains("reasoning effort") && reason.contains(effort),
            "{reason}"
        );
        assert!(
            rig.mock.requests().is_empty(),
            "nothing reached the upstream: {effort}"
        );
        rig.settle().await;
        assert!(rig.children().is_empty());
    }
    let rig = Rig::start_configured(|config| {
        config.agents.worker.base.generation.temperature = Some(0.7);
    })
    .await;
    let mut events = rig.bus.subscribe();
    let run = rig.spawn_routed("hello");
    assert_eq!(rig.finish(run).await, AgentRunPhase::Error);
    let reason = error_reason(&events.drain_pending_snapshot());
    assert!(reason.contains("temperature"), "{reason}");
    assert!(rig.mock.requests().is_empty());
    rig.settle().await;
    assert!(rig.children().is_empty());
}

use providers::provider::claude_agent_sdk as sdk;

/// Lists `ids` as models of the SDK profile, each with the output limit of `limit`
/// (or the host's own default for the model when `None`).
fn list_models(config: &mut config::Config, ids: &[&str], limit: Option<u64>) {
    let profile = config.providers.get_mut(PROFILE).unwrap();
    profile.models.clear();
    for id in ids {
        let mut entry = config::ModelEntryConfig::enabled(*id);
        entry.preset = limit.map(|_| "output-limit".to_owned());
        profile.models.push(entry);
    }
    profile.default_model = ids[0].to_owned();
    if let Some(limit) = limit {
        config
            .model_presets
            .get_mut("output-limit")
            .unwrap()
            .max_output_tokens = Some(limit);
    }
}

/// Runs one turn per `(model, effort)` pair, `parallel` sessions at a time, and returns the
/// request each pair put on the wire. With more than one at a time a request is matched by
/// its effort (the CLI may rename the model), so only efforts tell the runs of a batch apart.
async fn requests_for(
    rig: &Rig,
    pairs: &[(&str, Option<&str>)],
    parallel: usize,
) -> Vec<(
    String,
    Option<String>,
    AgentRunPhase,
    Option<serde_json::Value>,
)> {
    let mut out = Vec::new();
    for batch in pairs.chunks(parallel) {
        let before = rig.mock.requests().len();
        let runs: Vec<_> = batch
            .iter()
            .map(|(model, effort)| rig.spawn_model("hello", model, *effort))
            .collect();
        let mut phases = Vec::new();
        for run in runs {
            phases.push(rig.finish(run).await);
        }
        let requests = rig.mock.requests().split_off(before);
        for ((model, effort), phase) in batch.iter().zip(phases) {
            let body = requests
                .iter()
                .map(|request| request.body.clone())
                .find(|body| {
                    parallel == 1
                        || effort.is_some_and(|effort| {
                            body["output_config"]["effort"] == effort && body["model"] == *model
                        })
                });
            out.push(((*model).to_owned(), effort.map(str::to_owned), phase, body));
        }
    }
    out
}

// Given: the host's default output limit of each model it knows by ID
// When: a run uses a model with no limit configured
// Then: it is not refused (it is within what the CLI sends) and the request carries it.
#[tokio::test(flavor = "multi_thread")]
async fn the_hosts_default_limits_are_within_what_the_cli_sends() {
    // The host's own table (`anthropic_output_limits.rs`): the limit a model gets when none is configured.
    let defaults: &[(&str, u64)] = &[
        ("claude-fable-5-2", 128_000),
        ("claude-opus-5-5", 128_000),
        ("claude-sonnet-5-5", 128_000),
        ("claude-haiku-5-5", 128_000),
        ("claude-mythos-5-2", 128_000),
        ("claude-fable-5-1", 128_000),
        ("claude-mythos-5-1", 128_000),
        ("claude-fable-5", 128_000),
        ("claude-mythos-5", 128_000),
        ("claude-opus-5", 128_000),
        ("claude-opus-4-8", 128_000),
        ("claude-opus-4-7", 128_000),
        ("claude-opus-4-6", 128_000),
        ("claude-sonnet-5", 128_000),
        ("claude-sonnet-4-6", 128_000),
        ("claude-opus-4-5", 64_000),
        ("claude-sonnet-4-5", 64_000),
        ("claude-sonnet-4", 64_000),
        ("claude-haiku-4-5", 64_000),
        ("claude-opus-4-1", 32_000),
        ("claude-opus-4", 32_000),
        ("claude-an-unlisted-model", 4_096),
    ];
    let ids: Vec<&str> = defaults.iter().map(|(id, _)| *id).collect();
    let rig = Rig::start_configured(|config| list_models(config, &ids, None)).await;
    let pairs: Vec<_> = ids.iter().map(|id| (*id, None)).collect();
    for ((model, _, phase, body), (_, default)) in requests_for(&rig, &pairs, 1)
        .await
        .into_iter()
        .zip(defaults)
    {
        assert_eq!(phase, AgentRunPhase::Done, "{model} is refused by default");
        assert_eq!(body.expect("a request")["max_tokens"], *default, "{model}");
        assert!(*default <= sdk::output_upper(&model), "{model}");
    }
    rig.settle().await;
}

// Given: two models with different upper limits (128,000 and 64,000)
// When: a run asks for exactly the upper limit, and for one more
// Then: the upper limit reaches the request unchanged; one more is refused with the
// reason before anything is sent: nothing reaches the upstream and no process starts.
#[tokio::test(flavor = "multi_thread")]
async fn an_output_limit_is_carried_to_the_models_upper_limit_and_refused_above_it() {
    for (model, upper) in [("claude-sonnet-5-5", 128_000), ("claude-haiku-4-5", 64_000)] {
        let rig = Rig::start_configured(|config| list_models(config, &[model], Some(upper))).await;
        let run = rig.spawn_model("hello", model, None);
        assert_eq!(rig.finish(run).await, AgentRunPhase::Done, "{model}");
        let requests = rig.mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].body["max_tokens"], upper, "{model}");
        rig.settle().await;

        let rig =
            Rig::start_configured(|config| list_models(config, &[model], Some(upper + 1))).await;
        let mut events = rig.bus.subscribe();
        let run = rig.spawn_model("hello", model, None);
        assert_eq!(rig.finish(run).await, AgentRunPhase::Error, "{model}");
        let reason = error_reason(&events.drain_pending_snapshot());
        assert!(
            reason.contains(&(upper + 1).to_string())
                && reason.contains(&upper.to_string())
                && reason.contains(sdk::PINNED_CLAUDE_CODE),
            "{reason}"
        );
        assert!(
            rig.mock.requests().is_empty(),
            "nothing reached the upstream: {model}"
        );
        rig.settle().await;
        assert!(rig.children().is_empty(), "{:?}", rig.children());
    }
}

/// The provider events of `run` that mark an attempt (its start or its failure).
fn attempt_events(events: &[Event], run: &str) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(
                &event.kind,
                EventKind::Provider(
                    ProviderEvent::RequestStarted { run_id: Some(id), .. }
                        | ProviderEvent::RequestFailed { run_id: Some(id), .. }
                ) if id == run
            )
        })
        .count()
}

// Given: every model the pinned Claude Code reports effort levels for, at every level of the SDK's
//        `effort` option (the levels per model are those the bridge probe saw reported and on the
//        wire, GATE.md; they are not derived from anything under test)
// When: a run asks for it
// Then: the request the Claude Code process sends carries exactly that effort. A level the session
//       does not report for its model, or a model whose row has no effort data or is not listed,
//       is refused after the session started and before anything was sent (the upstream sees
//       nothing, the session is retired and the attempt leaves no event); `none` and an unknown
//       level are refused before any session starts.
#[tokio::test(flavor = "multi_thread")]
async fn an_effort_reaches_the_request_exactly_where_the_launched_cli_reports_it() {
    const ALL: &[&str] = &["low", "medium", "high", "xhigh", "max"];
    let reported: Vec<(&str, &[&str])> = [
        "claude-opus-5",
        "claude-opus-5-5",
        "claude-opus-5-6",
        "claude-opus-4-7",
        "claude-opus-4-8",
        "claude-sonnet-5",
        "claude-sonnet-5-5",
        "claude-sonnet-5-6",
        "claude-haiku-5-5",
        "claude-fable-5",
        "claude-fable-5-1",
        "claude-fable-5-2",
        "claude-mythos-5",
        "claude-mythos-5-1",
        "claude-mythos-5-2",
        // reported with `xhigh`, which the old model table did not offer
        "claude-mythos-preview",
    ]
    .into_iter()
    .map(|model| (model, ALL))
    .chain([
        ("claude-opus-4-6", &["low", "medium", "high", "max"][..]),
        ("claude-sonnet-4-6", &["low", "medium", "high", "max"][..]),
        ("claude-opus-4-5", &["low", "medium", "high"][..]),
    ])
    .collect();
    let ids: Vec<&str> = reported.iter().map(|(model, _)| *model).collect();
    let rig = Rig::start_configured(|config| list_models(config, &ids, Some(64_000))).await;
    let mut pairs: Vec<(&str, Option<&str>)> = Vec::new();
    for (model, levels) in &reported {
        for level in *levels {
            pairs.push((model, Some(level)));
        }
    }
    assert!(pairs.len() > 85, "{}", pairs.len());
    for (model, effort, phase, body) in requests_for(&rig, &pairs, 4).await {
        let effort = effort.unwrap();
        assert_eq!(phase, AgentRunPhase::Done, "{model} {effort}");
        let body = body.unwrap_or_else(|| panic!("{model} {effort}: no request"));
        assert_eq!(body["output_config"]["effort"], effort, "{model}");
    }
    rig.settle().await;

    // (model, effort, what the refusal says)
    let refused: &[(&str, &str, &str)] = &[
        (
            "claude-sonnet-4-6",
            "xhigh",
            "selectable: low|medium|high|max)",
        ),
        (
            "claude-opus-4-6",
            "xhigh",
            "selectable: low|medium|high|max)",
        ),
        ("claude-opus-4-5", "max", "selectable: low|medium|high)"),
        ("claude-opus-4-5", "xhigh", "selectable: low|medium|high)"),
        ("claude-haiku-4-5", "low", "no effort fields"),
        ("claude-sonnet-4-5", "high", "no effort fields"),
        ("claude-sonnet-4", "medium", "no effort fields"),
        ("claude-opus-4", "low", "no effort fields"),
        ("claude-3-7-sonnet", "high", "no effort fields"),
        ("claude-opus-4-1", "low", "model not listed"),
    ];
    let models: Vec<&str> = refused.iter().map(|(model, ..)| *model).collect();
    let rig = Rig::start_configured(|config| list_models(config, &models, Some(8_000))).await;
    for (model, effort, says) in refused {
        let mut events = rig.bus.subscribe();
        let run = rig.spawn_model("hello", model, Some(effort));
        assert_eq!(
            rig.finish(run).await,
            AgentRunPhase::Error,
            "{model} {effort}"
        );
        let seen = events.drain_pending_snapshot();
        let reason = error_reason(&seen);
        assert!(
            reason.contains("reasoning effort")
                && reason.contains(effort)
                && reason.contains(model)
                && reason.contains(sdk::PINNED_CLAUDE_CODE)
                && reason.contains(says)
                && reason.contains("This attempt sent nothing"),
            "{reason}"
        );
        assert_eq!(
            attempt_events(&seen, &run.to_string()),
            0,
            "{model} {effort}: a refusal by the report happens before the attempt starts"
        );
    }
    assert!(
        rig.mock.requests().is_empty(),
        "nothing reached the upstream"
    );
    rig.settle().await;
    assert!(rig.children().is_empty(), "{:?}", rig.children());

    // `none` and an unknown level are refused by their syntax before a session is started.
    let rig = Rig::start_configured(|config| {
        list_models(
            config,
            &["claude-opus-4-6", "claude-sonnet-5-6"],
            Some(8_000),
        );
    })
    .await;
    for (model, effort) in [
        ("claude-opus-4-6", "none"),
        ("claude-sonnet-5-6", "none"),
        ("claude-sonnet-5-6", "turbo"),
    ] {
        let mut events = rig.bus.subscribe();
        let run = rig.spawn_model("hello", model, Some(effort));
        assert_eq!(rig.finish(run).await, AgentRunPhase::Error);
        let reason = error_reason(&events.drain_pending_snapshot());
        assert!(
            reason.contains("accepts only low|medium|high|xhigh|max") && reason.contains(effort),
            "{reason}"
        );
    }
    assert!(rig.mock.requests().is_empty());
    rig.settle().await;
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

// Given: aliases the Claude Code lists next to the model ids (outside the host's own rows)
// When: a run asks for an effort on one
// Then: the request goes to the model the row resolves to and carries the effort as asked: the
//       alias is judged by the report of its own row.
#[tokio::test(flavor = "multi_thread")]
async fn an_alias_of_the_cli_list_takes_the_levels_its_row_reports() {
    // (alias, the model its row resolves to), as observed (GATE.md)
    let aliases = [
        ("sonnet", "claude-sonnet-5-6"),
        ("opus", "claude-opus-5-6"),
        ("haiku", "claude-haiku-5-5"),
        ("default", "claude-sonnet-5-6"),
    ];
    let ids: Vec<&str> = aliases.iter().map(|(alias, _)| *alias).collect();
    let rig = Rig::start_configured(|config| list_models(config, &ids, Some(8_000))).await;
    for (alias, resolved) in aliases {
        for effort in ["low", "xhigh", "max"] {
            let before = rig.mock.requests().len();
            let run = rig.spawn_model("hello", alias, Some(effort));
            assert_eq!(
                rig.finish(run).await,
                AgentRunPhase::Done,
                "{alias} {effort}"
            );
            let request = rig.mock.requests().split_off(before).pop().unwrap();
            assert_eq!(request.body["model"], resolved, "{alias}");
            assert_eq!(request.body["output_config"]["effort"], effort, "{alias}");
        }
    }
    rig.settle().await;
}
