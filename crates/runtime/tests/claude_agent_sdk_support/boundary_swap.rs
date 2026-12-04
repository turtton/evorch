//! Kill the whole old SDK session while a tool call is pending, prepare a new one under a
//! new ID, and send the host's boundary input B and then N. Raw SDK observation of what the
//! pin does at such a boundary; no product code builds, sends or records it.
use super::boundary::{Checkpoint, Harness, Ran, processes_naming};
use super::claude_agent_sdk_support::mock::Recorded;
use serde_json::{Value, json};

pub const GOAL: &str = "GOAL: finish the fixture migration for the 0d observation.";
pub const SUMMARY: &str = "SUMMARY: the old session read the fixture once and is gone.";
pub const ORIGINAL_RESULT: &str = "tool-output:fixture";
pub const NEXT: &str = "SWAP-N-next normal turn";

/// The host-authored first input of the new session: the goal, a summary and the result the
/// killed call never delivered, as plain text. Long and session specific, so that a cache
/// hit on the next turn can only come from this input.
pub fn boundary_text(old_call_id: &str) -> String {
    format!(
        "SWAP-B-{GOAL}\n{SUMMARY}\nCompleted result of the call that was pending ({old_call_id} read {{\"path\":\"fixture\"}}): {ORIGINAL_RESULT}\n{}",
        "new session specific context. ".repeat(100)
    )
}

pub struct Swap {
    pub old: Ran,
    pub new: Ran,
    pub wire: Vec<Recorded>,
    pub boundary_text: String,
    pub requests_after_kill: usize,
    pub old_processes_at_kill: usize,
    pub old_processes_after_kill: usize,
    pub new_processes_at_ready: usize,
}

fn session(checkpoint: &Checkpoint) -> String {
    checkpoint.info["session_id"].as_str().unwrap().to_owned()
}

pub async fn observe_swap() -> Swap {
    let harness = Harness::start().await;
    let old = harness.run("kill-old", 4, json!({}), Some("held")).await;
    assert!(
        old.trace.is_none(),
        "the old probe was killed, not finished"
    );
    let held = old.checkpoint("held").clone();
    let old_session = session(&held);
    let requests_after_kill = harness.mock.requests().len();
    let old_processes_after_kill = processes_naming(&old_session);
    let boundary_text = boundary_text(held.info["tool_use_id"].as_str().unwrap());
    let new = harness
        .run(
            "kill-new",
            4,
            json!({"old_session_id": old_session, "old_sha256": held.info["sha256"],
                "boundary_text": boundary_text, "next_text": NEXT}),
            None,
        )
        .await;
    let new_session = session(new.checkpoint("ready"));
    assert_ne!(old_session, new_session);
    Swap {
        old_processes_at_kill: held.info["processes_naming_session"].as_u64().unwrap() as usize,
        new_processes_at_ready: new.checkpoint("ready").info["processes_naming_session"]
            .as_u64()
            .unwrap() as usize,
        old,
        new,
        wire: harness.mock.requests(),
        boundary_text,
        requests_after_kill,
        old_processes_after_kill,
    }
}

pub fn trace_of(ran: &Ran) -> &[Value] {
    ran.trace.as_deref().unwrap()
}
