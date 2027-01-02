//! A finished child run the Claude Agent SDK backend answered is continued in place when its
//! live direct parent sends it a message with its `send` tool: one host summary starts a new SDK
//! session of the same run under the parent's current authority. The real routing factory,
//! runtime and agent loop run against the pinned bundle in the product sandbox and the offline
//! loopback mock, whose cache is derived from the input it receives. No test here waits on a
//! clock: each one waits for an event.
use super::finished_continuation::{occurrences, press_continue_on};
use super::*;
use claude_agent_sdk_support::finished_continuation::{
    NOT_FROM_USER_NOTICE, assert_calls_recorded, wire_calls,
};
use claude_agent_sdk_support::no_boundary::{allowance_used, resave_with_batch_mark, stored};
use event_bus::{AgentMessageKind, LifecycleEvent};
use runtime::budget_tracker::{BudgetSettings, ResourceLimit};
use runtime::{Role, RuntimeError};

fn child_config() -> runtime::RunConfig {
    runtime::RunConfig {
        model_preference: run_config().model_preference,
        ..Default::default()
    }
}

/// A child's purpose, with no tool marker: the marker of a request is the parent's to give.
fn purpose(identifier: &str) -> String {
    format!(
        "{identifier} report. {}",
        "A harmless shared paragraph. ".repeat(20)
    )
}

