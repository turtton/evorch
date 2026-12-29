//! ADR 0048 case (2), widened: a root that stopped cleanly right after applying a tool batch
//! (`ToolsApplied`) and is brought up by a core that activates nothing. Its user's message or own
//! Continue continues it once on a new SDK session from a host summary; every other trigger, stop
//! point or difference leaves it as it was.
use super::completed_batch::{Held, approve, held, held_of};
use super::*;
use providers::provider::claude_agent_sdk::{
    STOP_UNCONFIRMED_TAG, current_refusal, stop_hold_for_tests,
};
use stop_continue::{drop_the_launch_record, records};

const INPUT: &str = "carry on from the finished call";
const NEXT: &str = "the next normal turn";
const GOAL: &str = r#"go [call-tool:read:{"path":"a.txt"}]"#;

/// A held run stopped cleanly right after its batch and brought up by a new core that adopts and
/// activates nothing.
struct Stopped {
    rig: Rig,
    run: RunId,
    call: String,
    old_session: String,
    sent_before: usize,
    process: Process,
    events: event_bus::EventReceiver,
    audit: event_bus::EventReceiver,
}

/// Stops the core of `runtime` cleanly: the quiesce, the seal of its capture, and the retirement
/// of its SDK sessions. `during_stop` answers what the run is held at.
async fn stop_cleanly(
    rig: &Rig,
    runtime: &runtime::AgentRuntime,
    runs: &[RunId],
    during_stop: impl FnOnce(),
) {
    let dirs = test_socket_dir::SplitDir::new();
    let identity = core_instance::ConfigIdentity::new(&dirs.path().join("config")).unwrap();
    let (_, unconfirmed) = seal_chat(
        runtime,
        runs,
        &identity,
        &rig.db.as_ref().unwrap().handle(),
        &PREDECESSOR,
        true,
        during_stop,
        None,
        None,
    )
    .await;
    assert!(unconfirmed.is_empty(), "{unconfirmed:?}");
    rig.settle().await;
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

/// A new core over what the stopped one left: its own SDK host services and storage.
fn new_core(rig: &mut Rig, changed_read: bool) -> Process {
    rig.restart_sdk_host();
    let config = storage::StorageConfig {
        db_path: rig.dir.path().join("sdk-e2e.db"),
        ..Default::default()
    };
    rig.db.take().unwrap().close();
    rig.db = Some(storage::Storage::open(config).unwrap());
    rig.next_process(changed_read)
}

/// The stored restart intent of `run`.
fn stored_intent(rig: &Rig, run: RunId) -> Value {
    let conn = rusqlite::Connection::open(rig.dir.path().join("sdk-e2e.db")).unwrap();
    let payload: String = conn
        .query_row(
            "SELECT payload FROM resume_intents WHERE run_id=?1",
            [run.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    serde_json::from_str(&payload).unwrap()
}

async fn stopped_after_batch(held: Held) -> Stopped {
    stopped_with(held, false, |_| {}).await
}

/// [`stopped_after_batch`] whose new core ships another `read` schema (`changed_read`), after
/// `edit` changed what the stop left.
async fn stopped_with(held: Held, changed_read: bool, edit: impl FnOnce(&Rig)) -> Stopped {
    let Held {
        mut rig,
        run,
        registry,
        asked,
        sent_before,
        call,
        old_session,
        ..
    } = held;
    stop_cleanly(&rig, &rig.runtime, &[run], || approve(&registry, 1, asked)).await;
    assert_eq!(
        stored_intent(&rig, run)["checkpoint"]["boundary"],
        "tools_applied"
    );
    assert_eq!(
        rig.executed.count(),
        1,
        "the call ran once, before the stop"
    );
    edit(&rig);
    let process = new_core(&mut rig, changed_read);
    let (events, audit) = (process.bus.subscribe(), process.bus.subscribe());
    Stopped {
        rig,
        run,
        call,
        old_session,
        sent_before,
        process,
        events,
        audit,
    }
}

/// A run held like [`held`] by a core that knows the build it runs, so that the session's record
/// holds the evidence of the catalog it was sent.
async fn held_with_catalog_evidence() -> Held {
    let mut registry = None;
    let rig = Rig::start_observing_mcp_with(gate_on_read(&mut registry))
        .await
        .with_storage();
    let registry = registry.unwrap();
    rig.runtime
        .set_running_build_for_fixture("unactivated-build")
        .unwrap();
    let mut events = rig.bus.subscribe();
    let mut asked = rig.bus.subscribe();
    let run = rig
        .runtime
        .delegate_chat(THREAD, Role::Worker, GOAL.to_owned(), run_config())
        .unwrap();
    until_approval(&mut events).await;
    until_approval(&mut asked).await;
    held_of(rig, run, registry, asked, 1, 0, 0)
}

fn user_message(process: &Process, run: RunId, text: &str) {
    process
        .runtime
        .continue_goal_with_model_update(
            run,
            text.into(),
            run_config(),
            runtime::ModelPreferenceUpdate::Keep,
        )
        .unwrap();
}

/// The user's Continue with an empty composer. Returns the refusal it observed.
fn user_continue(process: &Process, run: RunId) -> Option<u64> {
    let observation = process.runtime.observe_chat_resume(run).confirming_stop();
    let observed = observation.observed_refusal();
    process
        .runtime
        .resume_chat_observed(run, run_config(), observation)
        .unwrap();
    observed
}

/// The reason `run` ended in the error phase with.
async fn error_reason_of(events: &mut event_bus::EventReceiver, run: RunId) -> String {
    loop {
        let event = events.recv().await.expect("the bus stays open");
        if let event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            reason,
            ..
        }) = &event.kind
            && run_id == &run.to_string()
        {
            if *to == AgentRunPhase::Error {
                return reason.clone().unwrap_or_default();
            }
            assert!(
                !matches!(to, AgentRunPhase::Done | AgentRunPhase::Stopped),
                "the run ended as {to:?}: {event:?}"
            );
        }
    }
}

fn compactions(events: &[event_bus::Event]) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(
                &event.kind,
                event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted { .. })
            )
        })
        .count()
}

