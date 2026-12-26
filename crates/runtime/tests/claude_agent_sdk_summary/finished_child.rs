//! A finished child run the Claude Agent SDK backend answered is continued in place when its
//! live direct parent sends it a message with its `send` tool: one host summary starts a new SDK
//! session of the same run under the parent's current authority. The real routing factory,
//! runtime and agent loop run against the pinned bundle in the product sandbox and the offline
//! loopback mock, whose cache is derived from the input it receives. No test here waits on a
//! clock: each one waits for an event.
use super::finished_continuation::occurrences;
use super::*;
use claude_agent_sdk_support::finished_continuation::{assert_calls_recorded, wire_calls};
use claude_agent_sdk_support::no_boundary::stored;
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

/// What the child holds before its parent sends to it.
struct ChildStart {
    requests: usize,
    checkpoints: usize,
    old_lists: Vec<Value>,
}

impl ChildStart {
    fn of(rig: &Rig, child: RunId, identifier: &str) -> Self {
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
    assert_eq!(binding["pending"], json!([]));
    assert!(!copy.join("intent.json").exists(), "no mark is left");
    let listed = mcp_tools(&host_tools_of_run(rig, child));
    assert!(listed.len() > 4, "the host tools and the runtime's own");
    assert_session_catalog(&copy, binding["session_id"].as_str().unwrap(), &listed, &b);
    if let Some(old) = start.old_lists.last() {
        assert_eq!(old, &Value::Array(listed), "the same tools as before");
    }
    let [text] = host_texts(&b).try_into().expect("one host text");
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

// Given: a finished child whose SDK session ended with it, and its live parent
// When: the parent sends it a message with its `send` tool, and later sends it another
// Then: the first continues the child in place from one host summary whose new session's first
//       request (B) ends with that message, once; the next request reuses B's input and nothing
//       is run again; the second is served by the same new session with no second summary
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
}

/// The request holds one call, the read of `path`, and the one result that names its ID.
fn assert_paired_read(request: &Recorded, path: &str) {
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