fn read_marker(path: &str) -> String {
    format!(r#"[call-tool:{READ}:{{"path":"{path}"}}]"#)
}

/// The requests of the child whose purpose carries `identifier`, oldest first. A parent's
/// requests are told apart by the identifier of its opening.
fn requests_of(rig: &Rig, identifier: &str) -> Vec<Recorded> {
    rig.mock
        .requests()
        .into_iter()
        .filter(|request| {
            let messages = request.body["messages"].to_string();
            messages.contains(identifier) && !messages.contains("PPPP-")
        })
        .collect()
}

async fn parent_chat(rig: &Rig, events: &mut event_bus::EventReceiver, tag: &str) -> RunId {
    let parent = rig.chat_as(
        Role::Orchestrator,
        &format!("sdk-child-send-{tag}"),
        &format!("PPPP-{tag} opening. coordinate the work"),
    );
    until_phase(events, parent, AgentRunPhase::Waiting).await;
    parent
}

/// A live parent chat and its child, which answered and finished naturally.
async fn finished_child(
    rig: &Rig,
    events: &mut event_bus::EventReceiver,
    tag: &str,
    identifier: &str,
) -> (RunId, RunId) {
    let parent = parent_chat(rig, events, tag).await;
    let child = rig
        .runtime
        .delegate_background_as_child(parent, Role::Worker, purpose(identifier), child_config())
        .unwrap();
    assert_eq!(rig.finish(child).await, AgentRunPhase::Done);
    sdk::wait_retired().await;
    (parent, child)
}

/// [`finished_child`], after the turn that the child's completion wakes in the parent: nothing
/// of the pair runs afterwards, so what a test does to the store or counts at the mock does not
/// race with that turn.
async fn finished_child_and_idle_parent(
    rig: &Rig,
    events: &mut event_bus::EventReceiver,
    tag: &str,
    identifier: &str,
) -> (RunId, RunId) {
    let (parent, child) = finished_child(rig, events, tag, identifier).await;
    until_phase(events, parent, AgentRunPhase::Running).await;
    until_phase(events, parent, AgentRunPhase::Waiting).await;
    sdk::wait_retired().await;
    (parent, child)
}

/// Leaves of the finished child's SDK run dir only its launch record (the evidence that its
/// last tree stopped): no session is there to continue. Returns the dir.
fn drop_kept_copy(child: RunId) -> std::path::PathBuf {
    let dir = sdk::run_copy_dir(&child.to_string()).expect("the run dir");
    assert!(dir.join("launch.json").is_file(), "the launch is recorded");
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().is_some_and(|name| name == "launch.json") {
            continue;
        }
        if path.is_dir() {
            std::fs::remove_dir_all(path).unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
    }
    dir
}

/// What a run holds before it is continued.
pub(super) struct ChildStart {
    pub(super) requests: usize,
    pub(super) checkpoints: usize,
    old_lists: Vec<Value>,
}

impl ChildStart {
    pub(super) fn of(rig: &Rig, child: RunId, identifier: &str) -> Self {
        Self {
            requests: requests_of(rig, identifier).len(),
            checkpoints: stored_checkpoints(rig, child).len(),
            old_lists: rig
                .copy_of(child)
                .map(|copy| mcp_lists(&copy))
                .unwrap_or_default(),
        }
    }
}

/// The boundary of the continuation: the child's one new request so far (B) is one user input
/// with no call or result of its history, under the catalog the host has now; one checkpoint and
/// one host-summary boundary of the finished kind are recorded, and no mark is left. Returns B
/// and its host text.
fn assert_boundary(
    rig: &Rig,
    child: RunId,
    identifier: &str,
    start: &ChildStart,
    unknown: bool,
) -> (Recorded, String) {
    let observed = observe_boundary(rig, child, identifier, start, unknown);
    let copy = rig.copy_of(child).expect("the new session's record");
    assert_eq!(binding_of(&copy)["pending"], json!([]));
    assert!(!copy.join("intent.json").exists(), "no mark is left");
    observed
}

/// [`assert_boundary`] without what only holds once the run has ended.
pub(super) fn observe_boundary(
    rig: &Rig,
    child: RunId,
    identifier: &str,
    start: &ChildStart,
    unknown: bool,
) -> (Recorded, String) {
    let requests = requests_of(rig, identifier);
    let b = requests[start.requests].clone();
    assert_eq!(b.message_count, 1, "{:?}", b.body["messages"]);
    let wire = serde_json::to_string(&b.body["messages"]).unwrap();
    assert!(
        !wire.contains("tool_use") && !wire.contains("tool_result"),
        "no call or result of the history reaches the new session: {wire}"
    );
    assert_eq!(
        wire_catalog(&requests[start.requests - 1]),
        wire_catalog(&b),
        "the CLI sends the host's catalog on both sides of the boundary"
    );
    assert_eq!(stored_checkpoints(rig, child).len(), start.checkpoints + 1);
    let copy = rig.copy_of(child).expect("the new session's record");
    let binding = binding_of(&copy);
    assert_eq!(binding["transition"]["method"], "host_summary");
    assert_eq!(
        binding["transition"]["reasons"],
        json!(["finished", "compaction"])
    );
    assert_eq!(
        binding["transition"]["finding"],
        if unknown {
            json!("last_request_unknown")
        } else {
            Value::Null
        }
    );
    let listed = mcp_tools(&host_tools_of_run(rig, child));
    assert!(listed.len() > 4, "the host tools and the runtime's own");
    assert_session_catalog(&copy, binding["session_id"].as_str().unwrap(), &listed, &b);
    if let Some(old) = start.old_lists.last() {
        assert_eq!(old, &Value::Array(listed), "the same tools as before");
    }
    let [text] = host_texts(&b).try_into().expect("one host text");
    assert_eq!(text.matches(NOT_FROM_USER_NOTICE).count(), 1, "{text}");
    assert_eq!(
        stored_checkpoints(rig, child).last().unwrap()["summary"]["content"][1]["text"],
        json!(NOT_FROM_USER_NOTICE),
        "the notice follows the summary body"
    );
    let checkpoint = format!("ckpt-{child}-{}", start.checkpoints);
    assert!(
        text.contains(&format!("[COMPACTION CHECKPOINT {checkpoint}]")),
        "{text}"
    );
    (b, text)
}

fn assert_restored_by(events: &mut event_bus::EventReceiver, child: RunId, parent: RunId) {
    let restored: Vec<String> = events
        .drain_pending_snapshot()
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunRestored {
                run_id,
                restored_by,
                ..
            }) if run_id == &child.to_string() => Some(restored_by.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(restored, [parent.to_string()]);
}

fn snapshot_revision(rig: &Rig, run: RunId) -> impl PartialEq + std::fmt::Debug {
    rig.read_db(|db| db.snapshot_bundle(&run.to_string()))
        .unwrap()
        .unwrap()
        .snapshot_revision
}

/// The refusal of a parent's send to `child` on its used allowance.
fn assert_spent_refusal(output: &str, child: RunId) {
    assert!(
        output.contains(&format!(
            "{child} was not continued on the Claude Agent SDK backend: a host summary already \
             continued it once without its user's input"
        )),
        "{output}"
    );
    assert!(output.contains("the message was not recorded"), "{output}");
    assert!(output.contains("Start a new child run"), "{output}");
}

// Given: a finished child whose SDK session ended with it, and its live parent
// When: the parent sends it a message with its `send` tool, later sends it another, and sends a
//       third once that new session is gone too
// Then: the first continues the child in place from one host summary whose new session's first
//       request (B) ends with that message, once; the next request reuses B's input and nothing
//       is run again; the second is served by the same new session with no second summary; the
//       turns completed, so the third is allowed a second summary
#[tokio::test(flavor = "multi_thread")]
async fn finished_child_is_continued_once_by_its_parents_send() {
    const CHILD: &str = "CCCC-8001";
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let (parent, child) = finished_child(&rig, &mut events, "8001", CHILD).await;
    let start = ChildStart::of(&rig, child, CHILD);
    assert!(
        !start.old_lists.is_empty(),
        "the old session listed the tools"
    );
    drop_kept_copy(child);

    let mut later = rig.bus.subscribe();
    let asked = format!("follow-up {}", read_marker("b.txt"));
    let output = parent_tool_send(&rig, &mut events, parent, child, &asked).await;
    assert!(output.starts_with("msg-"), "{output}");
    until_phase(&mut later, child, AgentRunPhase::Done).await;
    sdk::wait_retired().await;

    let requests = requests_of(&rig, CHILD);
    assert_eq!(
        requests.len(),
        start.requests + 2,
        "B and the step after its call"
    );
    let (b, text) = assert_boundary(&rig, child, CHILD, &start, false);
    assert!(text.ends_with(&asked), "{text}");
    assert_eq!(text.matches(&asked).count(), 1, "{text}");
    assert!(!text.contains("結果不明"), "Done proved its turn: {text}");
    let n = &requests[start.requests + 1];
    assert_eq!(host_continuity_broken(&b, n), None);
    assert!(
        reuses_previous_input(&b, n),
        "N reused {} of {} bytes",
        n.cached_bytes,
        b.prompt_bytes
    );
    assert_paired_read(n, "b.txt");
    assert_eq!(read_paths(&rig), ["b.txt"], "only the new call ran");

    let session = binding_of(&rig.copy_of(child).unwrap())["session_id"].clone();
    let mut later = rig.bus.subscribe();
    let output = parent_tool_send(&rig, &mut events, parent, child, "once more").await;
    assert!(output.starts_with("msg-"), "{output}");
    until_phase(&mut later, child, AgentRunPhase::Done).await;
    sdk::wait_retired().await;
    let again = requests_of(&rig, CHILD);
    assert_eq!(again.len(), requests.len() + 1);
    assert_eq!(host_continuity_broken(n, again.last().unwrap()), None);
    assert_eq!(
        binding_of(&rig.copy_of(child).unwrap())["session_id"],
        session,
        "the same session"
    );
    assert_eq!(stored_checkpoints(&rig, child).len(), start.checkpoints + 1);
    assert!(!allowance_used(&rig, child), "its turns completed");

    let start = ChildStart::of(&rig, child, CHILD);
    drop_kept_copy(child);
    let mut later = rig.bus.subscribe();
    let output = parent_tool_send(&rig, &mut events, parent, child, "a third time").await;
    assert!(output.starts_with("msg-"), "{output}");
    until_phase(&mut later, child, AgentRunPhase::Done).await;
    sdk::wait_retired().await;
    assert_eq!(requests_of(&rig, CHILD).len(), start.requests + 1);
    let (_, text) = assert_boundary(&rig, child, CHILD, &start, false);
    assert!(text.ends_with("a third time"), "{text}");
    assert!(!allowance_used(&rig, child));
}

// Given: a finished child with no SDK session, continued by its parent's send, whose new turn
//        makes a tool call
// When: the request with the call's result is answered with a 429, and the parent sends again
// Then: the summary used the allowance up in the snapshot that holds its checkpoint; the failed
//       turn leaves it used, and the second send is refused before anything of it is recorded
#[tokio::test(flavor = "multi_thread")]
async fn a_parents_second_send_is_refused_when_the_first_continuation_completed_no_turn() {
    const CHILD: &str = "CCCC-8007";
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let (parent, child) = finished_child_and_idle_parent(&rig, &mut events, "8007", CHILD).await;
    let start = ChildStart::of(&rig, child, CHILD);
    drop_kept_copy(child);
    assert!(!allowance_used(&rig, child));

    let hold = rig.executed.hold_at(rig.executed.count() + 1);
    let mut later = rig.bus.subscribe();
    let asked = format!("follow-up {}", read_marker("b.txt"));
    let output = parent_tool_send(&rig, &mut events, parent, child, &asked).await;
    assert!(output.starts_with("msg-"), "{output}");
    hold.reached().await;
    assert!(allowance_used(&rig, child), "committed with the checkpoint");
    let (b, text) = observe_boundary(&rig, child, CHILD, &start, false);
    assert!(text.ends_with(&asked), "{text}");

    // The parent waits and the child is inside its call: the next request is the child's.
    rig.mock.rate_limit_response(rig.mock.requests().len() + 1);
    let mut audit = rig.bus.subscribe();
    hold.release();
    until_phase(&mut later, child, AgentRunPhase::Error).await;
    sdk::wait_retired().await;
    let failures: Vec<_> = audit
        .drain_pending_snapshot()
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(event_bus::ProviderEvent::RequestFailed { failure, .. }) => {
                Some(*failure)
            }
            _ => None,
        })
        .collect();
    assert_eq!(failures, [event_bus::ProviderFailureKind::RateLimited]);
    let requests = requests_of(&rig, CHILD);
    assert_eq!(requests.len(), start.requests + 2, "B and the refused step");
    let n = &requests[start.requests + 1];
    assert_eq!(host_continuity_broken(&b, n), None);
    assert!(
        reuses_previous_input(&b, n),
        "N reused {} of {} bytes",
        n.cached_bytes,
        b.prompt_bytes
    );
    assert_paired_read(n, "b.txt");
    assert_eq!(read_paths(&rig), ["b.txt"], "the call ran once");
    assert_eq!(stored(&rig, child).terminal_phase, "Error");
    assert!(allowance_used(&rig, child));
    assert!(!sdk::run_end_pending(&child.to_string()));
    assert_eq!(rig.copy_of(child), None, "no session is recorded");

    let revision = snapshot_revision(&rig, child);
    let checkpoints = stored_checkpoints(&rig, child).len();
    let output = parent_tool_send(&rig, &mut events, parent, child, "try again").await;
    assert_spent_refusal(&output, child);
    assert_eq!(requests_of(&rig, CHILD).len(), start.requests + 2);
    assert_eq!(read_paths(&rig), ["b.txt"]);
    assert_eq!(sdk::pending_of(&child.to_string()).unwrap(), None);
    assert_eq!(snapshot_revision(&rig, child), revision);
    assert_eq!(stored_checkpoints(&rig, child).len(), checkpoints);
}