/// The run ends refused with its finished batch kept: nothing was sent, summarized or run again,
/// and no refusal is held. Returns the reason.
async fn assert_refused_as_before(stopped: &mut Stopped) -> String {
    let run = stopped.run;
    let reason = error_reason_of(&mut stopped.events, run).await;
    sdk::wait_retired().await;
    stopped.rig.settle().await;
    assert_eq!(stopped.rig.mock.requests().len(), stopped.sent_before);
    assert_eq!(stopped.rig.executed.count(), 1, "{} ran once", stopped.call);
    let (seen, lag) = stopped.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert_eq!(compactions(&seen), 0, "no summary");
    assert!(!started_calls(&seen).contains(&stopped.call));
    assert_eq!(current_refusal(&run.to_string()), None, "no hold");
    reason
}

/// The one boundary of the finished batch, after a trigger that was just given: a host summary
/// replaces the old session on a new one, B holds the goal, the checkpoint and `input`, B's own
/// call is paired in the request after it, and every later request reuses what was sent. The
/// stored call is not run again.
async fn assert_summarized(mut stopped: Stopped, input: Option<&str>, hold: Arc<Hold>) {
    let run = stopped.run;
    let sent_before = stopped.sent_before;
    tokio::time::timeout(std::time::Duration::from_secs(60), hold.reached())
        .await
        .expect("B's call reached the host");
    assert_eq!(stopped.rig.mock.requests().len(), sent_before + 1);
    let host_b = host_input(&stopped.process, run);
    hold.release();
    until_phase(&mut stopped.events, run, AgentRunPhase::Waiting).await;
    let requests = stopped.rig.mock.requests();
    assert_eq!(requests.len(), sent_before + 2, "B, then N");
    let (b, n) = (
        requests[sent_before].clone(),
        requests[sent_before + 1].clone(),
    );
    assert_eq!(b.message_count, 1, "{:?}", b.body["messages"]);

    let copy = stopped.rig.copy_of(run).expect("the run has a copy");
    let binding = binding_of(&copy);
    let new_session = binding["session_id"].as_str().unwrap().to_owned();
    assert_ne!(new_session, stopped.old_session, "a new session");
    let transition = &binding["transition"];
    let checkpoint = format!("ckpt-{run}-0");
    assert_eq!(transition["method"], "host_summary");
    assert_eq!(transition["replaced"], stopped.old_session);
    assert_eq!(transition["checkpoint"], checkpoint);
    assert_eq!(
        transition["reasons"],
        json!(["unactivated", "completed_batch", "compaction"])
    );
    assert_eq!(transition["finding"], "completed_batch:tools_applied");

    // The host's input of B is the stored history's projection: the goal, the checkpoint over the
    // one stored call at its stored place, and the input that woke the run, once.
    let raw = stored_messages(stopped.rig.dir.path(), run);
    let position = raw
        .iter()
        .filter(|message| message["role"] != "system")
        .position(|message| {
            message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|block| {
                    block["type"] == "tool_result" && block["tool_call_id"] == stopped.call
                })
        })
        .expect("the history holds the call's result");
    let call = &stopped.call;
    let user = |texts: Vec<String>| providers::Message {
        role: providers::Role::User,
        content: texts
            .into_iter()
            .map(|text| providers::ContentBlock::Text { text })
            .collect(),
    };
    let mut checkpoint_blocks = vec![format!(
        "[COMPACTION CHECKPOINT {checkpoint}]\n{NOTICE}\n## 完了済み結果（1 件）\n\
         ### 1/1 呼出し=\"{call}\" 名前=\"read\" 結果=completed 対象={{\"path\":\"a.txt\"}} 原本=history_read(source=self, offset={position})\n\
         > contents of a.txt\n"
    )];
    checkpoint_blocks.extend(input.map(str::to_owned));
    let projected = vec![user(vec![GOAL.to_owned()]), user(checkpoint_blocks)];
    let conversation = |input: &runtime::quiesce::ProviderInput| {
        input
            .request
            .messages
            .iter()
            .filter(|message| message.role != providers::Role::System)
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(conversation(&host_b), projected);
    assert_eq!(host_b.affinity_key, run.to_string(), "the run's affinity");

    // The new session's MCP server lists the current catalog only.
    let listed = mcp_lists(&copy.join("stage").join(&new_session));
    assert!(!listed.is_empty(), "the new session's CLI listed the tools");
    for list in &listed {
        assert_eq!(list, &mcp_tools(&host_b.request.tools));
    }
    // B made one call of its own, the only one the wire holds, and its result.
    let [(made, result)]: [(String, String); 1] =
        pairing(&n).try_into().expect("B's call and its result");
    assert_ne!(&made, call);
    assert_eq!(result, "contents of a.txt");
    assert_eq!(stopped.rig.executed.count(), 2, "the stored call ran once");

    let host_n = host_input(&stopped.process, run);
    let instructions = vec![
        host_n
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
    ];
    assert_eq!(host_continuity_broken_with(&b, &n, &instructions), None);
    assert!(
        reuses_previous_input(&b, &n),
        "N reused {} of {} bytes",
        n.cached_bytes,
        b.prompt_bytes
    );

    turn(&stopped.process, &mut stopped.events, run, NEXT).await;
    let requests = stopped.rig.mock.requests();
    assert_eq!(requests.len(), sent_before + 3);
    let next = requests.last().unwrap();
    assert_eq!(host_continuity_broken_with(&n, next, &instructions), None);
    assert!(
        reuses_previous_input(&n, next),
        "the next turn reused {} of {} bytes",
        next.cached_bytes,
        n.prompt_bytes
    );
    assert_eq!(binding_of(&copy)["session_id"], new_session.as_str());
    let (seen, lag) = stopped.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert_eq!(compactions(&seen), 1, "one summary");
    assert!(
        !started_calls(&seen).contains(call),
        "no call dispatched again"
    );

    stopped.process.runtime.cancel(run).unwrap();
    stopped.process.runtime.wait(run).await.unwrap();
    stopped.rig.settle().await;
}

