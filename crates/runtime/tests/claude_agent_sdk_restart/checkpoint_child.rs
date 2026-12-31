//! ADR 0048 case (2), widened to a child: an SDK child saved mid-run and brought up by a core that
//! activates nothing, continued by its parent's own `send`. The session is resumed as it stands
//! where that is possible; where the restart intent proves a tool batch was applied and never
//! returned to the session, one host summary continues it on a new session; otherwise the child is
//! refused and its parent is told why.
use super::completed_batch::approve;
use super::unactivated_batch::{
    error_reason_of, new_core, stop_cleanly, stop_cleanly_as, stored_intent,
};
use super::*;
use claude_agent_sdk_support::no_boundary::{allowance_used, stored};
use event_bus::{AgentMessageKind, CompactionEvent, EventKind, LifecycleEvent};
use providers::provider::claude_agent_sdk::{STOP_UNCONFIRMED_TAG, current_refusal};
use stop_continue::drop_the_launch_record;

/// What tells the parent's requests apart from its child's at the mock.
const PARENT: &str = "PPPP-9001";
const CHILD: &str = "CCCC-9001";
const GOAL: &str = r#"CCCC-9001 go [call-tool:read:{"path":"a.txt"}]"#;
const MESSAGE: &str = "go on";

/// A child that ends by itself after its turn.
fn finishing_config() -> RunConfig {
    RunConfig {
        interactive: false,
        keep_alive: false,
        ..run_config()
    }
}

/// A parent and its child, stopped cleanly and brought up by a new core that activates nothing.
struct Stopped {
    rig: Rig,
    parent: RunId,
    child: RunId,
    /// The child's call, run once before the stop.
    call: String,
    old_session: String,
    old_copy: std::path::PathBuf,
    process: Process,
    /// The parent's turns are followed here.
    events: event_bus::EventReceiver,
    audit: event_bus::EventReceiver,
}

/// The parent, idle, and its child held for the approval of the `read` it called.
struct Held {
    rig: Rig,
    parent: RunId,
    child: RunId,
    call: String,
    old_session: String,
    old_copy: std::path::PathBuf,
    registry: Arc<sandbox::approval::ApprovalRegistry>,
}

async fn held_child() -> Held {
    let mut registry = None;
    let rig = Rig::start_observing_mcp_with(gate_on_read(&mut registry))
        .await
        .with_storage();
    let registry = registry.unwrap();
    let mut events = rig.bus.subscribe();
    let parent = rig.chat_as(
        Role::Orchestrator,
        THREAD,
        &format!("{PARENT} opening. coordinate the work"),
    );
    until_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    let mut asked = rig.bus.subscribe();
    let child = rig
        .runtime
        .delegate_background_as_child(parent, Role::Worker, GOAL, finishing_config())
        .unwrap();
    until_approval(&mut asked).await;
    let old_copy = rig.copy_of(child).expect("the child has a copy");
    let binding = binding_of(&old_copy);
    Held {
        call: binding["pending"][0].as_str().unwrap().to_owned(),
        old_session: binding["session_id"].as_str().unwrap().to_owned(),
        old_copy,
        rig,
        parent,
        child,
        registry,
    }
}

/// Both stopped cleanly while the child's call finishes, so that the child stops right after
/// applying the batch; `edit` changes what the stop left, and the new core ships another `read`
/// schema when `changed_read`.
async fn stopped_child(changed_read: bool, edit: impl FnOnce(&Held)) -> Stopped {
    let held = held_child().await;
    let approvals = held.rig.bus.subscribe();
    stop_cleanly(
        &held.rig,
        &held.rig.runtime,
        &[held.parent, held.child],
        || approve(&held.registry, 1, approvals),
    )
    .await;
    assert_eq!(
        stored_intent(&held.rig, held.child)["checkpoint"]["boundary"],
        "tools_applied"
    );
    assert_eq!(held.rig.executed.count(), 1, "the call ran once");
    edit(&held);
    let Held {
        mut rig,
        parent,
        child,
        call,
        old_session,
        old_copy,
        ..
    } = held;
    let process = new_core(&mut rig, changed_read);
    let (events, audit) = (process.bus.subscribe(), process.bus.subscribe());
    Stopped {
        rig,
        parent,
        child,
        call,
        old_session,
        old_copy,
        process,
        events,
        audit,
    }
}