// Given: a finished child with no SDK session, whose second request and result are cut off by
//        a Stop, and a core restart after it
// When: its parent, resumed by its user's Continue, sends it a message
// Then: the first summary used the allowance up and no turn completed, so the send is refused
//       with that reason, not as an operator stop, and nothing of it is recorded or sent
#[tokio::test(flavor = "multi_thread")]
async fn a_parents_send_after_a_restart_is_refused_by_the_spent_allowance() {
    const CHILD: &str = "CCCC-8015";
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let (parent, child) = finished_child_and_idle_parent(&rig, &mut events, "8015", CHILD).await;
    let start = ChildStart::of(&rig, child, CHILD);
    drop_kept_copy(child);

    let hold = rig.executed.hold_at(rig.executed.count() + 1);
    let asked = format!("follow-up {}", read_marker("b.txt"));
    let output = parent_tool_send(&rig, &mut events, parent, child, &asked).await;
    assert!(output.starts_with("msg-"), "{output}");
    hold.reached().await;
    assert!(allowance_used(&rig, child), "committed with the checkpoint");
    let (_, text) = observe_boundary(&rig, child, CHILD, &start, false);
    assert!(text.ends_with(&asked), "{text}");

    // The parent waits and the child is inside its call: the next request is the child's.
    let next = rig.mock.requests().len() + 1;
    rig.mock.hold_response(next);
    let mut stopped = rig.bus.subscribe();
    hold.release();
    rig.mock.wait_requests(next).await;
    rig.runtime
        .stop(child, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut stopped, child, AgentRunPhase::Stopped).await;
    rig.mock.release();
    sdk::wait_retired().await;
    drop_kept_copy(child);
    let mut stopped = rig.bus.subscribe();
    rig.runtime
        .stop(parent, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut stopped, parent, AgentRunPhase::Stopped).await;
    sdk::wait_retired().await;

    rig.restart_sdk_host();
    let process = rig.next_process(false);
    let mut events = process.bus.subscribe();
    press_continue_on(&process.runtime, parent);
    until_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    assert!(
        allowance_used(&rig, child),
        "the restart gives nothing back"
    );

    let requests = requests_of(&rig, CHILD).len();
    let revision = snapshot_revision(&rig, child);
    let checkpoints = stored_checkpoints(&rig, child).len();
    let output = parent_tool_send_on(
        &process.runtime,
        &rig.mock,
        &mut events,
        parent,
        child,
        "try again",
    )
    .await;
    let spent = format!(
        "{child} was not continued on the Claude Agent SDK backend: a host summary already \
         continued it once without its user's input, and no turn has completed since, so its \
         parent's send does not start another. Nothing was sent and the message was not \
         recorded; no tool was run again. Start a new child run for the remaining work (its \
         history stays readable)."
    );
    assert!(output.contains(&spent), "{output}");
    assert!(!output.contains("stopped by"), "{output}");
    assert_eq!(requests_of(&rig, CHILD).len(), requests);
    assert_eq!(read_paths(&rig), ["b.txt"], "nothing ran again");
    assert_eq!(sdk::pending_of(&child.to_string()).unwrap(), None);
    assert_eq!(snapshot_revision(&rig, child), revision);
    assert_eq!(stored_checkpoints(&rig, child).len(), checkpoints);
}