// Given: a root stopped cleanly right after its batch and brought up with no activation
// When: its user sends it a message
// Then: one host summary continues it on a new session carrying the message once; nothing is run
//       or sent again, and the boundary's requests reuse their prefix
#[tokio::test(flavor = "multi_thread")]
async fn a_users_message_summarizes_the_applied_batch_without_an_activation() {
    let held = held().await;
    let stopped = stopped_after_batch(held).await;
    let hold = stopped.rig.executed.hold_at(2);
    user_message(&stopped.process, stopped.run, INPUT);
    assert_summarized(stopped, Some(INPUT), hold).await;
}

// Given: the same stop
// When: its user continues it with an empty composer
// Then: the same one summary continues it, with no input of its own
#[tokio::test(flavor = "multi_thread")]
async fn a_users_empty_continue_summarizes_the_applied_batch_without_an_activation() {
    let held = held().await;
    let stopped = stopped_after_batch(held).await;
    let hold = stopped.rig.executed.hold_at(2);
    assert_eq!(user_continue(&stopped.process, stopped.run), None);
    assert_summarized(stopped, None, hold).await;
}

// Given: an idle chat with no unreturned batch, stopped cleanly and brought up with no activation
// When: its user sends it a message
// Then: its own session is resumed in place: no summary, the same session, and the earlier request
//       is reused
#[tokio::test(flavor = "multi_thread")]
async fn a_message_to_an_idle_root_without_a_batch_resumes_its_session() {
    let mut rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let (run, original, session) = chat_with_history(&rig, &mut events).await;
    stop_cleanly(&rig, &rig.runtime, &[run], || {}).await;
    let process = new_core(&mut rig, false);
    let (mut events, mut audit) = (process.bus.subscribe(), process.bus.subscribe());
    user_message(&process, run, INPUT);
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;

    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 4);
    let next = requests.last().unwrap();
    assert_eq!(host_continuity_broken(&original, next), None);
    assert!(reuses_previous_input(&original, next));
    let binding = binding_of(&rig.copy_of(run).unwrap());
    assert_eq!(binding["session_id"], session);
    assert!(binding["transition"].is_null(), "{binding}");
    let (seen, lag) = audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert_eq!(compactions(&seen), 0);
    process.runtime.cancel(run).unwrap();
    process.runtime.wait(run).await.unwrap();
    rig.settle().await;
}

