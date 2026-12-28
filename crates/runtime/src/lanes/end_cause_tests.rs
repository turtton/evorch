//! The storage error that ended a run is saved with its Error snapshot, can be read after a
//! restart, and goes no further than that run (#2086).
use super::*;
use crate::end_cause::SAVED_END_CAUSE_PREFIX;
use crate::end_cause::test_support::{CAUSE, abort_model_activity, fail_model_activity, recover};
use event_bus::EventReceiver;
use serde_json::{Value, json};
use std::path::PathBuf;

fn database(f: &Fixture) -> PathBuf {
    f._dir.path().join("lanes.db")
}

fn chat_config() -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        conversation: true,
        ..Default::default()
    }
}

fn delegate_call() -> String {
    r#"tool delegate {"target":{"role":"worker"},"prompt":"inner work"}"#.into()
}

fn saved(f: &Fixture, run: RunId) -> storage::RunContextRecord {
    storage::Database::open_read_only(&database(f))
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .unwrap()
}

/// The saved cause as `(class, text)`, or `None` when the record has no key for it.
fn saved_cause(f: &Fixture, run: RunId) -> Option<(String, String)> {
    let descriptor: Value = serde_json::from_str(&saved(f, run).config_json).unwrap();
    descriptor.get("end_cause").map(|cause| {
        (
            cause["class"].as_str().unwrap().to_owned(),
            cause["text"].as_str().unwrap().to_owned(),
        )
    })
}

fn diagnosed_cause(runtime: &AgentRuntime, run: RunId) -> Option<String> {
    runtime.restore_diagnostics(run).unwrap().unwrap().end_cause
}

fn requests_of(model: &Model, run: RunId) -> Vec<ContentBlock> {
    model
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(id, _, _)| *id == run.to_string())
        .flat_map(|(_, messages, _)| messages)
        .flat_map(|message| message.content.clone())
        .collect()
}

fn requested(model: &Model, run: RunId, marker: &str) -> bool {
    requests_of(model, run)
        .iter()
        .any(|block| matches!(block, ContentBlock::Text { text } if text.contains(marker)))
}

/// The result of the run's call of `tool`, once a request of the run carries it.
fn tool_result(model: &Model, run: RunId, tool: &str) -> Option<(String, bool)> {
    let blocks = requests_of(model, run);
    let call = blocks.iter().find_map(|block| match block {
        ContentBlock::ToolUse { id, name, .. } if name == tool => Some(id),
        _ => None,
    })?;
    blocks.iter().find_map(|block| match block {
        ContentBlock::ToolResult {
            tool_call_id,
            content,
            is_error,
        } if tool_call_id == call => Some((serde_json::to_string(content).unwrap(), *is_error)),
        _ => None,
    })
}

fn waiting(runtime: &AgentRuntime, run: RunId) -> bool {
    runtime
        .list_agents()
        .iter()
        .any(|agent| agent.run_id == run && agent.phase == AgentRunPhase::Waiting)
}

/// Every change `done` can observe is followed by an event.
async fn until(events: &mut EventReceiver, mut done: impl FnMut() -> bool) {
    while !done() {
        events.recv().await.unwrap();
    }
}

fn only_child(runtime: &AgentRuntime, parent: RunId) -> RunId {
    let children: Vec<RunId> = runtime
        .list_agents()
        .into_iter()
        .filter(|agent| agent.parent_run_id == Some(parent))
        .map(|agent| agent.run_id)
        .collect();
    assert_eq!(children.len(), 1);
    children[0]
}

fn output(runtime: &AgentRuntime, parent: RunId, run: RunId) -> Value {
    serde_json::to_value(runtime.run_output(parent, run).unwrap()).unwrap()
}

/// A chat root of `thread` ended by a full disk, saved with that cause.
async fn root_ended_on_a_full_disk(f: &mut Fixture, thread: &str) -> RunId {
    let root = f
        .runtime
        .delegate_chat(thread, Role::Orchestrator, "start".into(), chat_config())
        .unwrap();
    f.phase(root, AgentRunPhase::Waiting).await;
    fail_model_activity(&database(f), RunId::new(u64::MAX));
    f.runtime.send_message(root, delegate_call()).unwrap();
    assert_eq!(f.runtime.wait(root).await.unwrap(), AgentRunPhase::Error);
    let (class, text) = saved_cause(f, root).unwrap();
    assert_eq!(class, "storage_full");
    assert!(text.contains(CAUSE), "{text}");
    root
}