// Given: a finished child whose saved record was left in Error with an input no reply followed
// When: its parent sends it a message with its `send` tool
// Then: it continues in place from one host summary that says whose the inputs are, marks them
//       once as a possible duplicate and ends with the message; no call ran before it and the
//       next request reuses B's input
#[tokio::test(flavor = "multi_thread")]
async fn a_child_left_in_error_is_continued_as_a_possible_duplicate() {
    const CHILD: &str = "CCCC-8013";
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let (parent, child) = finished_child_and_idle_parent(&rig, &mut events, "8013", CHILD).await;
    let mut record = stored(&rig, child);
    let mut messages: Vec<Value> = serde_json::from_str(&record.messages_json).unwrap();
    messages.push(json!({"role":"user","content":[{"type":"text","text":"UNANSWERED-INPUT"}]}));
    record.messages_json = serde_json::to_string(&messages).unwrap();
    record.terminal_phase = "Error".into();
    rig.db
        .as_ref()
        .unwrap()
        .handle()
        .upsert_run_context(&record)
        .unwrap();
    let start = ChildStart::of(&rig, child, CHILD);
    drop_kept_copy(child);

    let mut later = rig.bus.subscribe();
    let asked = format!("after the error {}", read_marker("b.txt"));
    let output = parent_tool_send(&rig, &mut events, parent, child, &asked).await;
    assert!(output.starts_with("msg-"), "{output}");
    until_phase(&mut later, child, AgentRunPhase::Done).await;
    sdk::wait_retired().await;

    let requests = requests_of(&rig, CHILD);
    assert_eq!(requests.len(), start.requests + 2);
    let (b, text) = assert_boundary(&rig, child, CHILD, &start, true);
    assert_eq!(text.matches("結果不明").count(), 1, "{text}");
    assert!(
        text.find(NOT_FROM_USER_NOTICE) < text.find("結果不明"),
        "{text}"
    );
    assert_eq!(text.matches("UNANSWERED-INPUT").count(), 1, "{text}");
    assert!(text.ends_with(&asked), "{text}");
    let n = &requests[start.requests + 1];
    assert_eq!(host_continuity_broken(&b, n), None);
    assert!(
        reuses_previous_input(&b, n),
        "N reused {} of {} bytes",
        n.cached_bytes,
        b.prompt_bytes
    );
    assert_paired_read(n, "b.txt");
    assert_eq!(read_paths(&rig), ["b.txt"], "only the new call ran");
}