// Given: a root stopped right after its batch, with the evidence on its intent
// When: something that is not its user wakes it: a runtime wake, or a resume with no mark
// Then: it is refused as before, with nothing summarized, sent or run again
#[tokio::test(flavor = "multi_thread")]
async fn a_wake_that_is_not_the_user_takes_no_batch_summary() {
    for wake in [true, false] {
        let held = held().await;
        let mut stopped = stopped_after_batch(held).await;
        let runtime = &stopped.process.runtime;
        if wake {
            runtime.wake_chat(stopped.run, run_config()).unwrap();
        } else {
            runtime.resume_chat(stopped.run, run_config()).unwrap();
        }
        let reason = assert_refused_as_before(&mut stopped).await;
        assert!(
            reason.contains("its SDK session cannot be resumed with them"),
            "{reason}"
        );
        let copy = stopped.rig.copy_of(stopped.run);
        assert!(
            copy.is_none_or(|copy| binding_of(&copy)["transition"].is_null()),
            "no boundary (wake: {wake})"
        );
    }
}

// Given: the same stop, whose intent names the safe point before a model request instead (a later
//        execution of a run can write that one too)
// When: its user sends it a message
// Then: nothing shows the batch was never returned: it is refused as before
#[tokio::test(flavor = "multi_thread")]
async fn a_checkpoint_before_a_model_request_is_no_evidence_for_a_user() {
    let held = held().await;
    let run = held.run;
    let mut stopped = stopped_with(held, false, |rig| {
        let mut intent = stored_intent(rig, run);
        intent["checkpoint"]["boundary"] = json!("before_model_request");
        let conn = rusqlite::Connection::open(rig.dir.path().join("sdk-e2e.db")).unwrap();
        conn.execute(
            "UPDATE resume_intents SET payload=?1 WHERE run_id=?2",
            [intent.to_string(), run.to_string()],
        )
        .unwrap();
    })
    .await;
    user_message(&stopped.process, run, INPUT);
    let reason = assert_refused_as_before(&mut stopped).await;
    assert!(
        reason.contains("its SDK session cannot be resumed with them"),
        "{reason}"
    );
}

