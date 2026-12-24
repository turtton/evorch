//! #1855: a summary boundary that stopped the run's Claude Agent SDK session and never committed
//! (the candidate session could not start) is completed by the run's next Continue: the same
//! boundary is staged again under the stopped session's identity, the host commits its checkpoint
//! once, and B (the first request of the new session) reaches the model once. The real runtime and
//! agent loop run against the pinned bundle; the upstream is the offline mock.
//!
//! No test here waits on a clock: each one waits for an event.
use super::*;

// The no-batch fixture needs an IntentKey for the turn before the call.
// Match the provider's length-prefixed hashes of canonical host messages.
fn fingerprint(messages: &[Value]) -> Value {
    use sha2::{Digest, Sha256};
    fn digest(parts: &[String]) -> String {
        let mut hash = Sha256::new();
        for part in parts {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part.as_bytes());
        }
        format!("{:x}", hash.finalize())
    }
    json!(digest(
        &messages
            .iter()
            .map(|message| {
                let mut message = message.clone();
                message.sort_all_objects();
                digest(&[message.to_string()])
            })
            .collect::<Vec<_>>()
    ))
}

fn user(text: &str) -> Value {
    json!(providers::Message {
        role: providers::Role::User,
        content: vec![providers::ContentBlock::Text { text: text.into() }],
    })
}

async fn continue_after_inbound(open: bool, inbound: bool) {
    let mut s = Stopped::make_light("sdk-stopped-inbound").await;
    let mut record = stored(&s.rig, s.run);
    let mut messages = s.raw.clone();
    if !open {
        // A settled SDK turn normally leaves a resumable copy, not a held intent.
        // Model a non-resumable record with no pending calls at this turn's start.
        messages.truncate(stored_batch(&messages).0 - 1);
        messages.push(user("next task"));
        let before = messages
            .iter()
            .filter(|m| m["role"] != "system")
            .cloned()
            .collect::<Vec<_>>();
        let checkpoint = user(&format!(
            "[COMPACTION CHECKPOINT {}]\n{NOTICE}\n",
            s.checkpoint_id()
        ));
        let after = [user(GOAL), checkpoint, user("next task")];
        let mut intent = s.read_json("intent.json");
        let mut binding = binding_of(&s.copy);
        binding["pending"] = json!([]);
        intent["old_pending"] = json!([]);
        intent["key"]["cut"] = json!(before.len());
        intent["key"]["before_digest"] = fingerprint(&before);
        intent["key"]["after_len"] = json!(after.len());
        intent["key"]["after_digest"] = fingerprint(&after);
        s.write_json("binding.json", &binding);
        s.write_json("intent.json", &intent);
    }
    // Isolate restaging from delivery. In the open-batch case this is the only
    // change to the stopped history; the intent and binding are untouched.
    if inbound {
        for text in INBOUND {
            messages.push(user(text));
        }
    }
    record.messages_json = serde_json::to_string(&messages).unwrap();
    record.updated_at_ns += 1;
    s.rig
        .db
        .as_ref()
        .unwrap()
        .handle()
        .upsert_run_context(&record)
        .unwrap();
    assert_eq!(stored_messages(&s.rig, s.run), messages);
    s.audit.drain_pending_snapshot_counting_lag();
    s.clear_and_resume();
    let ended = until_step_ended(&mut s.events, s.run).await;
    let (events, lag) = s.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert_eq!(
        ended,
        AgentRunPhase::Waiting,
        "{:?}",
        compaction_failures(&events)
    );
    // The boundary completed once, from the history it stopped on and with nothing run again.
    let checkpoint_id = s.checkpoint_id();
    assert_eq!(stored_checkpoints(&s.rig, s.run).len(), 1);
    assert_eq!(compacted_ids(&events), std::slice::from_ref(&checkpoint_id));
    assert!(
        tool_started(&events).is_empty(),
        "no call was dispatched again"
    );
    assert_eq!(s.rig.executed.count(), 1);
    assert!(!s.copy.join("intent.json").exists());
    let binding = binding_of(&s.copy);
    assert_eq!(binding["transition"]["checkpoint"], checkpoint_id);
    assert_eq!(binding["pending"], json!([]));
    let stored = stored_messages(&s.rig, s.run);
    assert_eq!(
        stored[..messages.len()],
        messages[..],
        "the history was not rewritten"
    );
    let requests = s.rig.mock.requests();
    assert_eq!(requests.len(), s.sent + 1, "B reached the model once");
    if !inbound {
        s.finish().await;
        return;
    }

    // Each input saved after the boundary is in the history once, and reaches the model in B
    // once, in order, after what the boundary carries.
    let b = &requests[s.sent];
    let stopped_on = if open {
        s.expected_b()
    } else {
        format!("{GOAL}\n\n[COMPACTION CHECKPOINT {checkpoint_id}]\n{NOTICE}\n\n\nnext task")
    };
    let expected = format!("{stopped_on}\n\n{}", INBOUND.join("\n\n"));
    assert_b_is(b, &expected);
    for text in INBOUND {
        let saved = stored
            .iter()
            .filter(|m| m.to_string().contains(text))
            .count();
        assert_eq!(saved, 1, "{text} is in the history once");
    }

    // B -> N: the new session's prefix is reused, and no input is sent twice.
    turn(&s.rig, &mut s.events, s.run, "the next normal turn").await;
    let (seen, lag) = s.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    let requests = s.rig.mock.requests();
    assert_eq!(requests.len(), s.sent + 2);
    let (b, n) = (&requests[s.sent], &requests[s.sent + 1]);
    assert_eq!(host_continuity_broken_with(b, n, &s.instructions), None);
    assert!(
        reuses_previous_input(b, n),
        "N reused {} of {} bytes",
        n.cached_bytes,
        b.prompt_bytes
    );
    assert_eq!(stored_checkpoints(&s.rig, s.run).len(), 1);
    for text in INBOUND {
        assert_eq!(n.body.to_string().matches(text).count(), 1, "{text} in N");
    }
    let new_session = binding["session_id"].as_str().unwrap().to_owned();
    let boundary_id = binding["transition"]["boundary_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let notice = the_boundary_notice(
        &events,
        &s.first_session,
        &new_session,
        &checkpoint_id,
        &boundary_id,
        "compaction",
    );
    assert_wire_clean(
        &requests,
        &WireRules {
            sessions: vec![(0, s.first_session.clone()), (s.sent, new_session)],
            checkpoints: vec![(checkpoint_id, s.sent..usize::MAX)],
            boundary_ids: vec![boundary_id],
            notices: vec![notice],
            refusals: compaction_failures(&seen),
        },
    );
    s.finish().await;
}