// Given: an interactive child stopped while its tool call runs, and its parent, resumed by its
//        user's Continue
// When: the parent sends it a message, and two more after it
// Then: it continues from one host summary that says once that the call's outcome is unknown and
//       marks the inputs once as a possible duplicate; the call is not run again, and the
//       following requests reuse B's input
#[tokio::test(flavor = "multi_thread")]
async fn a_child_stopped_inside_a_call_is_continued_without_running_it_again() {
    const CHILD: &str = "CCCC-8014";
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let parent = parent_chat(&rig, &mut events, "8014").await;
    let mut child_events = rig.bus.subscribe();
    let child = rig
        .runtime
        .delegate_background_as_child(
            parent,
            Role::Worker,
            purpose(CHILD),
            runtime::RunConfig {
                interactive: true,
                keep_alive: true,
                ..child_config()
            },
        )
        .unwrap();
    until_phase(&mut child_events, child, AgentRunPhase::Waiting).await;

    let hold = rig.executed.hold_at(rig.executed.count() + 1);
    let read = format!("read it {}", read_marker("a.txt"));
    let output = parent_tool_send(&rig, &mut events, parent, child, &read).await;
    assert!(output.starts_with("msg-"), "{output}");
    hold.reached().await;
    rig.runtime
        .stop(child, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut child_events, child, AgentRunPhase::Stopped).await;
    hold.release();
    let descriptor: runtime::restore::RunRestoreDescriptor =
        serde_json::from_str(&stored(&rig, child).config_json).unwrap();
    let [call] = descriptor.interrupted_tool_calls.as_slice() else {
        panic!(
            "one interrupted call: {:?}",
            descriptor.interrupted_tool_calls
        );
    };
    sdk::wait_retired().await;
    drop_kept_copy(child);
    // The operator stop of the child holds until its root is explicitly resumed.
    let mut stopped = rig.bus.subscribe();
    rig.runtime
        .stop(parent, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut stopped, parent, AgentRunPhase::Stopped).await;
    sdk::wait_retired().await;
    let mut events = rig.bus.subscribe();
    press_continue_on(&rig.runtime, parent);
    until_phase(&mut events, parent, AgentRunPhase::Waiting).await;

    let start = ChildStart::of(&rig, child, CHILD);
    let executed = rig.executed.count();
    let mut later = rig.bus.subscribe();
    let output = parent_tool_send(&rig, &mut events, parent, child, "after the stop").await;
    assert!(output.starts_with("msg-"), "{output}");
    until_phase(&mut later, child, AgentRunPhase::Waiting).await;
    assert_eq!(requests_of(&rig, CHILD).len(), start.requests + 1);
    let (b, text) = assert_boundary(&rig, child, CHILD, &start, true);
    assert_eq!(
        text.matches("ToolExecutionOutcomeUnknown").count(),
        1,
        "{text}"
    );
    let notice = format!(r#"{{"call_id":"{}","tool_name":"read"}}"#, call.call_id);
    assert_eq!(text.matches(&notice).count(), 1, "{text}");
    assert_eq!(text.matches("直前の要求（結果不明").count(), 1, "{text}");
    assert!(text.ends_with("after the stop"), "{text}");
    assert_eq!(rig.executed.count(), executed, "no call ran again");

    let again = format!("once more {}", read_marker("b.txt"));
    rig.runtime
        .send_agent_message(parent, child, AgentMessageKind::Send, &again, None)
        .unwrap();
    until_phase(&mut later, child, AgentRunPhase::Waiting).await;
    let requests = requests_of(&rig, CHILD);
    let n = &requests[start.requests + 1];
    assert_eq!(host_continuity_broken(&b, n), None);
    assert!(
        reuses_previous_input(&b, n),
        "N reused {} of {} bytes",
        n.cached_bytes,
        b.prompt_bytes
    );
    assert_paired_read(requests.last().unwrap(), "b.txt");
    assert_eq!(rig.executed.count(), executed + 1, "only the new call ran");
    rig.runtime
        .stop(child, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut later, child, AgentRunPhase::Stopped).await;
}

// Given: a stopped interactive child whose call completed, its record marking that batch as
//        restored without proof, or saved again unchanged, and its parent resumed by Continue
// When: the parent sends it a message, and another after it
// Then: it continues from one host summary that records the call with its result, which is not
//       run again; only the marked one says once that the request may have been processed; the
//       following request reuses B's input
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_child_with_an_unproven_batch_mark_is_continued_as_a_possible_duplicate() {
    const CHILD: &str = "CCCC-8021";
    for marked in [false, true] {
        let rig = Rig::start_observing_mcp().await.with_storage();
        let mut events = rig.bus.subscribe();
        let parent = parent_chat(&rig, &mut events, "8021").await;
        let mut child_events = rig.bus.subscribe();
        let child = rig
            .runtime
            .delegate_background_as_child(
                parent,
                Role::Worker,
                purpose(CHILD),
                runtime::RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..child_config()
                },
            )
            .unwrap();
        until_phase(&mut child_events, child, AgentRunPhase::Waiting).await;

        let read = format!("read it {}", read_marker("a.txt"));
        let output = parent_tool_send(&rig, &mut events, parent, child, &read).await;
        assert!(output.starts_with("msg-"), "{output}");
        until_phase(&mut child_events, child, AgentRunPhase::Waiting).await;
        rig.runtime
            .stop(child, runtime::StopScope::SelfOnly)
            .unwrap();
        until_phase(&mut child_events, child, AgentRunPhase::Stopped).await;
        sdk::wait_retired().await;
        drop_kept_copy(child);
        // The operator stop of the child holds until its root is explicitly resumed.
        let mut stopped = rig.bus.subscribe();
        rig.runtime
            .stop(parent, runtime::StopScope::SelfOnly)
            .unwrap();
        until_phase(&mut stopped, parent, AgentRunPhase::Stopped).await;
        sdk::wait_retired().await;
        let mut events = rig.bus.subscribe();
        press_continue_on(&rig.runtime, parent);
        until_phase(&mut events, parent, AgentRunPhase::Waiting).await;

        resave_with_batch_mark(&rig, child, marked);
        let start = ChildStart::of(&rig, child, CHILD);
        let calls = wire_calls(&stored_messages(&rig, child));
        let executed = rig.executed.count();
        let mut later = rig.bus.subscribe();
        let output = parent_tool_send(&rig, &mut events, parent, child, "after the stop").await;
        assert!(output.starts_with("msg-"), "{output}");
        until_phase(&mut later, child, AgentRunPhase::Waiting).await;
        assert_eq!(requests_of(&rig, CHILD).len(), start.requests + 1);
        let (b, text) = assert_boundary(&rig, child, CHILD, &start, marked);
        assert_eq!(
            text.matches("直前の要求（結果不明").count(),
            usize::from(marked),
            "{text}"
        );
        assert_eq!(
            text.matches("ToolExecutionOutcomeUnknown").count(),
            0,
            "the old call completed: {text}"
        );
        assert_calls_recorded(&text, &calls);
        assert!(text.ends_with("after the stop"), "{text}");
        assert_eq!(rig.executed.count(), executed, "no call ran again");

        let again = format!("once more {}", read_marker("b.txt"));
        rig.runtime
            .send_agent_message(parent, child, AgentMessageKind::Send, &again, None)
            .unwrap();
        until_phase(&mut later, child, AgentRunPhase::Waiting).await;
        let requests = requests_of(&rig, CHILD);
        let n = &requests[start.requests + 1];
        assert_eq!(host_continuity_broken(&b, n), None);
        assert!(
            reuses_previous_input(&b, n),
            "N reused {} of {} bytes",
            n.cached_bytes,
            b.prompt_bytes
        );
        assert_paired_read(requests.last().unwrap(), "b.txt");
        assert_eq!(rig.executed.count(), executed + 1, "only the new call ran");
        assert_eq!(
            read_paths(&rig),
            ["a.txt", "b.txt"],
            "the old call ran once"
        );
        rig.runtime
            .stop(child, runtime::StopScope::SelfOnly)
            .unwrap();
        until_phase(&mut later, child, AgentRunPhase::Stopped).await;
        rig.runtime
            .stop(parent, runtime::StopScope::SelfOnly)
            .unwrap();
        until_phase(&mut later, parent, AgentRunPhase::Stopped).await;
        rig.settle().await;
        sdk::wait_retired().await;
    }
}