// Given: the same stop, brought up by a build that ships another `read` schema
// When: its user sends it a message
// Then: a catalog difference beside the batch is refused, with no summary and no held refusal
#[tokio::test(flavor = "multi_thread")]
async fn a_catalog_difference_beside_the_batch_is_refused_without_a_hold() {
    let held = held().await;
    let mut stopped = stopped_with(held, true, |_| {}).await;
    user_message(&stopped.process, stopped.run, INPUT);
    let reason = assert_refused_as_before(&mut stopped).await;
    assert!(
        reason.contains("cannot be resumed") || reason.contains("tool catalog"),
        "{reason}"
    );
}

// Given: the same stop, whose launch record is gone so that the old session's stop cannot be
//        confirmed
// When: its user sends it a message, and then continues it explicitly in the same core
// Then: the message's summary is refused for the stop, with nothing written; the Continue
//       confirms it and the one summary of the batch goes through, carrying the message
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_summary_refused_for_the_stop_goes_through_after_continue() {
    let held = held().await;
    let copy = held.old_copy.clone();
    let mut stopped = stopped_with(held, false, |_| drop_the_launch_record(&copy)).await;
    let run = stopped.run;
    let before = records(&stopped.rig.copy_of(run).unwrap());
    user_message(&stopped.process, run, INPUT);
    let reason = error_reason_of(&mut stopped.events, run).await;
    sdk::wait_retired().await;
    stopped.rig.settle().await;
    assert!(reason.contains(STOP_UNCONFIRMED_TAG), "{reason}");
    assert!(reason.contains("completed tool batch"), "{reason}");
    assert_eq!(stopped.rig.mock.requests().len(), stopped.sent_before);
    assert_eq!(records(&stopped.rig.copy_of(run).unwrap()), before);
    let refusal = current_refusal(&run.to_string()).expect("the refusal is held");
    let (seen, lag) = stopped.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert_eq!(compactions(&seen), 0);

    let hold = stopped.rig.executed.hold_at(2);
    assert_eq!(user_continue(&stopped.process, run), Some(refusal));
    assert_summarized(stopped, Some(INPUT), hold).await;
}

#[derive(Clone, Copy, Debug)]
enum Change {
    AnotherVerifiedBinding,
    UnreadableBinding,
    AnotherAccount,
}

// Given: a batch summary refused for the old session's stop, and a limit of one resident place
//        that someone else holds, so that the confirmed retry waits for its place
// When: while it waits, the session record becomes another one that still verifies, one that
//       cannot be read, or one of another account
// Then: the held retry is bound to the record the refusal verified: nothing is staged, sent or
//       committed and the number is spent; the original record does not bring the number back,
//       and the next refusal has a new one
#[tokio::test(flavor = "multi_thread")]
async fn a_held_batch_retry_never_goes_over_a_changed_record() {
    for change in [
        Change::AnotherVerifiedBinding,
        Change::UnreadableBinding,
        Change::AnotherAccount,
    ] {
        changed_record_is_refused(change).await;
    }
}

