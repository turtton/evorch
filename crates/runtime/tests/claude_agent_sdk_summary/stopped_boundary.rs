//! #1855: a summary boundary that stopped the run's Claude Agent SDK session and never committed
//! (the candidate session could not start) is completed by the run's next Continue: the same
//! boundary is staged again under the stopped session's identity, the host commits its checkpoint
//! once, and B (the first request of the new session) reaches the model once. The real runtime and
//! agent loop run against the pinned bundle; the upstream is the offline mock.
//!
//! No test here waits on a clock: each one waits for an event.
use super::*;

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
}

impl Stopped {
    async fn make(name: &str) -> Self {
        let rig = start_auto(AUTO_WINDOW, 0.75).await;
        Self::make_on(rig, name, |rig, name| rig.chat(name, GOAL)).await
    }

    async fn make_on(rig: Rig, name: &str, start: impl FnOnce(&Rig, &str) -> RunId) -> Self {
        let mut events = rig.bus.subscribe();
        let audit = rig.bus.subscribe();
        let run = start(&rig, name);
        until_phase(&mut events, run, AgentRunPhase::Waiting).await;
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
                && self
                    .reason
                    .contains("continuing the run completes the same boundary"),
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
        assert_eq!(self.rig.mock.requests().len(), 2, "nothing after the call");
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

/// The process this test runs in, as a boundary record keeps a process (`{pid, start}`).
fn own_process() -> Value {
    let pid = std::process::id();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let rest = stat.rsplit_once(')').unwrap().1;
    let start: u64 = rest.split_whitespace().nth(19).unwrap().parse().unwrap();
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
//       is gone and no call ran again (the turn after B is not compared: a restored run's
//       context is estimated afresh, so this rig's tight window may compact before it)
#[tokio::test(flavor = "multi_thread")]
async fn a_boundary_committed_by_the_completion_whose_session_cannot_take_over_goes_on_at_the_next_request()
 {
    let mut s = Stopped::make("sdk-stopped-adopt-fails").await;
    let _ = std::fs::remove_file(s.copy.join("stage"));
    std::fs::create_dir(s.copy.join("binding.json.tmp")).unwrap();
    s.rig
        .runtime
        .resume_chat(s.run, run_config())
        .expect("the run is restored");
    let reason = until_error_reason(&mut s.events, s.run).await;
    s.rig.settle().await;
    assert!(!reason.is_empty());
    assert_eq!(s.rig.mock.requests().len(), 2, "nothing was sent");
    assert_eq!(stored_checkpoints(&s.rig, s.run).len(), 1, "committed once");
    assert!(s.copy.join("intent.json").exists(), "the record is kept");
    assert_eq!(binding_of(&s.copy)["session_id"], s.first_session);
    let (seen, lag) = s.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert_eq!(compacted_ids(&seen).len(), 1);

    let _ = std::fs::remove_dir_all(s.copy.join("binding.json.tmp"));
    s.clear_and_resume();
    let ended = until_step_ended(&mut s.events, s.run).await;
    assert_eq!(ended, AgentRunPhase::Waiting);
    let requests = s.rig.mock.requests();
    assert_eq!(requests.len(), 3, "B reached the model once");
    assert_b_is(&requests[2], &s.expected_b());
    assert_eq!(
        stored_checkpoints(&s.rig, s.run).len(),
        1,
        "no second summary"
    );
    assert!(!s.copy.join("intent.json").exists());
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
    Stopped::make_on(rig, name, chain_chat).await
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

// Given: a run on the worker chain whose boundary stopped its SDK session and was not committed,
//        and a member of the chain that is not the SDK backend
// When: a follow-up input selects that member, and then another follow-up input selects the
//       role's default again
// Then: the first is refused for its destination with nothing sent or committed; the selection
//       is kept unprepared (the saved descriptor names the selected model and no earlier one),
//       and the second, which proves the run is back on the stopped session's member, reaches the
//       provider's staging and is refused there: the follow-up inputs changed what the boundary's
//       first request carries, so it is not the unfinished boundary any more (the run goes on only
//       by a Continue without new input made before them). Nothing was committed, no model saw a
//       request, and the records are as they were
#[tokio::test(flavor = "multi_thread")]
async fn follow_up_inputs_over_a_stopped_boundary_are_refused_as_a_different_boundary() {
    let other = another_member();
    let mut s = chain_stopped("sdk-stopped-followups", &other).await;
    let before = s.files();
    let _ = std::fs::remove_file(s.copy.join("stage"));
    let started = s.rig.runtime.continue_goal_with_model_update(
        s.run,
        "go elsewhere".into(),
        runtime::RunConfig::default(),
        runtime::ModelPreferenceUpdate::explicit(other_preference()),
    );
    let reason = s.refusal_of(started).await;
    assert!(
        reason.contains("Claude Agent SDK") && reason.contains("nothing was sent"),
        "{reason}"
    );
    assert_eq!(s.files(), before);
    let descriptor = s.descriptor();
    assert_eq!(descriptor["model_preference"]["profile"], "other");
    assert_eq!(descriptor["input_selection_transition"]["prepared"], false);
    assert!(descriptor["input_selection_transition"]["previous_preference"].is_null());
    let (_, lag) = s.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);

    s.rig
        .runtime
        .continue_goal_with_model_update(
            s.run,
            "back to the session".into(),
            runtime::RunConfig::default(),
            runtime::ModelPreferenceUpdate::RoleDefault,
        )
        .expect("the continuation is accepted");
    let (ended, _) = until_step_ended_with(&mut s.events, s.run).await;
    s.rig.settle().await;
    assert_eq!(ended, AgentRunPhase::Error);
    let (seen, lag) = s.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    let failures = compaction_failures(&seen);
    assert!(
        matches!(failures.as_slice(), [one] if one.contains("not the unfinished one")
            && one.contains("the checkpoint, the cut or the projection differ")),
        "refused by the provider as a different boundary: {failures:?}"
    );
    assert_eq!(s.rig.mock.requests().len(), 2);
    assert_eq!(requests_to(&other), 0);
    assert!(stored_checkpoints(&s.rig, s.run).is_empty());
    assert_eq!(s.files(), before);
}

// Given: a run on the worker chain whose boundary stopped its session and was not committed, and
//        whose session record names another session than the one the boundary stopped
// When: the model of the run is selected as a member that is not the SDK backend and the run is
//       continued
// Then: the run is stopped with the boundary's mismatch, and nothing is sent to either model
//       or changed on disk
#[tokio::test(flavor = "multi_thread")]
async fn a_selection_of_another_backend_over_a_mismatched_record_is_stopped_as_a_mismatch() {
    let other = another_member();
    let mut s = chain_stopped("sdk-stopped-mismatch", &other).await;
    let mut binding = s.read_json("binding.json");
    binding["session_id"] = json!("another-session");
    s.write_json("binding.json", &binding);
    let before = s.files();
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

/// Waits until the run's step ends and returns how, with the reason of its end.
async fn until_step_ended_with(
    events: &mut event_bus::EventReceiver,
    run: RunId,
) -> (AgentRunPhase, Option<String>) {
    loop {
        let event = events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            reason,
            ..
        }) = &event.kind
            && run_id == &run.to_string()
            && matches!(
                to,
                AgentRunPhase::Waiting
                    | AgentRunPhase::Done
                    | AgentRunPhase::Error
                    | AgentRunPhase::Stopped
            )
        {
            return (*to, reason.clone());
        }
    }
}