// Given: a child whose first SDK request was refused, so no answer to it was adopted and no
//        session is recorded
// When: its parent sends it a message
// Then: the send is refused as a first request that cannot be proven, and nothing is recorded or
//       sent
#[tokio::test(flavor = "multi_thread")]
async fn a_child_with_no_proven_first_request_is_not_continued() {
    const CHILD: &str = "CCCC-8017";
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let parent = parent_chat(&rig, &mut events, "8017").await;
    rig.mock.rate_limit_response(rig.mock.requests().len() + 1);
    let child = rig
        .runtime
        .delegate_background_as_child(parent, Role::Worker, purpose(CHILD), child_config())
        .unwrap();
    assert_eq!(rig.finish(child).await, AgentRunPhase::Error);
    until_phase(&mut events, parent, AgentRunPhase::Running).await;
    until_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    sdk::wait_retired().await;
    let requests = requests_of(&rig, CHILD).len();
    let revision = snapshot_revision(&rig, child);

    let output = parent_tool_send(&rig, &mut events, parent, child, "carry on").await;
    assert!(
        output.contains("finished before its first SDK request was answered"),
        "{output}"
    );
    assert_eq!(requests_of(&rig, CHILD).len(), requests);
    assert_eq!(sdk::pending_of(&child.to_string()).unwrap(), None);
    assert_eq!(snapshot_revision(&rig, child), revision);
}

#[cfg(feature = "recovery-test-support")]
mod allowance_of_a_failed_commit {
    use super::*;

    fn sql(rig: &Rig, statements: &str) {
        rusqlite::Connection::open(rig.dir.path().join("sdk-e2e.db"))
            .unwrap()
            .execute_batch(statements)
            .unwrap();
    }