async fn changed_record_is_refused(change: Change) {
    let held = held_with_catalog_evidence().await;
    let copy = held.old_copy.clone();
    let launch = std::cell::RefCell::new(None);
    let mut stopped = stopped_with(held, false, |_| {
        *launch.borrow_mut() = std::fs::read(copy.join("launch.json")).ok();
        drop_the_launch_record(&copy);
    })
    .await;
    let launch = launch.into_inner().expect("the launch record was there");
    let (run, sent_before) = (stopped.run, stopped.sent_before);
    let spent_of = || stop_hold_for_tests(&run.to_string()).expect("the run holds a refusal");
    user_message(&stopped.process, run, INPUT);
    let reason = error_reason_of(&mut stopped.events, run).await;
    assert!(
        reason.contains(STOP_UNCONFIRMED_TAG),
        "{change:?}: {reason}"
    );
    sdk::wait_retired().await;
    stopped.rig.settle().await;
    let first = spent_of();
    assert!(first.facts > 0 && first.verified, "{first:?}");
    let original = std::fs::read(copy.join("binding.json")).unwrap();

    sdk::set_max_resident_sessions(1);
    let permit = sdk::ResidentPermit::admit().expect("the table is empty");
    assert_eq!(user_continue(&stopped.process, run), Some(first.refusal));
    resident_summary::until_queued_for_place_on(&stopped.process.runtime, &mut stopped.events, run)
        .await;
    let mut changed: Value = serde_json::from_slice(&original).unwrap();
    let write = |record: &Value| {
        std::fs::write(
            copy.join("binding.json"),
            serde_json::to_vec_pretty(record).unwrap(),
        )
        .unwrap();
    };
    match change {
        Change::AnotherVerifiedBinding => {
            assert!(
                changed.get("catalog_evidence").is_some(),
                "the record holds catalog evidence: {changed}"
            );
            changed["catalog_evidence"]["body"] = json!({"edited": true});
            write(&changed);
            std::fs::write(copy.join("launch.json"), &launch).unwrap();
        }
        Change::UnreadableBinding => {
            std::fs::remove_file(copy.join("binding.json")).unwrap();
            std::fs::create_dir(copy.join("binding.json")).unwrap();
        }
        Change::AnotherAccount => {
            changed["account"] = json!("another-account");
            write(&changed);
        }
    }
    let changed_records = records(&copy);
    let (_, lag) = stopped.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    drop(permit);
    let reason = error_reason_of(&mut stopped.events, run).await;
    sdk::wait_retired().await;
    stopped.rig.settle().await;
    match change {
        Change::AnotherVerifiedBinding => assert!(
            reason.contains("not the one the refused recovery verified"),
            "{reason}"
        ),
        Change::UnreadableBinding => assert!(reason.contains("cannot be read"), "{reason}"),
        Change::AnotherAccount => assert!(reason.contains("account"), "{reason}"),
    }
    assert_eq!(stopped.rig.mock.requests().len(), sent_before);
    assert_eq!(records(&copy), changed_records, "nothing was written");
    let (seen, lag) = stopped.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert_eq!(compactions(&seen), 0, "nothing was committed");
    let spent = spent_of();
    assert_eq!(spent.refusal, first.refusal, "no new refusal");
    assert!(spent.spent, "{spent:?}");

    // The original record is back: the spent number does not come back with it.
    if matches!(change, Change::UnreadableBinding) {
        std::fs::remove_dir(copy.join("binding.json")).unwrap();
    }
    std::fs::write(copy.join("binding.json"), &original).unwrap();
    drop_the_launch_record(&copy);
    assert_eq!(user_continue(&stopped.process, run), Some(first.refusal));
    assert_eq!(spent_of().granted, None);
    let reason = error_reason_of(&mut stopped.events, run).await;
    assert!(reason.contains(STOP_UNCONFIRMED_TAG), "{reason}");
    sdk::wait_retired().await;
    stopped.rig.settle().await;
    assert!(spent_of().refusal > first.refusal, "a new number");
    assert_eq!(stopped.rig.mock.requests().len(), sent_before);
    assert_eq!(
        binding_of(&copy)["session_id"],
        stopped.old_session.as_str()
    );
    assert_eq!(stopped.rig.executed.count(), 1);
    stopped.process.runtime.cancel(run).ok();
    stopped.rig.settle().await;
}