#[tokio::test]
async fn a_childs_storage_error_is_read_after_a_restart_until_the_child_ends_again() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    fail_model_activity(&database(&f), lead);
    f.runtime
        .send_message(
            lead,
            r#"tool delegate {"target":{"role":"worker"},"background":true,"prompt":"tool delegate {\"target\":{\"role\":\"worker\"},\"prompt\":\"inner work\"}"}"#.into(),
        )
        .unwrap();
    until(&mut f.events, || {
        requested(&f.model, lead, "failed: Cannot record tool intent") && waiting(&f.runtime, lead)
    })
    .await;
    let child = only_child(&f.runtime, lead);
    assert_eq!(f.runtime.wait(child).await.unwrap(), AgentRunPhase::Error);
    assert_eq!(saved(&f, child).terminal_phase, "Error");
    let stored = format!("durable resume intent cannot be persisted: {CAUSE}");
    assert_eq!(
        saved_cause(&f, child),
        Some(("storage_full".into(), stored.clone()))
    );

    recover(&database(&f));
    let (rt2, model, mut events) = f.restarted();
    rt2.continue_goal(lead, "status-after-restart".into(), chat_config())
        .unwrap();
    until(&mut events, || {
        requested(&model, lead, "status-after-restart") && waiting(&rt2, lead)
    })
    .await;
    let shown = format!("{SAVED_END_CAUSE_PREFIX}{stored}");
    let observed = output(&rt2, lead, child);
    assert_eq!(observed["phase"], json!(AgentRunPhase::Error));
    assert_eq!(observed["status"], "failed");
    assert_eq!(observed["reason"], shown.as_str());
    assert!(diagnosed_cause(&rt2, child).unwrap().contains(CAUSE));

    rt2.send_message(lead, format!(r#"tool wait {{"run_id":"{child}"}}"#))
        .unwrap();
    until(&mut events, || {
        tool_result(&model, lead, "wait").is_some() && waiting(&rt2, lead)
    })
    .await;
    let (waited, failed) = tool_result(&model, lead, "wait").unwrap();
    assert!(!failed, "{waited}");
    assert!(waited.contains(CAUSE), "{waited}");
    assert!(waited.contains(SAVED_END_CAUSE_PREFIX), "{waited}");
    assert!(!waited.contains("wait_saved_not_restored"), "{waited}");

    rt2.send_message(
        lead,
        format!(r#"tool send {{"run_id":"{child}","message":"carry on"}}"#),
    )
    .unwrap();
    until(&mut events, || tool_result(&model, lead, "send").is_some()).await;
    let (sent, failed) = tool_result(&model, lead, "send").unwrap();
    assert!(!failed, "{sent}");
    assert_eq!(rt2.wait(child).await.unwrap(), AgentRunPhase::Done);
    assert_eq!(saved(&f, child).terminal_phase, "Done");
    assert_eq!(saved_cause(&f, child), None);
    assert_eq!(
        output(&rt2, lead, child)["phase"],
        json!(AgentRunPhase::Done)
    );
    rt2.cancel(lead).unwrap();
    rt2.wait(lead).await.unwrap();
    f.cancel(lead).await;
}

#[tokio::test]
async fn a_lane_roots_storage_error_is_still_in_its_report_and_record_after_a_restart() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.runtime.open_lane(lead, "saved", brief()).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    fail_model_activity(&database(&f), lead);
    f.runtime
        .send_message(lane.root_run_id, delegate_call())
        .unwrap();
    assert_eq!(
        f.runtime.wait(lane.root_run_id).await.unwrap(),
        AgentRunPhase::Error
    );

    recover(&database(&f));
    let (rt2, _, _) = f.restarted();
    let reports = f
        .storage
        .handle()
        .lane_reports(&lane.lane_id, 0, 10)
        .unwrap()
        .reports;
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(reports[0].summary.contains(CAUSE), "{}", reports[0].summary);
    assert!(
        diagnosed_cause(&rt2, lane.root_run_id)
            .unwrap()
            .contains(CAUSE)
    );
    assert_eq!(saved_cause(&f, lane.root_run_id).unwrap().0, "storage_full");
    f.cancel(lead).await;
}

#[tokio::test]
async fn a_continued_root_keeps_its_cause_until_a_later_failure_replaces_it() {
    let mut f = Fixture::new();
    let root = root_ended_on_a_full_disk(&mut f, "chat-a").await;
    let first = saved_cause(&f, root);

    recover(&database(&f));
    let (rt2, model, mut events) = f.restarted();
    rt2.continue_goal(root, "continue-after-a".into(), chat_config())
        .unwrap();
    until(&mut events, || {
        let row = saved(&f, root);
        row.terminal_phase == "Checkpoint"
            && row.messages_json.contains("continue-after-a")
            && requested(&model, root, "continue-after-a")
            && waiting(&rt2, root)
    })
    .await;
    assert_eq!(saved_cause(&f, root), first);
    assert!(diagnosed_cause(&rt2, root).unwrap().contains(CAUSE));

    abort_model_activity(&database(&f), "cause B");
    rt2.send_message(root, delegate_call()).unwrap();
    assert_eq!(rt2.wait(root).await.unwrap(), AgentRunPhase::Error);
    let (class, text) = saved_cause(&f, root).unwrap();
    assert_eq!(class, "other");
    assert!(text.contains("cause B") && !text.contains(CAUSE), "{text}");
    assert_eq!(diagnosed_cause(&rt2, root), Some(text));
}

#[tokio::test]
async fn a_new_run_that_inherits_the_history_does_not_inherit_the_cause() {
    let mut f = Fixture::new();
    let old = root_ended_on_a_full_disk(&mut f, "chat-b").await;
    let cause = saved_cause(&f, old);

    recover(&database(&f));
    let (rt2, model, mut events) = f.restarted();
    let new = rt2
        .delegate_chat(
            "chat-b",
            Role::Orchestrator,
            "next-after-x".into(),
            chat_config(),
        )
        .unwrap();
    assert_ne!(new, old);
    until(&mut events, || {
        requested(&model, new, "next-after-x") && waiting(&rt2, new)
    })
    .await;
    // The history did come from the old run.
    assert!(requested(&model, new, "start"));
    assert_eq!(saved(&f, new).terminal_phase, "Checkpoint");
    assert_eq!(saved_cause(&f, new), None);
    assert_eq!(diagnosed_cause(&rt2, new), None);
    assert_eq!(saved(&f, old).terminal_phase, "Error");
    assert_eq!(saved_cause(&f, old), cause);
    rt2.cancel(new).unwrap();
    rt2.wait(new).await.unwrap();
}