    /// Where the save of the continuation's summary fails.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Fails {
        /// The checkpoint itself is not written.
        BeforeTheCommit,
        /// The checkpoint is written, the host's intent right after it is not.
        AfterTheCommit,
        /// Also the end of the failed run is not written.
        AfterTheCommitAndAtTheEnd,
    }

    // Given: a finished child with no SDK session, continued by its parent's send
    // When: saving the summary fails before or after its checkpoint is committed
    // Then: only a failure before the commit gives the allowance back; after it the allowance
    //       stays used in the committed record, whether or not the run's end is saved, and the
    //       parent's next send to the ended child is refused
    async fn the_allowance_follows_the_commit(fails: Fails, identifier: &str, tag: &str) {
        let rig = Rig::start_observing_mcp().await.with_storage();
        let mut events = rig.bus.subscribe();
        let (parent, child) =
            finished_child_and_idle_parent(&rig, &mut events, tag, identifier).await;
        let start = ChildStart::of(&rig, child, identifier);
        drop_kept_copy(child);
        match fails {
            Fails::BeforeTheCommit => sql(
                &rig,
                &format!(
                    "CREATE TRIGGER reject_checkpoint BEFORE UPDATE ON run_contexts \
                     WHEN NEW.run_id = '{child}' AND NEW.checkpoints_json <> '[]' \
                     BEGIN SELECT RAISE(ABORT, 'checkpoint rejected'); END;"
                ),
            ),
            Fails::AfterTheCommit | Fails::AfterTheCommitAndAtTheEnd => rig
                .runtime
                .arm_save_fault_after_checkpoint_commit_for_tests(child, start.checkpoints + 1),
        }
        if fails == Fails::AfterTheCommitAndAtTheEnd {
            sql(
                &rig,
                &format!(
                    "CREATE TRIGGER reject_terminal BEFORE UPDATE ON run_contexts \
                     WHEN OLD.run_id = '{child}' AND OLD.terminal_phase = 'Checkpoint' \
                     AND NEW.terminal_phase = 'Error' \
                     BEGIN SELECT RAISE(ABORT, 'terminal save rejected'); END;"
                ),
            );
        }

        let mut later = rig.bus.subscribe();
        let output = parent_tool_send(&rig, &mut events, parent, child, "carry on").await;
        assert!(output.starts_with("msg-"), "{output}");
        until_phase(&mut later, child, AgentRunPhase::Error).await;
        sdk::wait_retired().await;

        assert_eq!(requests_of(&rig, identifier).len(), start.requests);
        assert_eq!(allowance_used(&rig, child), fails != Fails::BeforeTheCommit);
        match fails {
            Fails::BeforeTheCommit => {
                assert_eq!(stored_checkpoints(&rig, child).len(), start.checkpoints);
            }
            Fails::AfterTheCommit => {
                assert_eq!(stored(&rig, child).terminal_phase, "Error");
                let output = parent_tool_send(&rig, &mut events, parent, child, "again").await;
                assert_spent_refusal(&output, child);
                assert_eq!(requests_of(&rig, identifier).len(), start.requests);
            }
            Fails::AfterTheCommitAndAtTheEnd => {
                assert_eq!(stored(&rig, child).terminal_phase, "Checkpoint");
                assert_eq!(stored_checkpoints(&rig, child).len(), start.checkpoints + 1);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_summary_that_was_not_committed_uses_nothing() {
        the_allowance_follows_the_commit(Fails::BeforeTheCommit, "CCCC-8010", "8010").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_committed_summary_stays_used_when_the_intent_save_fails() {
        the_allowance_follows_the_commit(Fails::AfterTheCommit, "CCCC-8011", "8011").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_committed_summary_stays_used_when_the_end_is_not_saved() {
        the_allowance_follows_the_commit(Fails::AfterTheCommitAndAtTheEnd, "CCCC-8012", "8012")
            .await;
    }
}

/// The request holds one call, the read of `path`, and the one result that names its ID.
pub(super) fn assert_paired_read(request: &Recorded, path: &str) {
    let blocks: Vec<&Value> = request.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .collect();
    let of = |kind: &str| -> Vec<&&Value> {
        blocks
            .iter()
            .filter(|block| block["type"] == kind)
            .collect()
    };
    let ([call], [result]) = (&of("tool_use")[..], &of("tool_result")[..]) else {
        panic!("one call and one result: {blocks:?}");
    };
    assert_eq!(call["input"]["path"], path);
    assert_eq!(result["tool_use_id"], call["id"]);
    assert!(
        result["content"]
            .to_string()
            .contains(&format!("contents of {path}")),
        "{result}"
    );
}

fn read_paths(rig: &Rig) -> Vec<String> {
    rig.executed
        .calls()
        .iter()
        .map(|(_, input)| input["path"].as_str().unwrap_or_default().to_owned())
        .collect()
}

// Given: an interactive child that ended in Error (its tool budget) while a batch was open
// When: its parent sends it a message with its `send` tool, and then another while it is live
// Then: it continues in place from one host summary that records the earlier call, marks the new
//       input once as a possible duplicate and ends with it; the next request reuses B's input
#[tokio::test(flavor = "multi_thread")]
async fn finished_child_that_errored_is_continued_with_a_possible_duplicate_mark() {
    const CHILD: &str = "CCCC-8002";
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let parent = parent_chat(&rig, &mut events, "8002").await;
    let mut child_events = rig.bus.subscribe();
    let child = rig
        .runtime
        .delegate_background_as_child(
            parent,
            Role::Worker,
            purpose(CHILD),
            runtime::RunConfig {
                interactive: true,
                keep_alive: true,
                budget: BudgetSettings {
                    max_tool_calls: ResourceLimit::Bounded(2),
                    ..Default::default()
                },
                ..child_config()
            },
        )
        .unwrap();
    until_phase(&mut child_events, child, AgentRunPhase::Waiting).await;
    let read = format!("read it {}", read_marker("a.txt"));
    for (input, phase) in [
        ("an answered input", AgentRunPhase::Waiting),
        (read.as_str(), AgentRunPhase::Waiting),
        (read.as_str(), AgentRunPhase::Error),
    ] {
        rig.runtime
            .send_agent_message(parent, child, AgentMessageKind::Send, input, None)
            .unwrap();
        until_phase(&mut child_events, child, phase).await;
    }
    sdk::wait_retired().await;
    let start = ChildStart::of(&rig, child, CHILD);
    let calls = wire_calls(&stored_messages(&rig, child));
    let executed = rig.executed.count();
    drop_kept_copy(child);

    let mut later = rig.bus.subscribe();
    let output = parent_tool_send(&rig, &mut events, parent, child, "after the error").await;
    assert!(output.starts_with("msg-"), "{output}");
    until_phase(&mut later, child, AgentRunPhase::Waiting).await;
    assert_eq!(requests_of(&rig, CHILD).len(), start.requests + 1);
    let (b, text) = assert_boundary(&rig, child, CHILD, &start, true);
    assert_eq!(text.matches("結果不明").count(), 1, "{text}");
    assert!(text.contains("以前の入力"), "{text}");
    assert!(text.ends_with("after the error"), "{text}");
    assert_eq!(
        occurrences(std::slice::from_ref(&text), "after the error"),
        1,
        "{text}"
    );
    assert_calls_recorded(&text, &calls);
    assert_eq!(rig.executed.count(), executed, "no call ran again");

    rig.runtime
        .send_agent_message(parent, child, AgentMessageKind::Send, "one more", None)
        .unwrap();
    until_phase(&mut later, child, AgentRunPhase::Waiting).await;
    let n = requests_of(&rig, CHILD).pop().unwrap();
    assert_eq!(host_continuity_broken(&b, &n), None);
    assert!(
        reuses_previous_input(&b, &n),
        "N reused {} of {} bytes",
        n.cached_bytes,
        b.prompt_bytes
    );
    rig.runtime
        .stop(child, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut later, child, AgentRunPhase::Stopped).await;
}

// Given: a finished child whose old session's stop cannot be confirmed (no launch record)
// When: a sibling sends it a message, its parent sends it two, and the record comes back before
//       the parent sends a third
// Then: the sibling is denied; each of the parent's two is refused in the tool output with why
//       and how to go on, leaving no mark, no launch and no request; the third continues the
//       child once and only the third reaches the model
#[tokio::test(flavor = "multi_thread")]
async fn finished_child_is_not_continued_while_its_stop_is_unconfirmed() {
    const CHILD: &str = "CCCC-8003";
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let (parent, child) = finished_child(&rig, &mut events, "8003", CHILD).await;
    let sibling = rig
        .runtime
        .delegate_background_as_child(parent, Role::Worker, purpose("SSSS-8003"), child_config())
        .unwrap();
    assert_eq!(rig.finish(sibling).await, AgentRunPhase::Done);
    sdk::wait_retired().await;
    let start = ChildStart::of(&rig, child, CHILD);
    let dir = drop_kept_copy(child);
    let denied =
        rig.runtime
            .send_agent_message(sibling, child, AgentMessageKind::Send, "not yours", None);
    assert!(
        matches!(denied, Err(RuntimeError::MessageDenied { .. })),
        "{denied:?}"
    );
    let launch = std::fs::read(dir.join("launch.json")).unwrap();
    std::fs::remove_file(dir.join("launch.json")).unwrap();
    let launched = rig.ledger.child_stats().registered;

    for text in ["first message", "second message"] {
        let output = parent_tool_send(&rig, &mut events, parent, child, text).await;
        assert!(output.contains("cause=not_recorded"), "{output}");
        assert!(
            output.contains("Send it again from this parent"),
            "{output}"
        );
        assert!(!output.contains("Continue"), "{output}");
    }
    assert_eq!(sdk::pending_of(&child.to_string()).unwrap(), None);
    assert_eq!(requests_of(&rig, CHILD).len(), start.requests);
    assert_eq!(rig.ledger.child_stats().registered, launched);
    let record = stored(&rig, child);
    assert_eq!(record.terminal_phase, "Done");
    assert!(record.restorable, "nothing consumed the snapshot");

    std::fs::write(dir.join("launch.json"), launch).unwrap();
    let mut later = rig.bus.subscribe();
    let mut audit = rig.bus.subscribe();
    let output = parent_tool_send(&rig, &mut events, parent, child, "third message").await;
    assert!(output.starts_with("msg-"), "{output}");
    until_phase(&mut later, child, AgentRunPhase::Done).await;
    sdk::wait_retired().await;
    assert_eq!(requests_of(&rig, CHILD).len(), start.requests + 1);
    let (_, text) = assert_boundary(&rig, child, CHILD, &start, false);
    assert!(text.ends_with("third message"), "{text}");
    assert!(
        !text.contains("first message") && !text.contains("second message"),
        "{text}"
    );
    assert_restored_by(&mut audit, child, parent);
}

#[cfg(feature = "recovery-test-support")]
mod held_messages_of_grandchildren {
    use super::*;

    /// What a grandchild sends to its finished parent.
    #[derive(Clone, Copy)]
    enum Grandchild {
        /// An interactive grandchild's own message.
        Report,
        /// The completion notice of a grandchild that finishes.
        Completion,
    }

    // Given: a finished child with no SDK session, and a grandchild whose message is held for it
    // When: the runtime has tried to wake the child for it, and then the child's parent sends
    // Then: the wake leaves no mark, launch or request; the parent's send continues the child
    //       once, with both the parent's message and the held one, once each
    async fn held_message_does_not_wake(kind: Grandchild, identifier: &str, tag: &str) {
        let rig = Rig::start_observing_mcp().await.with_storage();
        let mut events = rig.bus.subscribe();
        let (parent, child) = finished_child(&rig, &mut events, tag, identifier).await;
        let start = ChildStart::of(&rig, child, identifier);
        let dir = drop_kept_copy(child);
        let launch = std::fs::read(dir.join("launch.json")).unwrap();
        let mut audit = rig.bus.subscribe();
        let mut grandchild_events = rig.bus.subscribe();
        let grandchild = rig
            .runtime
            .delegate_background_as_child(
                child,
                Role::Worker,
                purpose(&format!("GGGG-{tag}")),
                runtime::RunConfig {
                    interactive: matches!(kind, Grandchild::Report),
                    keep_alive: matches!(kind, Grandchild::Report),
                    ..child_config()
                },
            )
            .unwrap();
        let held = match kind {
            Grandchild::Report => {
                until_phase(&mut grandchild_events, grandchild, AgentRunPhase::Waiting).await;
                rig.runtime
                    .send_agent_message(
                        grandchild,
                        child,
                        AgentMessageKind::Send,
                        "GREPORT-1",
                        None,
                    )
                    .unwrap();
                "GREPORT-1".to_owned()
            }
            Grandchild::Completion => {
                assert_eq!(rig.finish(grandchild).await, AgentRunPhase::Done);
                format!("from={grandchild}")
            }
        };
        rig.runtime.subagent_wake_attempts_reach(child, 1).await;
        let record = stored(&rig, child);
        assert_eq!(record.terminal_phase, "Done");
        assert!(record.restorable, "nothing consumed the snapshot");
        assert!(!dir.join("intent.json").exists() && !dir.join("binding.json").exists());
        assert_eq!(std::fs::read(dir.join("launch.json")).unwrap(), launch);
        assert_eq!(requests_of(&rig, identifier).len(), start.requests);
        assert!(
            !audit.drain_pending_snapshot().iter().any(|event| matches!(
                &event.kind,
                EventKind::Lifecycle(LifecycleEvent::AgentRunRestored { run_id, .. })
                    if run_id == &child.to_string()
            )),
            "the wake restored nothing"
        );

        let mut later = rig.bus.subscribe();
        let output = parent_tool_send(&rig, &mut events, parent, child, "PARENT-ASKS").await;
        assert!(output.starts_with("msg-"), "{output}");
        until_phase(&mut later, child, AgentRunPhase::Done).await;
        sdk::wait_retired().await;
        assert_restored_by(&mut audit, child, parent);
        let after = requests_of(&rig, identifier).split_off(start.requests);
        let (b, text) = assert_boundary(&rig, child, identifier, &start, false);
        assert_eq!(b.message_count, 1);
        assert_eq!(text.matches("PARENT-ASKS").count(), 1, "{text}");
        let last = serde_json::to_string(&after.last().unwrap().body["messages"]).unwrap();
        assert_eq!(last.matches(&held).count(), 1, "{last}");
        rig.runtime
            .stop(grandchild, runtime::StopScope::SelfOnly)
            .ok();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn finished_child_is_not_woken_by_a_grandchilds_report() {
        held_message_does_not_wake(Grandchild::Report, "CCCC-8005", "8005").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn finished_child_is_not_woken_by_a_grandchilds_completion() {
        held_message_does_not_wake(Grandchild::Completion, "CCCC-8006", "8006").await;
    }
}