// Given: an empty Continue of the stopped root whose summary waits for a resident place
// When: the evidence on the stored intent is read, and the core stops and another one continues
//       the run again
// Then: the admission had already used up the evidence, before anything ran; the later core takes
//       no batch summary, and sends and runs nothing
// One thread: the stop's synchronous calls then give the waiting run no turn in which to
// acknowledge the quiesce, which would write a new checkpoint.
#[tokio::test]
async fn the_admission_uses_up_the_evidence_before_anything_runs() {
    let held = held().await;
    let mut stopped = stopped_after_batch(held).await;
    let run = stopped.run;
    sdk::set_max_resident_sessions(1);
    let permit = sdk::ResidentPermit::admit().expect("the table is empty");
    assert_eq!(user_continue(&stopped.process, run), None);
    resident_summary::until_queued_for_place_on(&stopped.process.runtime, &mut stopped.events, run)
        .await;
    assert_eq!(stored_intent(&stopped.rig, run)["checkpoint"], Value::Null);
    assert_eq!(stopped.rig.mock.requests().len(), stopped.sent_before);

    // The stop retires the run while it waits, before it could acknowledge a quiesce.
    let runtime = &stopped.process.runtime;
    let attempt = runtime.begin_restart_quiesce().unwrap();
    runtime
        .fail_restart_attempt(&attempt, "the quiesce failed before the run acknowledged")
        .unwrap();
    let stop = runtime.begin_clean_stop().unwrap();
    runtime.retire_clean_stop(&stop).unwrap();
    runtime.join_clean_stop_runs().await.unwrap();
    drop(permit);
    sdk::suspend_all().await;
    stopped.rig.settle().await;
    assert_eq!(stored_intent(&stopped.rig, run)["checkpoint"], Value::Null);

    let process = new_core(&mut stopped.rig, false);
    stopped.events = process.bus.subscribe();
    stopped.audit = process.bus.subscribe();
    stopped.process = process;
    assert_eq!(user_continue(&stopped.process, run), None);
    let reason = assert_refused_as_before(&mut stopped).await;
    assert!(
        reason.contains("its SDK session cannot be resumed with them"),
        "{reason}"
    );
}

// Given: a parent and its child, the child stopped right after its batch, both brought up with no
//        activation
// When: the parent, continued by its user, sends the child a message
// Then: the child is not the user's wake: it takes no batch summary and is refused as before, its
//       call not run again
#[tokio::test(flavor = "multi_thread")]
async fn a_parents_send_to_a_stopped_child_takes_no_batch_summary() {
    let mut registry = None;
    let mut rig = Rig::start_observing_mcp_with(gate_on_read(&mut registry))
        .await
        .with_storage();
    let registry = registry.unwrap();
    let mut events = rig.bus.subscribe();
    let parent = rig.chat_as(Role::Orchestrator, THREAD, "start");
    until_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    let mut asked = rig.bus.subscribe();
    let child = rig
        .runtime
        .delegate_background_as_child(parent, Role::Worker, GOAL, run_config())
        .unwrap();
    until_approval(&mut asked).await;
    let child_copy = rig.copy_of(child).expect("the child has a copy");
    let child_session = binding_of(&child_copy)["session_id"].clone();
    let approvals = rig.bus.subscribe();
    stop_cleanly(&rig, &rig.runtime, &[parent, child], || {
        approve(&registry, 1, approvals)
    })
    .await;
    assert_eq!(
        stored_intent(&rig, child)["checkpoint"]["boundary"],
        "tools_applied"
    );
    let executed = rig.executed.count();
    let process = new_core(&mut rig, false);
    let mut events = process.bus.subscribe();
    let mut audit = process.bus.subscribe();
    let message = format!(r#"go [call-tool:send:{{"run_id":"{child}","message":"go on"}}]"#);
    user_message(&process, parent, &message);
    let reason = error_reason_of(&mut events, child).await;
    assert!(
        reason.contains("its SDK session cannot be resumed with them"),
        "{reason}"
    );
    process.runtime.cancel(parent).unwrap();
    process.runtime.wait(parent).await.unwrap();
    sdk::wait_retired().await;
    rig.settle().await;
    assert_eq!(rig.executed.count(), executed, "the stored call ran once");
    let (seen, lag) = audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert_eq!(compactions(&seen), 0, "no summary");
    assert_eq!(current_refusal(&child.to_string()), None, "no hold");
    if let Some(copy) = rig.copy_of(child) {
        let binding = binding_of(&copy);
        assert_eq!(binding["session_id"], child_session);
        assert!(binding["transition"].is_null(), "{binding}");
    }
}