/// The parent, continued by its user and idle again, so that it can be asked to send.
async fn resume_parent(stopped: &mut Stopped) {
    stopped
        .process
        .runtime
        .continue_goal_with_model_update(
            stopped.parent,
            "resume the coordination".into(),
            run_config(),
            runtime::ModelPreferenceUpdate::Keep,
        )
        .unwrap();
    until_phase(&mut stopped.events, stopped.parent, AgentRunPhase::Waiting).await;
}

/// The parent's model calls its own `send` to the child; returns what the tool returned.
async fn send(stopped: &mut Stopped, text: &str) -> String {
    parent_tool_send_on(
        &stopped.process.runtime,
        &stopped.rig.mock,
        &mut stopped.events,
        stopped.parent,
        stopped.child,
        text,
    )
    .await
}

/// The parent's model calls its own `run_output` for the child; returns what the tool returned.
async fn run_output(stopped: &mut Stopped) -> String {
    let before = stopped.rig.mock.requests().len();
    let args = json!({"run_id": stopped.child.to_string()});
    stopped
        .process
        .runtime
        .send_message(
            stopped.parent,
            format!("look [call-tool:run_output:{args}]"),
        )
        .unwrap();
    loop {
        until_phase(&mut stopped.events, stopped.parent, AgentRunPhase::Waiting).await;
        let requests = stopped.rig.mock.requests();
        let shown = requests[before..].iter().rev().find_map(|request| {
            request
                .tool_results
                .iter()
                .rev()
                .find(|result| result.text.contains("continuation_blocked"))
                .map(|result| result.text.clone())
        });
        if let Some(shown) = shown {
            return shown;
        }
    }
}

fn child_requests(rig: &Rig) -> Vec<Recorded> {
    rig.mock
        .requests()
        .into_iter()
        .filter(|request| {
            let messages = request.body["messages"].to_string();
            messages.contains(CHILD) && !messages.contains(PARENT)
        })
        .collect()
}

/// Waits for the child's completion notice in a request of the parent's model and returns its
/// body. Only the notice carries the child as its sender: the parent's own `send` arguments name
/// the child too, and do not count.
async fn until_parent_told(stopped: &mut Stopped) -> String {
    let header = format!(" from={} kind=send]\n", stopped.child);
    loop {
        let told = stopped.rig.mock.requests().iter().find_map(|request| {
            let messages = request.body["messages"].as_array()?;
            if !request.body["messages"].to_string().contains(PARENT) {
                return None;
            }
            messages
                .iter()
                .flat_map(|message| message["content"].as_array().into_iter().flatten())
                .filter_map(|block| block["text"].as_str())
                .find_map(|text| text.split_once(&header).map(|(_, body)| body.to_owned()))
        });
        if let Some(body) = told {
            return body;
        }
        until_phase(&mut stopped.events, stopped.parent, AgentRunPhase::Waiting).await;
    }
}

fn child_compactions(audit: &mut event_bus::EventReceiver, child: RunId) -> usize {
    let (seen, lag) = audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    seen.iter()
        .filter(|event| {
            matches!(
                &event.kind,
                EventKind::Compaction(CompactionEvent::Compacted { run_id, .. })
                    if *run_id == child.to_string()
            )
        })
        .count()
}

/// The one text of the child's stored history that delivered `text` to it.
fn delivered(stopped: &Stopped, text: &str) -> String {
    let ending = format!("\n{text}");
    let mut found: Vec<String> = stored_messages(stopped.rig.dir.path(), stopped.child)
        .iter()
        .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
        .filter_map(|block| block["text"].as_str().map(str::to_owned))
        .filter(|block| block.starts_with('[') && block.ends_with(&ending))
        .collect();
    assert_eq!(found.len(), 1, "{text}: {found:?}");
    found.remove(0)
}

/// What the host's input of the boundary's first request holds: the goal, then the checkpoint over
/// the one stored call at its stored place with `input`, the message that woke the child.
fn projected(stopped: &Stopped, input: String) -> Vec<providers::Message> {
    let (call, child) = (&stopped.call, stopped.child);
    let position = stored_messages(stopped.rig.dir.path(), child)
        .iter()
        .filter(|message| message["role"] != "system")
        .position(|message| {
            message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|block| block["type"] == "tool_result" && block["tool_call_id"] == **call)
        })
        .expect("the history holds the call's result");
    let user = |texts: Vec<String>| providers::Message {
        role: providers::Role::User,
        content: texts
            .into_iter()
            .map(|text| providers::ContentBlock::Text { text })
            .collect(),
    };
    let checkpoint = format!(
        "[COMPACTION CHECKPOINT ckpt-{child}-0]\n{NOTICE}\n## 完了済み結果（1 件）\n\
         ### 1/1 呼出し=\"{call}\" 名前=\"read\" 結果=completed 対象={{\"path\":\"a.txt\"}} 原本=history_read(source=self, offset={position})\n\
         > contents of a.txt\n"
    );
    vec![user(vec![GOAL.to_owned()]), user(vec![checkpoint, input])]
}