/// What the lanes, the mailbox and the inbox leave in the history of a run that stopped.
const INBOUND: [&str; 3] = [
    "lane notifications: one",
    "[agent-message] two",
    "lane notifications: three",
];

// Given: a run whose boundary stopped its session over an open tool batch, and whose history now
//        holds, after the batch's results, plain input and a tool result together
// When: the run is continued, twice
// Then: each Continue ends the run before any session is prepared, with a reason that says
//       continuing does not help; nothing is committed or sent, no call ran again, and the
//       history and the boundary's records are as they were
#[tokio::test(flavor = "multi_thread")]
async fn inbound_mixed_after_stopped_open_batch_is_refused() {
    let mut s = Stopped::make_light("sdk-stopped-mixed").await;
    let mut record = stored(&s.rig, s.run);
    let mut messages = s.raw.clone();
    messages.push(user(INBOUND[0]));
    messages.push(json!(providers::Message {
        role: providers::Role::User,
        content: vec![providers::ContentBlock::ToolResult {
            tool_call_id: "another-call".into(),
            content: vec![providers::ToolResultContent::Text {
                text: "a late result".into()
            }],
            is_error: false,
        }],
    }));
    record.messages_json = serde_json::to_string(&messages).unwrap();
    record.updated_at_ns += 1;
    s.rig
        .db
        .as_ref()
        .unwrap()
        .handle()
        .upsert_run_context(&record)
        .unwrap();
    let (intent, binding) = (
        s.intent(),
        std::fs::read(s.copy.join("binding.json")).unwrap(),
    );
    s.audit.drain_pending_snapshot_counting_lag();
    for _ in 0..2 {
        let reason = s.continue_refused().await;
        assert!(
            reason.contains("does not change this")
                && reason.contains("Nothing was committed")
                && !reason.contains("try the same boundary again"),
            "{reason}"
        );
        assert_eq!(s.rig.mock.requests().len(), s.sent, "nothing was sent");
        assert!(stored_checkpoints(&s.rig, s.run).is_empty());
        assert_eq!(stored_messages(&s.rig, s.run), messages);
        assert_eq!(s.rig.executed.count(), 1);
        assert_eq!(s.intent(), intent);
        assert_eq!(std::fs::read(s.copy.join("binding.json")).unwrap(), binding);
        let (seen, lag) = s.audit.drain_pending_snapshot_counting_lag();
        assert_eq!(lag, 0);
        assert!(compacted_ids(&seen).is_empty());
        assert!(tool_started(&seen).is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn inbound_after_stopped_open_batch() {
    continue_after_inbound(true, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn inbound_after_stopped_without_batch() {
    continue_after_inbound(false, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn inbound_control_stopped_without_batch() {
    continue_after_inbound(false, false).await;
}

/// What a run that stopped its session in the middle of a turn, and could not start its
/// candidate, leaves behind (the same set-up as the first refusal test of this file).
struct Stopped {
    rig: Rig,
    events: event_bus::EventReceiver,
    audit: event_bus::EventReceiver,
    run: RunId,
    copy: std::path::PathBuf,
    first_session: String,
    input: String,
    path: String,
    call_id: String,
    raw: Vec<Value>,
    reason: String,
    instructions: Vec<String>,
    /// The requests the model saw before the Continue: the goal's, an optional filler turn's
    /// and the one that made the call.
    sent: usize,
}

/// A turn of bulk text between the goal and the call: the summary does not keep it, so the
/// context falls well below the window after the boundary (see `Stopped::make_light`).
const FILLER_BYTES: usize = 8_000;

/// The window at which the proactive threshold (0.75, about 10.25k tokens) lies between the
/// request that starts the call's turn and the request that follows the call's result, both
/// carrying the filler turn, and above B and the turn after it, which do not carry it. From the
/// sizes measured on this rig without the filler (B 9.8k tokens, the request after the result
/// 8.6k) and the filler's 2k.
const FILLED_WINDOW: u64 = 13_667;

impl Stopped {
    async fn make(name: &str) -> Self {
        let rig = start_auto(AUTO_WINDOW, 0.75).await;
        Self::make_on(rig, name, |rig, name| rig.chat(name, GOAL), false).await
    }

    /// As `make`, with a bulk turn before the call and a window that fits the boundary's summary
    /// (B) and the turn after it, so that no further summary is due after B.
    async fn make_light(name: &str) -> Self {
        let rig = start_auto(FILLED_WINDOW, 0.75).await;
        Self::make_on(rig, name, |rig, name| rig.chat(name, GOAL), true).await
    }

    async fn make_on(
        rig: Rig,
        name: &str,
        start: impl FnOnce(&Rig, &str) -> RunId,
        filler: bool,
    ) -> Self {
        let mut events = rig.bus.subscribe();
        let audit = rig.bus.subscribe();
        let run = start(&rig, name);
        until_phase(&mut events, run, AgentRunPhase::Waiting).await;
        if filler {
            turn(&rig, &mut events, run, &"f".repeat(FILLER_BYTES)).await;
        }
        let copy = rig.copy_of(run).unwrap();
        let first_session = binding_of(&copy)["session_id"].as_str().unwrap().to_owned();
        let instructions = instruction_blocks(&rig.mock.requests()[0]);
        std::fs::write(copy.join("stage"), b"in the way").unwrap();
        let path = long_path();
        let input = format!(
            "read it {}",
            calls_marker(&[(READ, json!({ "path": path }))])
        );
        rig.runtime.send_message(run, input.clone()).unwrap();
        let reason = until_error_reason(&mut events, run).await;
        rig.settle().await;
        let raw = stored_messages(&rig, run);
        let (first, _) = stored_batch(&raw);
        let [call_id] = stored_call_ids(&raw, first)
            .try_into()
            .expect("one call in the batch");
        let stopped = Self {
            rig,
            events,
            audit,
            run,
            copy,
            first_session,
            input,
            path,
            call_id,
            raw,
            reason,
            instructions,
            sent: 2 + usize::from(filler),
        };
        stopped.assert_stopped();
        stopped
    }

    fn intent(&self) -> Vec<u8> {
        std::fs::read(self.copy.join("intent.json")).expect("the boundary's record is kept")
    }

    fn checkpoint_id(&self) -> String {
        format!("ckpt-{}-0", self.run)
    }

    /// The records the failure leaves: the history is unchanged, the old binding still waits on
    /// the call, and the intent says the boundary stopped the session and was not committed.
    fn assert_stopped(&self) {
        assert!(
            self.reason.contains("cannot go on")
                && self.reason.contains(
                    "continue the run without a new message to complete the same boundary"
                ),
            "the reason names the boundary: {}",
            self.reason
        );
        assert!(stored_checkpoints(&self.rig, self.run).is_empty());
        let binding = binding_of(&self.copy);
        assert_eq!(binding["session_id"], self.first_session);
        assert_eq!(binding["pending"], json!([self.call_id]));
        let intent: Value = serde_json::from_slice(&self.intent()).unwrap();
        assert_eq!(intent["unsent"], false);
        assert_eq!(intent["resumable"], false);
        assert!(intent["boundary_id"].is_string());
        assert_eq!(
            self.rig.mock.requests().len(),
            self.sent,
            "nothing after the call"
        );
        assert_no_call_or_result_on_the_wire(&self.rig.mock.requests());
        assert_eq!(self.rig.executed.count(), 1);
    }

    /// Removes what was in the candidate's way, and continues the run.
    fn clear_and_resume(&self) {
        let _ = std::fs::remove_file(self.copy.join("stage"));
        let _ = std::fs::remove_dir_all(self.copy.join("stage"));
        self.rig
            .runtime
            .resume_chat(self.run, run_config())
            .expect("the run is restored from its saved history");
    }

    fn expected_b(&self) -> String {
        let (first, last) = stored_batch(&self.raw);
        let position = last_result_position(&self.raw);
        let checkpoint_id = self.checkpoint_id();
        let column = format!(
            "[RESULTS AFTER THE CHECKPOINT: message_index {first}..={last}]\n{NOTICE}\n\
             ## 完了済み結果（1 件）\n\
             ### 1/1 呼出し=\"{}\" 名前=\"{READ}\" 結果=completed \
             対象={{\"path\":\"{}\"}} 原本=history_read(source=self, offset={position})\n\
             > contents of {}\n",
            self.call_id, self.path, self.path
        );
        format!(
            "{GOAL}\n\n[COMPACTION CHECKPOINT {checkpoint_id}]\n{NOTICE}\n\n\n{}\n\n{column}",
            self.input
        )
    }

    async fn finish(mut self) {
        self.rig
            .runtime
            .stop(self.run, runtime::StopScope::SelfOnly)
            .unwrap();
        until_phase(&mut self.events, self.run, AgentRunPhase::Stopped).await;
        self.rig.settle().await;
    }
}

// Given: a chat served by the SDK backend whose automatic compaction in the middle of a turn
//        stopped the session while it waited on a read call and could not start its candidate:
//        the host's history is unchanged, the old binding still waits on the call, and the
//        boundary's record (`unsent=false`, `resumable=false`) is left
// When: the obstacle is removed and the run is continued, then a normal turn follows
// Then: before the Continue the run's next request was refused with the boundary's reason, with
//       the history, the binding and the call untouched and nothing sent; the Continue completes
//       the same boundary: one checkpoint, one `Compacted`, B reaches the new session once with
//       the input the fixture writes (the result of the call once), the call ran once and was
//       not dispatched again, the record is gone, and the next normal turn reuses B's prefix
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_boundary_that_never_committed_is_completed_when_the_run_is_continued() {
    let mut s = Stopped::make("sdk-stopped-completes").await;
    let intent_before = s.intent();
    let binding_before = std::fs::read(s.copy.join("binding.json")).unwrap();
    let raw_before = s.raw.clone();
    let (seen, lag) = s.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert_eq!(compaction_failures(&seen).len(), 1, "shown once: {seen:?}");
    assert!(compacted_ids(&seen).is_empty());

    s.clear_and_resume();
    let ended = until_step_ended(&mut s.events, s.run).await;
    assert_eq!(ended, AgentRunPhase::Waiting);
    let requests = s.rig.mock.requests();
    assert_eq!(requests.len(), 3, "B reached the model once");
    let expected_b = s.expected_b();
    let b = &requests[2];
    assert_b_is(b, &expected_b);
    assert_no_call_or_result_on_the_wire(&requests);
    assert_eq!(
        stored_messages(&s.rig, s.run)[..raw_before.len()],
        raw_before[..],
        "the history was not rewritten"
    );
    let checkpoint_id = s.checkpoint_id();
    let checkpoints = stored_checkpoints(&s.rig, s.run);
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0]["id"], checkpoint_id);
    assert!(
        !s.copy.join("intent.json").exists(),
        "the record is gone once the session took the run over"
    );
    let binding = binding_of(&s.copy);
    let new_session = binding["session_id"].as_str().unwrap().to_owned();
    assert_ne!(new_session, s.first_session);
    assert_eq!(binding["transition"]["replaced"], s.first_session);
    assert_eq!(binding["transition"]["checkpoint"], checkpoint_id);
    assert_eq!(binding["pending"], json!([]));
    let boundary_id = binding["transition"]["boundary_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(serde_json::from_slice::<Value>(&intent_before).unwrap()["boundary_id"].is_string());
    assert_ne!(
        binding_before,
        std::fs::read(s.copy.join("binding.json")).unwrap()
    );
    let (seen, lag) = s.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert_eq!(compacted_ids(&seen), std::slice::from_ref(&checkpoint_id));
    assert!(
        tool_started(&seen).is_empty(),
        "no call was dispatched again"
    );
    assert_eq!(s.rig.executed.count(), 1);
    let notice = the_boundary_notice(
        &seen,
        &s.first_session,
        &new_session,
        &checkpoint_id,
        &boundary_id,
        "compaction",
    );

    // B -> N.
    turn(&s.rig, &mut s.events, s.run, "the next normal turn").await;
    let requests = s.rig.mock.requests();
    let (b, n) = (&requests[2], &requests[3]);
    assert_eq!(host_continuity_broken_with(b, n, &s.instructions), None);
    assert!(
        reuses_previous_input(b, n),
        "N reused {} of {} bytes",
        n.cached_bytes,
        b.prompt_bytes
    );
    assert_eq!(stored_checkpoints(&s.rig, s.run).len(), 1);
    assert_wire_clean(
        &requests,
        &WireRules {
            sessions: vec![(0, s.first_session.clone()), (2, new_session)],
            checkpoints: vec![(checkpoint_id, 2..usize::MAX)],
            boundary_ids: vec![boundary_id],
            notices: vec![notice],
            refusals: compaction_failures(&seen),
        },
    );
    s.finish().await;
}

/// The process this test runs in, as a boundary record keeps a process (`{pid, start}`), read
/// through the host's own process source (`/proc` on Linux, the kernel's table on macOS).
fn own_process() -> Value {
    use providers::provider::claude_agent_sdk::{HostProc, ProcSource};
    let pid = std::process::id();
    let start = HostProc.stat(pid).unwrap().unwrap().start;
    json!({ "pid": pid, "start": start })
}

impl Stopped {
    fn read_json(&self, file: &str) -> Value {
        serde_json::from_slice(&std::fs::read(self.copy.join(file)).unwrap()).unwrap()
    }

    fn write_json(&self, file: &str, value: &Value) {
        std::fs::write(self.copy.join(file), serde_json::to_vec(value).unwrap()).unwrap();
    }

    /// Continues the run and waits for the reason it ends with.
    async fn continue_refused(&mut self) -> String {
        self.clear_and_resume();
        let reason = until_error_reason(&mut self.events, self.run).await;
        self.rig.settle().await;
        reason
    }

    /// Nothing was prepared, committed or sent by a Continue that was refused.
    fn assert_untouched_by_refusal(&self) {
        assert_eq!(self.rig.mock.requests().len(), 2, "nothing was sent");
        assert!(stored_checkpoints(&self.rig, self.run).is_empty());
        assert_eq!(self.rig.executed.count(), 1);
        assert_eq!(stored_messages(&self.rig, self.run), self.raw);
        assert!(self.rig.session_dirs().is_empty(), "no candidate is left");
    }
}

// Given: a run whose boundary stopped its session and was not committed
// When: the boundary's record or the session's record is changed, one field at a time, so that
//       they no longer vouch for the same boundary, the same session or the same settings, and
//       the run is continued (then the record is put back)
// Then: each Continue ends the run with the boundary's reason and nothing else happens: no
//       candidate is started, nothing is committed or sent, the records are as the change left
//       them, and no call ran again; with the records put back the same boundary is completed
//       and B reaches the model once
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_boundary_is_not_completed_under_another_boundary_session_or_settings() {
    let mut s = Stopped::make("sdk-stopped-identity").await;
    let (intent, binding) = (s.read_json("intent.json"), s.read_json("binding.json"));
    type Edit = Box<dyn Fn(&mut Value, &mut Value)>;
    let edits: Vec<(&str, &str, Edit)> = vec![
        (
            "the projection",
            "not the unfinished one",
            Box::new(|intent, _| intent["key"]["after_digest"] = json!("another projection")),
        ),
        (
            "the old tree",
            "still run",
            Box::new(|intent, _| intent["tree"]["root"] = own_process()),
        ),
        (
            "the holder",
            "",
            Box::new(|_, binding| binding["holder"] = json!(1)),
        ),
        (
            "the account",
            "account",
            Box::new(|_, binding| binding["account"] = json!("another account")),
        ),
        (
            "the model",
            "model",
            Box::new(|_, binding| binding["model"] = json!("another-model")),
        ),
        (
            "the catalog",
            "tool catalog",
            Box::new(|_, binding| binding["catalog_digest"] = json!("another catalog")),
        ),
        (
            "the output limit",
            "output limit",
            Box::new(|_, binding| binding["max_output_tokens"] = json!(12_345)),
        ),
        (
            "the effort",
            "reasoning effort",
            Box::new(|_, binding| binding["effort"] = json!("another effort")),
        ),
    ];
    let (_, lag) = s.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    for (what, expected, edit) in edits {
        let (mut changed_intent, mut changed_binding) = (intent.clone(), binding.clone());
        edit(&mut changed_intent, &mut changed_binding);
        s.write_json("intent.json", &changed_intent);
        s.write_json("binding.json", &changed_binding);
        let reason = s.continue_refused().await;
        assert!(
            reason.contains("could not be completed") && reason.contains("Nothing was committed"),
            "{what}: {reason}"
        );
        let (seen, lag) = s.audit.drain_pending_snapshot_counting_lag();
        assert_eq!(lag, 0);
        let failures = compaction_failures(&seen);
        assert!(
            matches!(failures.as_slice(), [one] if one.contains(expected)),
            "{what}: {failures:?}"
        );
        s.assert_untouched_by_refusal();
        assert_eq!(s.read_json("intent.json"), changed_intent, "{what}");
        assert_eq!(s.read_json("binding.json"), changed_binding, "{what}");
    }

    s.write_json("intent.json", &intent);
    s.write_json("binding.json", &binding);
    s.clear_and_resume();
    let ended = until_step_ended(&mut s.events, s.run).await;
    assert_eq!(ended, AgentRunPhase::Waiting);
    let requests = s.rig.mock.requests();
    assert_eq!(requests.len(), 3, "B reached the model once");
    assert_b_is(&requests[2], &s.expected_b());
    assert_eq!(stored_checkpoints(&s.rig, s.run).len(), 1);
    assert_eq!(s.rig.executed.count(), 1);
    s.finish().await;
}

// Given: a run whose boundary stopped its session and was not committed, and whose session
//        record is gone while the boundary's record is left
// When: the saved history is compacted by hand, and again with the boundary's record unreadable
// Then: both are refused and nothing is written: the checkpoints, the saved history and the
//       boundary's record are as they were, and the model saw nothing
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_history_is_not_compacted_over_a_stopped_boundary_whose_session_record_is_gone() {
    let s = Stopped::make("sdk-stopped-saved-compaction").await;
    std::fs::remove_file(s.copy.join("binding.json")).unwrap();
    let run = s.run.to_string();
    assert!(matches!(sdk::holds_session_record(&run), Ok(false)));
    let intent = s.intent();
    let refused = s
        .rig
        .runtime
        .compact_saved_chat(s.run, runtime::RunConfig::default())
        .await
        .expect_err("compacting over the stopped boundary is refused");
    assert!(
        matches!(
            refused,
            runtime::RuntimeError::SavedCompactionRefused {
                reason: runtime::SavedCompactionRefusal::SdkSessionRecord,
                ..
            }
        ),
        "{refused:?}"
    );
    assert!(stored_checkpoints(&s.rig, s.run).is_empty());
    assert_eq!(stored_messages(&s.rig, s.run), s.raw);
    assert_eq!(s.intent(), intent);

    std::fs::write(s.copy.join("intent.json"), b"not a record").unwrap();
    let failed = s
        .rig
        .runtime
        .compact_saved_chat(s.run, runtime::RunConfig::default())
        .await
        .expect_err("an unreadable record is not compacted over");
    assert!(
        matches!(failed, runtime::RuntimeError::SavedCompactionFailed { .. }),
        "{failed:?}"
    );
    assert!(stored_checkpoints(&s.rig, s.run).is_empty());
    assert_eq!(stored_messages(&s.rig, s.run), s.raw);
    assert_eq!(
        std::fs::read(s.copy.join("intent.json")).unwrap(),
        b"not a record"
    );
    assert_eq!(s.rig.mock.requests().len(), 2);
}

// Given: a run whose boundary stopped its session and was not committed
// When: the run is continued while the candidate still cannot be started, and then again once
//       it can
// Then: the first Continue completes nothing and changes nothing but the boundary's ID (one
//       candidate attempt: no checkpoint, no request, the history and the session record are
//       the run's own); the second completes the same boundary and B reaches the model once
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_attempt_leaves_the_boundary_to_be_completed_by_the_next_continue() {
    let mut s = Stopped::make("sdk-stopped-retry").await;
    let (intent, binding) = (s.read_json("intent.json"), s.read_json("binding.json"));
    let (_, lag) = s.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    std::fs::write(s.copy.join("stage"), b"in the way").unwrap();
    s.rig
        .runtime
        .resume_chat(s.run, run_config())
        .expect("the run is restored");
    let reason = until_error_reason(&mut s.events, s.run).await;
    s.rig.settle().await;
    assert!(
        reason.contains("could not be completed") && reason.contains("Nothing was committed"),
        "{reason}"
    );
    s.assert_untouched_by_refusal();
    let mut changed = s.read_json("intent.json");
    assert_ne!(changed["boundary_id"], intent["boundary_id"]);
    changed["boundary_id"] = intent["boundary_id"].clone();
    assert_eq!(
        changed, intent,
        "nothing of the record but the boundary's ID"
    );
    assert_eq!(s.read_json("binding.json"), binding);
    let (seen, lag) = s.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert_eq!(compaction_failures(&seen).len(), 1, "shown once");
    assert!(compacted_ids(&seen).is_empty());
    assert!(
        !seen.iter().any(|event| matches!(
            &event.kind,
            EventKind::Diagnostic(diagnostic) if diagnostic.detail.contains("ContextWindowExhausted")
        )),
        "the window was not given up"
    );

    s.clear_and_resume();
    let ended = until_step_ended(&mut s.events, s.run).await;
    assert_eq!(ended, AgentRunPhase::Waiting);
    let requests = s.rig.mock.requests();
    assert_eq!(requests.len(), 3);
    assert_b_is(&requests[2], &s.expected_b());
    assert_eq!(stored_checkpoints(&s.rig, s.run).len(), 1);
    assert!(!s.copy.join("intent.json").exists());
    assert_eq!(s.rig.executed.count(), 1);
    s.finish().await;
}

// Given: a run whose boundary stopped its session and was not committed, and a new session's
//        record that cannot be written (its temporary file's name is a directory)
// When: the run is continued: the host commits the checkpoint, and the session cannot take the
//       run over; then the obstacle is removed and the run is continued again
// Then: the first ends the run without sending anything: the checkpoint is committed once and
//       the boundary's record and the old binding are kept; the second does not summarize again:
//       B reaches the model once with the same text as for any completed boundary, the record
//       is gone and no call ran again; the next normal turn N adds no summary (the checkpoint
//       count stays one), keeps the host's continuity with B on the wire, and reuses B's prefix
#[tokio::test(flavor = "multi_thread")]
async fn a_boundary_committed_by_the_completion_whose_session_cannot_take_over_goes_on_at_the_next_request()
 {
    let mut s = Stopped::make_light("sdk-stopped-adopt-fails").await;
    let _ = std::fs::remove_file(s.copy.join("stage"));
    std::fs::create_dir(s.copy.join("binding.json.tmp")).unwrap();
    s.rig
        .runtime
        .resume_chat(s.run, run_config())
        .expect("the run is restored");
    let reason = until_error_reason(&mut s.events, s.run).await;
    s.rig.settle().await;
    assert!(!reason.is_empty());
    assert_eq!(s.rig.mock.requests().len(), s.sent, "nothing was sent");
    assert_eq!(stored_checkpoints(&s.rig, s.run).len(), 1, "committed once");
    assert!(s.copy.join("intent.json").exists(), "the record is kept");
    assert_eq!(binding_of(&s.copy)["session_id"], s.first_session);
    let (seen, lag) = s.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert_eq!(compacted_ids(&seen).len(), 1);

    let checkpoint_id = s.checkpoint_id();
    let _ = std::fs::remove_dir_all(s.copy.join("binding.json.tmp"));
    s.clear_and_resume();
    let ended = until_step_ended(&mut s.events, s.run).await;
    assert_eq!(ended, AgentRunPhase::Waiting);
    let requests = s.rig.mock.requests();
    assert_eq!(requests.len(), s.sent + 1, "B reached the model once");
    assert_b_is(&requests[s.sent], &s.expected_b());
    assert_eq!(
        stored_checkpoints(&s.rig, s.run).len(),
        1,
        "no second summary"
    );
    assert!(!s.copy.join("intent.json").exists());
    assert_eq!(s.rig.executed.count(), 1);
    assert_eq!(
        binding_of(&s.copy)["transition"]["checkpoint"],
        checkpoint_id,
        "the committed checkpoint's session took the run over"
    );

    // B -> N.
    turn(&s.rig, &mut s.events, s.run, "the next normal turn").await;
    let requests = s.rig.mock.requests();
    assert_eq!(requests.len(), s.sent + 2, "N reached the model once");
    let (b, n) = (&requests[s.sent], &requests[s.sent + 1]);
    assert_eq!(host_continuity_broken_with(b, n, &s.instructions), None);
    assert!(
        reuses_previous_input(b, n),
        "N reused {} of {} bytes",
        n.cached_bytes,
        b.prompt_bytes
    );
    assert_eq!(
        stored_checkpoints(&s.rig, s.run).len(),
        1,
        "no summary between B and N"
    );
    assert_no_call_or_result_on_the_wire(&requests);
    assert_eq!(s.rig.executed.count(), 1);
    s.finish().await;
}

// ---- the destination: a run holding a stopped boundary never goes to another backend ----

fn other_preference() -> runtime::ModelPreference {
    runtime::ModelPreference {
        profile: "other".into(),
        model: Some(OTHER_MODEL.into()),
        reasoning_effort: None,
        daybreak: Default::default(),
        speed: Default::default(),
    }
}

/// A stopped boundary of a chat on the worker chain (the SDK member, then a member that is not
/// the SDK backend, served by `other`).
async fn chain_stopped(name: &str, other: &mock_openai::StreamingMockOpenAi) -> Stopped {
    let rig = Rig::start_observing_mcp_configured(|config| {
        config.compaction.threshold = 0.75;
        config.compaction.context_window_tokens = AUTO_WINDOW;
        then_a_provider_that_is_not_the_sdk(other, Some(config::EditToolConfig::ApplyPatch))(
            config,
        );
    })
    .await
    .with_storage();
    Stopped::make_on(rig, name, chain_chat, false).await
}

fn requests_to(other: &mock_openai::StreamingMockOpenAi) -> usize {
    other
        .recorded_requests()
        .iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .count()
}

impl Stopped {
    /// The reason a continuation ends with: refused at once, or by the run's `Error`.
    async fn refusal_of(&mut self, started: Result<RunId, runtime::RuntimeError>) -> String {
        let reason = match started {
            Err(error) => error.to_string(),
            Ok(_) => until_error_reason(&mut self.events, self.run).await,
        };
        self.rig.settle().await;
        reason
    }

    fn files(&self) -> (Vec<u8>, Vec<u8>) {
        (
            self.intent(),
            std::fs::read(self.copy.join("binding.json")).expect("the session record"),
        )
    }

    fn descriptor(&self) -> Value {
        serde_json::from_str(&stored(&self.rig, self.run).config_json).unwrap()
    }
}

impl Stopped {
    /// What the run's saved record holds: the history, the input receipts, the settings (the
    /// model selection among them) and the checkpoints.
    fn saved(&self) -> (String, String, String, String) {
        let record = stored(&self.rig, self.run);
        (
            record.messages_json,
            record.host_inputs_json,
            record.config_json,
            record.checkpoints_json,
        )
    }
}

// Given: a run on the worker chain whose boundary stopped its SDK session and was not committed,
//        and a member of the chain that is not the SDK backend
// When: new messages are sent to the run: one selecting that member, one selecting the role's
//       default again, one keeping the selection; then the run is continued without a message
// Then: each message is refused with the boundary's reason, which says to continue without a new
//       message, before anything is saved: the saved history, the input receipts, the model
//       selection, the checkpoints, the boundary's record and the session record are exactly as
//       they were, and no model saw a request. The Continue then completes the same boundary:
//       one checkpoint, B reaches the new session once (the refused messages are on no wire),
//       the tool result is delivered once and the call ran once, the record is gone, and the
//       next normal turn reuses B's prefix
#[tokio::test(flavor = "multi_thread")]
async fn new_messages_over_a_stopped_boundary_are_refused_unsaved_and_a_continue_completes_it() {
    let other = another_member();
    let mut s = chain_stopped("sdk-stopped-followups", &other).await;
    let before = s.files();
    let saved = s.saved();
    let attempts = [
        (
            "refused-elsewhere",
            "go elsewhere",
            runtime::ModelPreferenceUpdate::explicit(other_preference()),
        ),
        (
            "refused-back",
            "back to the session",
            runtime::ModelPreferenceUpdate::RoleDefault,
        ),
        (
            "refused-keep",
            "as it is",
            runtime::ModelPreferenceUpdate::Keep,
        ),
    ];
    let _ = std::fs::remove_file(s.copy.join("stage"));
    let (_, lag) = s.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    for (receipt, text, update) in &attempts {
        let refused = s
            .rig
            .runtime
            .continue_goal_with_model_update(
                s.run,
                (*text).into(),
                runtime::RunConfig {
                    initial_prompt_id: Some((*receipt).into()),
                    ..Default::default()
                },
                update.clone(),
            )
            .expect_err("a new message over a stopped boundary is refused");
        let reason = refused.to_string();
        assert!(
            reason.contains("cannot go on")
                && reason.contains("nothing was saved")
                && reason.contains("Continue the run without a new message"),
            "{text}: {reason}"
        );
        s.rig.settle().await;
        assert_eq!(s.saved(), saved, "{text}: nothing was saved");
        assert_eq!(s.files(), before, "{text}");
        assert!(
            s.rig
                .runtime
                .host_input_receipts(&[(*receipt).into()])
                .unwrap()
                .is_empty(),
            "{text}: no receipt"
        );
        assert_eq!(s.rig.mock.requests().len(), 2, "{text}");
        assert_eq!(requests_to(&other), 0, "{text}");
        assert!(stored_checkpoints(&s.rig, s.run).is_empty(), "{text}");
    }
    assert!(
        s.descriptor()["input_selection_transition"].is_null(),
        "no selection was kept"
    );
    let (seen, lag) = s.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert!(compaction_failures(&seen).is_empty(), "nothing was tried");

    s.clear_and_resume();
    let ended = until_step_ended(&mut s.events, s.run).await;
    assert_eq!(ended, AgentRunPhase::Waiting);
    let requests = s.rig.mock.requests();
    assert_eq!(requests.len(), 3, "B reached the model once");
    assert_b_is(&requests[2], &s.expected_b());
    assert_no_call_or_result_on_the_wire(&requests);
    for (_, text, _) in &attempts {
        assert!(
            !requests.iter().any(|r| r.body.to_string().contains(text)),
            "{text} is on no wire"
        );
    }
    assert_eq!(requests_to(&other), 0);
    assert_eq!(s.rig.executed.count(), 1, "the call ran once");
    assert_eq!(
        stored_messages(&s.rig, s.run)[..s.raw.len()],
        s.raw[..],
        "the history was not rewritten"
    );
    let checkpoint_id = s.checkpoint_id();
    assert_eq!(stored_checkpoints(&s.rig, s.run).len(), 1);
    assert!(!s.copy.join("intent.json").exists());
    let binding = binding_of(&s.copy);
    assert_eq!(binding["transition"]["replaced"], s.first_session);
    assert_eq!(binding["transition"]["checkpoint"], checkpoint_id);
    assert_eq!(binding["pending"], json!([]));
    let (seen, lag) = s.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert_eq!(compacted_ids(&seen), std::slice::from_ref(&checkpoint_id));
    assert!(
        tool_started(&seen).is_empty(),
        "no call was dispatched again"
    );

    // B -> N.
    turn(&s.rig, &mut s.events, s.run, "the next normal turn").await;
    let requests = s.rig.mock.requests();
    let (b, n) = (&requests[2], &requests[3]);
    assert_eq!(host_continuity_broken_with(b, n, &s.instructions), None);
    assert!(
        reuses_previous_input(b, n),
        "N reused {} of {} bytes",
        n.cached_bytes,
        b.prompt_bytes
    );
    assert_eq!(stored_checkpoints(&s.rig, s.run).len(), 1);
    assert_eq!(requests_to(&other), 0);
    s.finish().await;
}

// Given: a run on the worker chain whose boundary stopped its session and was not committed, and
//        whose session record names another session than the one the boundary stopped
// When: a new message selects a member that is not the SDK backend
// Then: the message is refused with the boundary's mismatch before it is saved, and nothing is
//       sent to either model or changed on disk or in the saved record
#[tokio::test(flavor = "multi_thread")]
async fn a_selection_of_another_backend_over_a_mismatched_record_is_stopped_as_a_mismatch() {
    let other = another_member();
    let mut s = chain_stopped("sdk-stopped-mismatch", &other).await;
    let mut binding = s.read_json("binding.json");
    binding["session_id"] = json!("another-session");
    s.write_json("binding.json", &binding);
    let before = s.files();
    let saved = s.saved();
    let started = s.rig.runtime.continue_goal_with_model_update(
        s.run,
        "go elsewhere".into(),
        runtime::RunConfig::default(),
        runtime::ModelPreferenceUpdate::explicit(other_preference()),
    );
    let reason = s.refusal_of(started).await;
    assert!(reason.contains("cannot be completed"), "{reason}");
    assert_eq!(s.rig.mock.requests().len(), 2);
    assert_eq!(requests_to(&other), 0);
    assert!(stored_checkpoints(&s.rig, s.run).is_empty());
    assert_eq!(s.files(), before);
    assert_eq!(s.saved(), saved);
}

// Given: a run on the worker chain whose boundary stopped its session and was not committed and
//        whose run ended with an error, and a member of the chain that is not the SDK backend
// When: the thread's history is continued under a new run ID that selects that member
// Then: the continuation is refused as an unsupported configuration with the boundary's reason,
//       before any run is registered: no run was started, neither model saw a request, and the
//       saved history, the boundary's record and the session record are as they were
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_boundarys_history_does_not_continue_under_a_new_run_on_another_backend() {
    let other = another_member();
    let s = chain_stopped("sdk-stopped-new-run", &other).await;
    let before = s.files();
    let saved = stored(&s.rig, s.run);
    let refused = s
        .rig
        .runtime
        .delegate_chat(
            "sdk-stopped-new-run",
            runtime::Role::Worker,
            "elsewhere".into(),
            runtime::RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                model_preference: Some(other_preference()),
                ..Default::default()
            },
        )
        .expect_err("the history does not continue on another backend");
    let text = refused.to_string();
    assert!(text.contains("cannot go on"), "{text}");
    assert_eq!(s.rig.mock.requests().len(), 2);
    assert_eq!(requests_to(&other), 0);
    assert_eq!(
        s.rig
            .runtime
            .latest_chat_run("sdk-stopped-new-run")
            .unwrap(),
        Some(s.run)
    );
    let after = stored(&s.rig, s.run);
    assert_eq!(after.messages_json, saved.messages_json);
    assert_eq!(after.checkpoints_json, saved.checkpoints_json);
    assert_eq!(s.files(), before);
}