fn conversation(input: &runtime::quiesce::ProviderInput) -> Vec<providers::Message> {
    input
        .request
        .messages
        .iter()
        .filter(|message| message.role != providers::Role::System)
        .cloned()
        .collect()
}

fn instructions(input: &runtime::quiesce::ProviderInput) -> Vec<String> {
    vec![
        input
            .request
            .messages
            .iter()
            .filter(|message| message.role == providers::Role::System)
            .flat_map(|message| &message.content)
            .map(|block| match block {
                providers::ContentBlock::Text { text } => text.as_str(),
                other => panic!("a system message holds only text: {other:?}"),
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
    ]
}

/// The new session of the child's boundary, checked against the record of the old one.
fn assert_new_session(stopped: &Stopped) -> String {
    let copy = stopped
        .rig
        .copy_of(stopped.child)
        .expect("the child's copy");
    let binding = binding_of(&copy);
    let session = binding["session_id"].as_str().unwrap().to_owned();
    assert_ne!(session, stopped.old_session, "a new session");
    let transition = &binding["transition"];
    assert_eq!(transition["method"], "host_summary");
    assert_eq!(transition["replaced"], stopped.old_session);
    assert_eq!(
        transition["checkpoint"],
        format!("ckpt-{}-0", stopped.child)
    );
    assert_eq!(
        transition["reasons"],
        json!(["unactivated", "completed_batch", "compaction"])
    );
    assert_eq!(transition["finding"], "completed_batch:tools_applied");
    session
}

/// The boundary's own checks against the new session, apart from the wire continuity of its
/// requests: the child keeps its logical affinity, the new session's CLI listed exactly the
/// current tools, and B's call reaches N paired with its result.
fn assert_boundary(
    stopped: &Stopped,
    host_b: &runtime::quiesce::ProviderInput,
    n: &Recorded,
) -> String {
    assert_eq!(
        host_b.affinity_key,
        stopped.child.to_string(),
        "the child's affinity"
    );
    let session = assert_new_session(stopped);
    let copy = stopped.rig.copy_of(stopped.child).unwrap();
    let listed = mcp_lists(&copy.join("stage").join(&session));
    assert!(!listed.is_empty(), "the new session's CLI listed the tools");
    for list in &listed {
        assert_eq!(list, &mcp_tools(&host_b.request.tools));
    }
    let [(made, result)]: [(String, String); 1] =
        pairing(n).try_into().expect("B's call and its result");
    assert_ne!(made, stopped.call);
    assert_eq!(result, "contents of a.txt");
    session
}

async fn finish_parent(stopped: Stopped) {
    stopped.process.runtime.cancel(stopped.parent).unwrap();
    stopped.process.runtime.wait(stopped.parent).await.unwrap();
    sdk::wait_retired().await;
    stopped.rig.settle().await;
}

/// The whole of the one boundary of a parent's send: the new session's first request (B), the
/// step after B's own call (N), the child's natural end and a later send to it.
async fn assert_summarized(mut stopped: Stopped) {
    let child = stopped.child;
    resume_parent(&mut stopped).await;
    let sent_before = child_requests(&stopped.rig).len();
    let hold = stopped.rig.executed.hold_at(2);
    let mut child_events = stopped.process.bus.subscribe();

    let output = send(&mut stopped, MESSAGE).await;
    assert!(output.starts_with("msg-"), "{output}");
    hold.reached().await;

    // Committed, and not completed: the allowance and the evidence are used up.
    assert!(allowance_used(&stopped.rig, child));
    assert_eq!(
        stored_intent(&stopped.rig, child)["checkpoint"],
        Value::Null
    );
    assert_eq!(stored_checkpoints(stopped.rig.dir.path(), child).len(), 1);
    let host_b = host_input(&stopped.process, child);
    hold.release();
    until_phase(&mut child_events, child, AgentRunPhase::Done).await;
    sdk::wait_retired().await;

    let requests = child_requests(&stopped.rig);
    assert_eq!(requests.len(), sent_before + 2, "B, then N");
    let (b, n) = (&requests[sent_before], &requests[sent_before + 1]);
    assert_eq!(b.message_count, 1, "{:?}", b.body["messages"]);
    let input = delivered(&stopped, MESSAGE);
    assert_eq!(conversation(&host_b), projected(&stopped, input));
    let session = assert_boundary(&stopped, &host_b, n);
    let instructions = instructions(&host_b);
    assert_eq!(host_continuity_broken_with(b, n, &instructions), None);
    assert!(
        reuses_previous_input(b, n),
        "N reused {} of {} bytes",
        n.cached_bytes,
        b.prompt_bytes
    );
    assert!(!allowance_used(&stopped.rig, child), "the turn completed");
    let told = until_parent_told(&mut stopped).await;
    let history = stored_messages(stopped.rig.dir.path(), child);
    let answer = &history.last().unwrap()["content"];
    assert_eq!(
        answer.as_array().unwrap().last().unwrap()["text"],
        told,
        "the notice of the child's completion"
    );

    // The finished child's next send resumes the new session as it stands.
    let mut child_events = stopped.process.bus.subscribe();
    let output = send(&mut stopped, "once more").await;
    assert!(output.starts_with("msg-"), "{output}");
    until_phase(&mut child_events, child, AgentRunPhase::Done).await;
    sdk::wait_retired().await;
    let requests = child_requests(&stopped.rig);
    assert_eq!(requests.len(), sent_before + 3);
    let next = &requests[sent_before + 2];
    let n = &requests[sent_before + 1];
    assert_eq!(host_continuity_broken_with(n, next, &instructions), None);
    assert!(
        reuses_previous_input(n, next),
        "the next turn reused {} of {} bytes",
        next.cached_bytes,
        n.prompt_bytes
    );
    assert_eq!(
        binding_of(&stopped.rig.copy_of(child).unwrap())["session_id"],
        session
    );
    assert_eq!(
        child_compactions(&mut stopped.audit, child),
        1,
        "one summary"
    );
    assert_eq!(stopped.rig.executed.count(), 2, "the stored call ran once");
    finish_parent(stopped).await;
}

/// The child ends refused: its parent is told, and nothing was summarized, sent or run again.
async fn assert_refused(
    stopped: &mut Stopped,
    child_events: &mut event_bus::EventReceiver,
    sent_before: usize,
    needle: &str,
) -> String {
    let child = stopped.child;
    let reason = error_reason_of(child_events, child).await;
    assert!(reason.contains(needle), "{reason}");
    let told = until_parent_told(stopped).await;
    assert!(
        told.starts_with("failed: ") && told.contains(needle),
        "{told}"
    );
    sdk::wait_retired().await;
    assert_eq!(child_requests(&stopped.rig).len(), sent_before);
    assert_eq!(stopped.rig.executed.count(), 1, "{} ran once", stopped.call);
    reason
}

// Given: a child stopped right after its batch, and its live parent, in a core that activates
//        nothing
// When: the parent sends it a message with its `send` tool, and sends another once it finished
// Then: one host summary continues the child on a new session with the message, under the
//       non-human allowance, which the completed turn gives back; the next send resumes that
//       session with no second summary and the stored call never runs again
#[tokio::test(flavor = "multi_thread")]
async fn a_parents_send_summarizes_the_applied_batch_of_its_stopped_child() {
    let stopped = stopped_child(false, |_| {}).await;
    assert_summarized(stopped).await;
}

// Given: the same stop, whose saved child holds no record of its first SDK answer, as a record
//        written before that pin existed (a synthetic record)
// When: its parent sends it a message
// Then: its session record says it is an SDK child: the same one summary continues it
#[tokio::test(flavor = "multi_thread")]
async fn a_child_without_the_first_answer_record_is_summarized_by_its_session_record() {
    let stopped = stopped_child(false, |held| {
        let mut config: Value =
            serde_json::from_str(&stored(&held.rig, held.child).config_json).unwrap();
        let pins = config["route_pins"].as_array_mut().unwrap();
        let before = pins.len();
        pins.retain(|pin| pin["chain"] != "@first-sdk-end");
        assert_eq!(pins.len() + 1, before, "the pin was there");
        // The clean stop has closed the storage writer. The header holds the length of the
        // configuration, so it changes with it.
        let conn = rusqlite::Connection::open(held.rig.dir.path().join("sdk-e2e.db")).unwrap();
        let text = config.to_string();
        let edited = conn
            .execute(
                "UPDATE run_contexts SET config_json=?1, config_len=?2 WHERE run_id=?3",
                rusqlite::params![text, text.len(), held.child.to_string()],
            )
            .unwrap();
        assert_eq!(edited, 1);
    })
    .await;
    assert_summarized(stopped).await;
}

/// A child idle between its turns, and its parent, stopped cleanly and brought up by a new core;
/// `edit` changes the child's copy.
async fn stopped_idle_child(edit: impl FnOnce(&std::path::Path)) -> Stopped {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let parent = rig.chat_as(
        Role::Orchestrator,
        THREAD,
        &format!("{PARENT} opening. coordinate the work"),
    );
    until_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    let child = rig
        .runtime
        .delegate_background_as_child(
            parent,
            Role::Worker,
            format!("{CHILD} report"),
            run_config(),
        )
        .unwrap();
    until_phase(&mut events, child, AgentRunPhase::Waiting).await;
    stop_cleanly(&rig, &rig.runtime, &[parent, child], || {}).await;
    let old_copy = rig.copy_of(child).expect("the child has a copy");
    let binding = binding_of(&old_copy);
    edit(&old_copy);
    let mut rig = rig;
    let process = new_core(&mut rig, false);
    let (events, audit) = (process.bus.subscribe(), process.bus.subscribe());
    Stopped {
        rig,
        parent,
        child,
        call: String::new(),
        old_session: binding["session_id"].as_str().unwrap().to_owned(),
        old_copy,
        process,
        events,
        audit,
    }
}

// Given: a child stopped between its turns, with no call of its history unreturned
// When: its parent sends it a message
// Then: its own session is resumed as it stands: no summary, the same session, the earlier input
//       reused and the allowance untouched
#[tokio::test(flavor = "multi_thread")]
async fn a_parents_send_resumes_the_session_of_a_child_stopped_between_turns() {
    let mut stopped = stopped_idle_child(|_| {}).await;
    let child = stopped.child;
    assert_eq!(
        stored_intent(&stopped.rig, child)["checkpoint"]["boundary"],
        "before_model_request"
    );
    let history = stored_messages(stopped.rig.dir.path(), child);
    let last = history.last().unwrap();
    assert_eq!(last["role"], "assistant", "{last}");
    assert_eq!(binding_of(&stopped.old_copy)["pending"], json!([]));
    let original = child_requests(&stopped.rig).pop().unwrap();
    resume_parent(&mut stopped).await;
    let mut child_events = stopped.process.bus.subscribe();

    let output = send(&mut stopped, MESSAGE).await;
    assert!(output.starts_with("msg-"), "{output}");
    until_phase(&mut child_events, child, AgentRunPhase::Waiting).await;

    let next = child_requests(&stopped.rig).pop().unwrap();
    assert_eq!(host_continuity_broken(&original, &next), None);
    assert!(reuses_previous_input(&original, &next));
    let binding = binding_of(&stopped.rig.copy_of(child).unwrap());
    assert_eq!(binding["session_id"], stopped.old_session);
    assert!(binding["transition"].is_null(), "{binding}");
    assert_eq!(child_compactions(&mut stopped.audit, child), 0);
    assert!(!allowance_used(&stopped.rig, child));
    stopped.process.runtime.cancel(child).unwrap();
    stopped.process.runtime.wait(child).await.unwrap();
    finish_parent(stopped).await;
}

// Given: the stop after the batch, whose intent names the safe point before a model request
//        instead: nothing shows the batch was never returned
// When: the parent sends the child a message
// Then: the child is refused and its parent is told, with nothing summarized, sent or run again
//
// Temporary until PR-1b-iv of #2085 delivers the recovery of a child with no such evidence
// (user decision OD-3 (2)); that change replaces the expectation here.
#[tokio::test(flavor = "multi_thread")]
async fn a_child_with_no_evidence_of_the_applied_batch_is_refused_for_now() {
    let mut stopped = stopped_child(false, |held| {
        let mut intent = stored_intent(&held.rig, held.child);
        intent["checkpoint"]["boundary"] = json!("before_model_request");
        let conn = rusqlite::Connection::open(held.rig.dir.path().join("sdk-e2e.db")).unwrap();
        conn.execute(
            "UPDATE resume_intents SET payload=?1 WHERE run_id=?2",
            [intent.to_string(), held.child.to_string()],
        )
        .unwrap();
    })
    .await;
    resume_parent(&mut stopped).await;
    let sent_before = child_requests(&stopped.rig).len();
    let mut child_events = stopped.process.bus.subscribe();
    send(&mut stopped, MESSAGE).await;
    assert_refused(
        &mut stopped,
        &mut child_events,
        sent_before,
        "its SDK session cannot be resumed with them",
    )
    .await;
    assert_eq!(child_compactions(&mut stopped.audit, stopped.child), 0);
    assert_eq!(current_refusal(&stopped.child.to_string()), None, "no hold");
    finish_parent(stopped).await;
}

// Given: a child continued by one summary whose new turn has made a call but not completed, then
//        stopped again right after that call's batch, and brought up again
// When: its parent sends it another message
// Then: the allowance is used: the child is refused before anything is prepared and its parent is
//       told, the one checkpoint stays
#[tokio::test(flavor = "multi_thread")]
async fn a_second_summary_of_a_child_before_a_completed_turn_is_refused() {
    let mut stopped = stopped_child(false, |_| {}).await;
    let child = stopped.child;
    resume_parent(&mut stopped).await;
    let hold = stopped.rig.executed.hold_at(2);
    send(&mut stopped, MESSAGE).await;
    hold.reached().await;
    assert!(allowance_used(&stopped.rig, child));
    let stopped_build = core_instance::handoff::running_elf_identity().unwrap();
    let record = StopRecord {
        id: "sdk-cold-boot-again",
        epoch: 2,
        old_build: &stopped_build,
        excluded: &[],
    };
    // The stop waits for its safe point inside the call, which is then let finish.
    stop_cleanly_as(
        &stopped.rig,
        &stopped.process.runtime,
        &[stopped.parent, child],
        &record,
        || hold.release(),
    )
    .await;
    assert_eq!(
        stored_intent(&stopped.rig, child)["checkpoint"]["boundary"],
        "tools_applied"
    );
    let process = new_core(&mut stopped.rig, false);
    stopped.events = process.bus.subscribe();
    stopped.audit = process.bus.subscribe();
    stopped.process = process;
    resume_parent(&mut stopped).await;
    let sent_before = child_requests(&stopped.rig).len();
    let mut child_events = stopped.process.bus.subscribe();

    send(&mut stopped, "again").await;

    let reason = error_reason_of(&mut child_events, child).await;
    assert!(
        reason.contains("a host summary already continued it once without its user's input"),
        "{reason}"
    );
    let told = until_parent_told(&mut stopped).await;
    assert!(
        told.contains("a host summary already continued it once"),
        "{told}"
    );
    sdk::wait_retired().await;
    assert_eq!(child_requests(&stopped.rig).len(), sent_before);
    assert!(allowance_used(&stopped.rig, child));
    assert_eq!(stored_checkpoints(stopped.rig.dir.path(), child).len(), 1);
    finish_parent(stopped).await;
}

// Given: the stop after the batch, whose session record is gone
// When: the parent sends the child a message
// Then: the send itself is refused with the reason and nothing is recorded: the child stays as it
//       was saved, and the reads show the same reason
#[tokio::test(flavor = "multi_thread")]
async fn a_child_saved_mid_run_without_its_session_record_is_refused_by_the_send() {
    let mut stopped = stopped_child(false, |held| {
        std::fs::remove_file(held.old_copy.join("binding.json")).unwrap();
    })
    .await;
    let child = stopped.child;
    resume_parent(&mut stopped).await;
    let messages = stored(&stopped.rig, child).messages_json;
    let intent = stored_intent(&stopped.rig, child);
    let sent_before = child_requests(&stopped.rig).len();

    let output = send(&mut stopped, MESSAGE).await;

    let needle = "saved mid-run on the Claude Agent SDK backend and its SDK session record is gone";
    assert!(output.contains(needle), "{output}");
    assert!(output.contains("the message was not recorded"), "{output}");
    let record = stored(&stopped.rig, child);
    assert_eq!(record.terminal_phase, "Checkpoint");
    assert_eq!(record.messages_json, messages);
    assert_eq!(stored_intent(&stopped.rig, child), intent);
    assert_eq!(child_requests(&stopped.rig).len(), sent_before);
    let shown = run_output(&mut stopped).await;
    assert!(shown.contains(needle), "{shown}");
    finish_parent(stopped).await;
}

// Given: the stop after the batch, whose launch record is gone so that the old session's stop
//        cannot be confirmed
// When: the parent sends the child a message, and sends another once the record is back
// Then: the first summary is refused for the stop and its parent is told; the second takes it up
//       once on a new session, carrying only the latest message, while the history keeps both
#[tokio::test(flavor = "multi_thread")]
async fn a_childs_summary_refused_for_the_stop_is_retried_by_the_parents_next_send() {
    let mut launch = None;
    let mut stopped = stopped_child(false, |held| {
        launch = std::fs::read(held.old_copy.join("launch.json")).ok();
        drop_the_launch_record(&held.old_copy);
    })
    .await;
    let launch = launch.expect("the launch record was there");
    let child = stopped.child;
    resume_parent(&mut stopped).await;
    let sent_before = child_requests(&stopped.rig).len();
    let mut child_events = stopped.process.bus.subscribe();
    send(&mut stopped, "first ask").await;
    let reason = assert_refused(
        &mut stopped,
        &mut child_events,
        sent_before,
        STOP_UNCONFIRMED_TAG,
    )
    .await;
    assert!(reason.contains("completed tool batch"), "{reason}");
    assert!(
        !allowance_used(&stopped.rig, child),
        "nothing was committed"
    );
    sdk::wait_retired().await;
    std::fs::write(stopped.old_copy.join("launch.json"), launch).unwrap();

    let hold = stopped.rig.executed.hold_at(2);
    let mut child_events = stopped.process.bus.subscribe();
    send(&mut stopped, "second ask").await;
    hold.reached().await;
    let host_b = host_input(&stopped.process, child);
    hold.release();
    until_phase(&mut child_events, child, AgentRunPhase::Done).await;
    sdk::wait_retired().await;

    let requests = child_requests(&stopped.rig);
    assert_eq!(requests.len(), sent_before + 2, "one B, then N");
    let (b, n) = (&requests[sent_before], &requests[sent_before + 1]);
    assert_eq!(b.message_count, 1, "{:?}", b.body["messages"]);
    assert_boundary(&stopped, &host_b, n);
    let (first, second) = (
        delivered(&stopped, "first ask"),
        delivered(&stopped, "second ask"),
    );
    let history: Vec<String> = stored_messages(stopped.rig.dir.path(), child)
        .iter()
        .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
        .filter_map(|block| block["text"].as_str().map(str::to_owned))
        .filter(|text| *text == first || *text == second)
        .collect();
    assert_eq!(history, [first, second.clone()]);
    assert_eq!(conversation(&host_b), projected(&stopped, second));
    assert_eq!(
        host_continuity_broken_with(b, n, &instructions(&host_b)),
        None
    );
    assert!(reuses_previous_input(b, n));
    assert_eq!(stopped.rig.executed.count(), 2, "the stored call ran once");
    assert!(!allowance_used(&stopped.rig, child), "the turn completed");
    assert_eq!(child_compactions(&mut stopped.audit, child), 1);
    finish_parent(stopped).await;
}

// Given: the stop after the batch, brought up by a build that ships another `read` schema
// When: the parent sends the child a message
// Then: a catalog difference beside the batch is refused, with no summary, request or hold, and
//       the parent is told
#[tokio::test(flavor = "multi_thread")]
async fn a_catalog_difference_beside_a_childs_batch_is_refused_without_a_hold() {
    let mut stopped = stopped_child(true, |_| {}).await;
    let child = stopped.child;
    resume_parent(&mut stopped).await;
    let sent_before = child_requests(&stopped.rig).len();
    let mut child_events = stopped.process.bus.subscribe();
    send(&mut stopped, MESSAGE).await;
    let reason = error_reason_of(&mut child_events, child).await;
    let needle = if reason.contains("cannot be resumed") {
        "cannot be resumed"
    } else {
        "tool catalog"
    };
    assert!(reason.contains(needle), "{reason}");
    let told = until_parent_told(&mut stopped).await;
    assert!(told.contains(needle), "{told}");
    sdk::wait_retired().await;
    assert_eq!(child_requests(&stopped.rig).len(), sent_before);
    assert_eq!(stopped.rig.executed.count(), 1);
    assert_eq!(child_compactions(&mut stopped.audit, child), 0);
    assert!(stored_checkpoints(stopped.rig.dir.path(), child).is_empty());
    assert_eq!(current_refusal(&child.to_string()), None, "no hold");
    if let Some(copy) = stopped.rig.copy_of(child) {
        let binding = binding_of(&copy);
        assert_eq!(binding["session_id"], stopped.old_session);
        assert!(binding["transition"].is_null(), "{binding}");
    }
    finish_parent(stopped).await;
}

/// The phase the restored child settles in, with its reason, its run IDs replaced by names.
async fn settled_child(
    stopped: &Stopped,
    events: &mut event_bus::EventReceiver,
) -> (AgentRunPhase, String) {
    let child = stopped.child.to_string();
    loop {
        let event = events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = &event.kind
            && *run_id == child
            && matches!(
                to,
                AgentRunPhase::Waiting
                    | AgentRunPhase::Done
                    | AgentRunPhase::Error
                    | AgentRunPhase::Stopped
            )
        {
            let reason = reason
                .clone()
                .unwrap_or_default()
                .replace(&child, "<child>")
                .replace(&stopped.parent.to_string(), "<parent>");
            return (*to, reason);
        }
    }
}

// Given: two children stopped between their turns whose transcript copies are gone
// When: one is sent to by its parent's `send` and one by the public send API
// Then: the parent's send goes no other way than any delivery: the same phase and reason, and no
//       batch summary
#[tokio::test(flavor = "multi_thread")]
async fn a_parents_send_over_a_lost_copy_goes_as_any_other_delivery() {
    let mut outcomes = Vec::new();
    for by_tool in [true, false] {
        let mut stopped = stopped_idle_child(lose_the_copy).await;
        resume_parent(&mut stopped).await;
        let mut child_events = stopped.process.bus.subscribe();
        if by_tool {
            send(&mut stopped, MESSAGE).await;
        } else {
            stopped
                .process
                .runtime
                .send_agent_message(
                    stopped.parent,
                    stopped.child,
                    AgentMessageKind::Send,
                    MESSAGE,
                    None,
                )
                .unwrap();
        }
        let (phase, reason) = settled_child(&stopped, &mut child_events).await;
        assert!(!reason.contains("completed tool batch"), "{reason}");
        if phase == AgentRunPhase::Error {
            let told = until_parent_told(&mut stopped).await;
            assert!(told.starts_with("failed: "), "{told}");
        }
        if let Some(copy) = stopped.rig.copy_of(stopped.child) {
            let reasons = &binding_of(&copy)["transition"]["reasons"];
            assert!(
                !reasons.to_string().contains("completed_batch"),
                "{reasons}"
            );
        }
        outcomes.push((phase, reason));
        if phase == AgentRunPhase::Waiting {
            stopped.process.runtime.cancel(stopped.child).unwrap();
            stopped.process.runtime.wait(stopped.child).await.unwrap();
        }
        finish_parent(stopped).await;
    }
    assert_eq!(outcomes[0], outcomes[1]);
}

// Given: the stop after the batch, and the parent idle again
// When: the child is sent to by the public send API, which proves no execution of the parent
// Then: it is restored and refused as before: no summary, new session, request or allowance, and
//       the parent is told
#[tokio::test(flavor = "multi_thread")]
async fn another_delivery_to_a_stopped_child_takes_no_batch_summary() {
    let mut stopped = stopped_child(false, |_| {}).await;
    let child = stopped.child;
    resume_parent(&mut stopped).await;
    let sent_before = child_requests(&stopped.rig).len();
    let mut child_events = stopped.process.bus.subscribe();
    stopped
        .process
        .runtime
        .send_agent_message(stopped.parent, child, AgentMessageKind::Send, MESSAGE, None)
        .unwrap();
    loop {
        let event = child_events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, reason, .. }) =
            &event.kind
            && *run_id == child.to_string()
            && reason.as_deref() == Some("registered")
        {
            break;
        }
    }
    assert_refused(
        &mut stopped,
        &mut child_events,
        sent_before,
        "cannot be resumed",
    )
    .await;
    assert_eq!(child_compactions(&mut stopped.audit, child), 0);
    assert!(stored_checkpoints(stopped.rig.dir.path(), child).is_empty());
    assert!(!allowance_used(&stopped.rig, child));
    if let Some(copy) = stopped.rig.copy_of(child) {
        let binding = binding_of(&copy);
        assert_eq!(binding["session_id"], stopped.old_session);
        assert!(binding["transition"].is_null(), "{binding}");
    }
    finish_parent(stopped).await;
}
