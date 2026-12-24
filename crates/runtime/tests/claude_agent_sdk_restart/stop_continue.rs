//! The restart summary of a run whose old session's stop cannot be confirmed is refused with the
//! run's records kept, and the user's explicit Continue (ContinueChat) confirms that refusal once: the run
//! then takes the summary and goes on as after any restart summary. Assertions on the wire are on
//! the bytes the loopback mock received.
use super::*;
use sdk::{
    IdentityRecord, STOP_UNCONFIRMED_TAG, STOP_UNREADABLE_TAG, current_refusal,
    fail_next_identity_read_for_tests, stop_hold_for_tests,
};

const INPUT: &str = "after the loss";

/// The copy is lost and so is the record of the old session's processes: the stop of that session
/// cannot be confirmed from what the core holds.
pub(super) fn lose_the_copy_and_the_launch_record(copy: &std::path::Path) {
    lose_the_copy(copy);
    drop_the_launch_record(copy);
}

pub(super) fn drop_the_launch_record(copy: &std::path::Path) {
    let _ = std::fs::remove_file(copy.join("launch.json"));
}

/// A chat with a tool call and result in its history, stopped cleanly and sealed, whose copy
/// `edit` changes while the core is down, brought up by a new process. Returns once the run is
/// waiting again.
async fn cold_boot_edited(edit: &dyn Fn(&std::path::Path)) -> Restarted {
    restart_over_edited_copy(edit, None, false, true).await
}

/// What the run's records of the old session hold, byte for byte.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Records {
    binding: Option<Vec<u8>>,
    launch: Option<Vec<u8>>,
    intent: Option<Vec<u8>>,
}

pub(super) fn records(copy: &std::path::Path) -> Records {
    let read = |name: &str| std::fs::read(copy.join(name)).ok();
    Records {
        binding: read("binding.json"),
        launch: read("launch.json"),
        intent: read("intent.json"),
    }
}

/// The reasons the run ended in the error phase with, in the order they were published.
fn error_reasons(events: &[event_bus::Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                to: AgentRunPhase::Error,
                reason,
                ..
            }) => reason.clone(),
            _ => None,
        })
        .collect()
}

fn stop_diagnostics(events: &[event_bus::Event]) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(&event.kind, event_bus::EventKind::Diagnostic(diagnostic)
                if diagnostic.code == event_bus::event::diagnostic_codes::PROVIDER_STOP_UNCONFIRMED)
        })
        .count()
}

async fn wait_for_error(restarted: &mut Restarted) {
    let run = restarted.run;
    error_of(&mut restarted.events, run).await;
}

async fn error_of(events: &mut event_bus::EventReceiver, run: RunId) {
    loop {
        let event = events.recv().await.expect("the bus stays open");
        if let event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            ..
        }) = &event.kind
            && run_id == &run.to_string()
        {
            if *to == AgentRunPhase::Error {
                return;
            }
            assert!(
                !matches!(to, AgentRunPhase::Done | AgentRunPhase::Stopped),
                "the run ended as {to:?}, not as a refused summary: {event:?}"
            );
        }
    }
}

/// The run ends in the error phase because its restart summary was refused for its old session's
/// stop: nothing reached the model, its dir stays and its records are the bytes they were before
/// (`before`), and exactly one stop diagnostic was shown. Returns the reason the run ended with.
pub(super) async fn expect_refusal(
    restarted: &mut Restarted,
    before: &Records,
    sent_before: usize,
) -> (String, Vec<event_bus::Event>) {
    let run = restarted.run;
    wait_for_error(restarted).await;
    sdk::wait_retired().await;
    restarted.rig.settle().await;
    let copy = restarted.rig.copy_of(run).expect("the run's dir stays");
    assert_eq!(restarted.rig.mock.requests().len(), sent_before);
    assert_eq!(
        &records(&copy),
        before,
        "the refusal wrote nothing: binding, launch and intent are the same bytes"
    );
    let (seen, lag) = restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert!(
        !seen.iter().any(|event| matches!(
            &event.kind,
            event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted { .. })
        )),
        "nothing was compacted"
    );
    let [reason] = error_reasons(&seen).try_into().expect("one ending");
    assert_eq!(stop_diagnostics(&seen), 1, "one diagnostic");
    (reason, seen)
}

/// The user's input reaches the run, whose restart summary is refused for its old session's stop.
pub(super) async fn refused_input(
    restarted: &mut Restarted,
    text: &str,
    sent_before: usize,
) -> (String, Vec<event_bus::Event>) {
    let run = restarted.run;
    let before = records(&restarted.rig.copy_of(run).expect("the run has a copy"));
    restarted
        .process
        .runtime
        .send_message(run, text.into())
        .unwrap();
    expect_refusal(restarted, &before, sent_before).await
}

/// The user's Continue (ContinueChat) for the refusal they observed: the observation is taken after the
/// refusal and marked as the explicit action. Returns the refusal that was observed.
pub(super) fn continue_after_observing(restarted: &Restarted) -> Option<u64> {
    let runtime = &restarted.process.runtime;
    let observation = runtime.observe_chat_resume(restarted.run).confirming_stop();
    let observed = observation.observed_refusal();
    runtime
        .resume_chat_observed(restarted.run, run_config(), observation)
        .unwrap();
    observed
}

/// The run waits after a Continue (ContinueChat) with the summary made for the input it kept; input is sent
/// only when nothing reached the model yet.
async fn until_waiting_after_continue(restarted: &mut Restarted, sent_before: usize) {
    let run = restarted.run;
    until_phase(&mut restarted.events, run, AgentRunPhase::Waiting).await;
    if restarted.rig.mock.requests().len() == sent_before {
        turn(&restarted.process, &mut restarted.events, run, INPUT).await;
    }
}

/// The refusal the run holds, with its number.
fn held(run: RunId) -> sdk::StopHoldView {
    stop_hold_for_tests(&run.to_string()).expect("the run holds a refusal")
}

// Given: a cold boot of a chat whose transcript copy was lost and whose launch record is gone, so
//        that the old session's stop cannot be confirmed
// When: the run gets its next input, and the user then continues it explicitly
// Then: the input ends the run with a refusal that names Continue and nothing is sent or
//       written; the explicit Continue (ContinueChat) observed after that refusal lets the one summary
//       through, and the run goes on as after any restart summary (see `assert_b_after_summary`)
#[tokio::test(flavor = "multi_thread")]
async fn an_unconfirmed_stop_refuses_the_summary_and_continue_recovers_it() {
    let mut restarted = cold_boot_edited(&lose_the_copy_and_the_launch_record).await;
    let (run, sent_before) = (restarted.run, restarted.rig.mock.requests().len());
    assert_eq!(sent_before, 3);

    let (reason, _) = refused_input(&mut restarted, INPUT, sent_before).await;
    assert!(reason.contains(STOP_UNCONFIRMED_TAG), "{reason}");
    assert!(reason.contains("press Continue"), "{reason}");
    assert!(reason.contains("only inside this core"), "{reason}");
    let refusal = current_refusal(&run.to_string()).expect("the refusal is held");

    assert_eq!(continue_after_observing(&restarted), Some(refusal));
    until_waiting_after_continue(&mut restarted, sent_before).await;
    assert_b_after_summary(restarted, "copy_missing", false, sent_before).await;
}

// Given: a refusal, and a grant side that cannot read the run's session record when the user's
//        Continue (ContinueChat) is made (a transient failure)
// When: the user continues, the run re-enters and is refused again, and the user continues again
// Then: the first Continue (ContinueChat) grants nothing (its refusal is spent, and the facts the refusal kept
//       are the ones the verified record held, so the run re-enters with them); the second
//       refusal has a new number, and its confirmation recovers the run on the old session's
//       replacement as in the plain case
#[tokio::test(flavor = "multi_thread")]
async fn a_transient_failure_at_the_confirmation_costs_one_more_refusal_not_the_recovery() {
    let mut restarted = cold_boot_edited(&lose_the_copy_and_the_launch_record).await;
    let (run, sent_before) = (restarted.run, restarted.rig.mock.requests().len());
    refused_input(&mut restarted, INPUT, sent_before).await;
    let first = held(run).refusal;

    fail_next_identity_read_for_tests(&run.to_string(), IdentityRecord::Binding);
    let before = records(&restarted.rig.copy_of(run).unwrap());
    assert_eq!(continue_after_observing(&restarted), Some(first));
    let (reason, _) = expect_refusal(&mut restarted, &before, sent_before).await;
    assert!(reason.contains(STOP_UNCONFIRMED_TAG), "{reason}");
    let second = held(run);
    assert!(second.refusal > first, "a new number: {second:?}");
    assert_eq!(second.granted, None);

    assert_eq!(continue_after_observing(&restarted), Some(second.refusal));
    until_waiting_after_continue(&mut restarted, sent_before).await;
    assert_b_after_summary(restarted, "copy_missing", false, sent_before).await;
}

// Given: a refusal whose grant-side read of the session record failed when it was made, so that
//        its explanation says the record cannot be read
// When: the user continues it, and then continues the refusal that follows
// Then: the first refusal is no recoverable one (no confirmation is offered, none is granted) but
//       the verified facts survive: the run re-enters with them, is refused with a new number, and
//       that refusal's confirmation recovers the run
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_when_the_refusal_is_made_keeps_the_facts_for_the_next_one() {
    let mut restarted = cold_boot_edited(&lose_the_copy_and_the_launch_record).await;
    let (run, sent_before) = (restarted.run, restarted.rig.mock.requests().len());

    fail_next_identity_read_for_tests(&run.to_string(), IdentityRecord::Binding);
    let (reason, _) = refused_input(&mut restarted, INPUT, sent_before).await;
    assert!(reason.contains(STOP_UNREADABLE_TAG), "{reason}");
    assert!(
        !reason.contains("press Continue"),
        "no confirmation is offered: {reason}"
    );
    let first = held(run);
    assert!(first.binding_unconfirmable && first.verified, "{first:?}");

    let before = records(&restarted.rig.copy_of(run).unwrap());
    assert_eq!(continue_after_observing(&restarted), Some(first.refusal));
    assert_eq!(held(run).granted, None, "nothing was granted");
    let (reason, _) = expect_refusal(&mut restarted, &before, sent_before).await;
    assert!(reason.contains(STOP_UNCONFIRMED_TAG), "{reason}");
    let second = held(run);
    assert!(second.refusal > first.refusal, "a new number: {second:?}");

    assert_eq!(continue_after_observing(&restarted), Some(second.refusal));
    until_waiting_after_continue(&mut restarted, sent_before).await;
    assert_b_after_summary(restarted, "copy_missing", false, sent_before).await;
}

// Given: a refused restart summary
// When: a plain message (not a Continue) is sent to the run, and the user then continues it
//       explicitly
// Then: the message is no confirmation: the run is refused again with a new number and nothing
//       granted (a diagnostic more, nothing sent), the message kept in the history; the explicit
//       Continue (ContinueChat) then recovers it with one summary, which carries the message
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_message_is_no_confirmation() {
    const PLAIN: &str = "a plain follow-up";
    let mut restarted = cold_boot_edited(&lose_the_copy_and_the_launch_record).await;
    let (run, sent_before) = (restarted.run, restarted.rig.mock.requests().len());
    let session_before = restarted.session_before.clone();
    refused_input(&mut restarted, INPUT, sent_before).await;
    let first = held(run).refusal;

    let before = records(&restarted.rig.copy_of(run).unwrap());
    restarted
        .process
        .runtime
        .continue_goal_with_model_update(
            run,
            PLAIN.into(),
            run_config(),
            runtime::ModelPreferenceUpdate::Keep,
        )
        .unwrap();
    expect_refusal(&mut restarted, &before, sent_before).await;
    let second = held(run);
    assert!(second.refusal > first, "a new number: {second:?}");
    assert_eq!(second.granted, None);

    assert_eq!(continue_after_observing(&restarted), Some(second.refusal));
    until_phase(&mut restarted.events, run, AgentRunPhase::Waiting).await;
    let copy = restarted.rig.copy_of(run).unwrap();
    let binding = binding_of(&copy);
    assert_eq!(binding["transition"]["method"], "host_summary");
    assert_eq!(binding["transition"]["replaced"], session_before);
    let requests = restarted.rig.mock.requests();
    let b = requests[sent_before].clone();
    assert_eq!(b.message_count, 1, "{:?}", b.body["messages"]);
    let texts = host_first_input_texts(&b).join("\n");
    assert!(texts.contains(PLAIN), "{texts}");
    let (seen, lag) = restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    let compacted = seen
        .iter()
        .filter(|event| {
            matches!(
                &event.kind,
                event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted { .. })
            )
        })
        .count();
    assert_eq!(compacted, 1, "one summary");
    finish(restarted).await;
}

// Given: a refusal of the restart summary of a lost copy, and a limit of one resident place that
//        someone else holds, so that the confirmed summary waits for its place
// When: while it waits, the session record the refusal was made over becomes another one that
//       still verifies (another catalog evidence body), one that cannot be read, or one that
//       fails its verification (another account)
// Then: the facts the refusal kept are never used on another record: nothing is staged, sent or
//       committed, and the old number is spent (the changed record is refused for its own
//       reason, or by the stale-record refusal); the original record, observed again, does not
//       bring the old number back: the next refusal has a new number
#[tokio::test(flavor = "multi_thread")]
async fn held_facts_never_carry_to_a_changed_binding_even_with_stop_evidence() {
    for change in [
        Change::AnotherVerifiedBinding,
        Change::UnreadableBinding,
        Change::AnotherAccount,
    ] {
        changed_binding_is_never_given_held_facts(change).await;
    }
}

#[derive(Clone, Copy, Debug)]
enum Change {
    AnotherVerifiedBinding,
    UnreadableBinding,
    AnotherAccount,
}

/// [`cold_boot_edited`] for a chat whose old session's record holds the evidence of the catalog it was
/// sent (the old core knows the build it runs).
async fn cold_boot_with_catalog_evidence(edit: &dyn Fn(&std::path::Path)) -> Restarted {
    let rig = Rig::start_observing_mcp().await.with_storage();
    rig.runtime
        .set_running_build_for_fixture("stop-continue-build")
        .unwrap();
    let mut events = rig.bus.subscribe();
    let (run, original, session_before) = chat_with_history(&rig, &mut events).await;
    let cold = Cold {
        consume_evidence: true,
        edit_copy: Some(edit),
        ..Cold::default()
    };
    let mut restarted = cold_boot_of(rig, run, original, session_before, cold, || {}).await;
    until_phase(&mut restarted.events, run, AgentRunPhase::Waiting).await;
    restarted
}

async fn changed_binding_is_never_given_held_facts(change: Change) {
    let launch = std::cell::RefCell::new(None);
    let edit = |copy: &std::path::Path| {
        *launch.borrow_mut() = std::fs::read(copy.join("launch.json")).ok();
        lose_the_copy_and_the_launch_record(copy);
    };
    let mut restarted = cold_boot_with_catalog_evidence(&edit).await;
    let (run, sent_before) = (restarted.run, restarted.rig.mock.requests().len());
    let launch = launch.take().expect("the launch record was there");
    let session_before = restarted.session_before.clone();
    let copy = restarted.rig.copy_of(run).unwrap();
    refused_input(&mut restarted, INPUT, sent_before).await;
    let first = held(run);
    assert!(first.facts > 0 && first.verified, "{first:?}");
    let original = std::fs::read(copy.join("binding.json")).unwrap();

    sdk::set_max_resident_sessions(1);
    let permit = sdk::ResidentPermit::admit().expect("the table is empty");
    assert_eq!(continue_after_observing(&restarted), Some(first.refusal));
    resident_summary::until_queued_for_place_on(
        &restarted.process.runtime,
        &mut restarted.events,
        run,
    )
    .await;
    let mut changed: Value = serde_json::from_slice(&original).unwrap();
    match change {
        Change::AnotherVerifiedBinding => {
            // Another body of the runtime's own catalog record: the record still verifies, and
            // it is not the one the facts were kept over.
            assert!(
                changed.get("catalog_evidence").is_some(),
                "the record holds catalog evidence: {changed}"
            );
            changed["catalog_evidence"]["body"] = json!({"edited": true});
            std::fs::write(
                copy.join("binding.json"),
                serde_json::to_vec_pretty(&changed).unwrap(),
            )
            .unwrap();
            std::fs::write(copy.join("launch.json"), &launch).unwrap();
        }
        Change::UnreadableBinding => {
            std::fs::remove_file(copy.join("binding.json")).unwrap();
            std::fs::create_dir(copy.join("binding.json")).unwrap();
        }
        Change::AnotherAccount => {
            changed["account"] = json!("another-account");
            std::fs::write(
                copy.join("binding.json"),
                serde_json::to_vec_pretty(&changed).unwrap(),
            )
            .unwrap();
        }
    }
    let changed_records = records(&copy);
    drop(permit);
    let requests_before = restarted.rig.mock.requests().len();
    wait_for_error(&mut restarted).await;
    sdk::wait_retired().await;
    restarted.rig.settle().await;
    let (seen, lag) = restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    let reasons = error_reasons(&seen);
    let [reason] = reasons.as_slice() else {
        panic!("one ending: {reasons:?}");
    };
    match change {
        Change::AnotherVerifiedBinding => {
            assert!(
                !reason.contains("cannot be read") && !reason.contains("cannot be parsed"),
                "{reason}"
            );
        }
        Change::UnreadableBinding => assert!(reason.contains("cannot be read"), "{reason}"),
        Change::AnotherAccount => assert!(reason.contains("account"), "{reason}"),
    }
    assert_eq!(restarted.rig.mock.requests().len(), requests_before);
    assert_eq!(requests_before, sent_before);
    assert_eq!(records(&copy), changed_records, "nothing was written");
    assert!(
        !seen.iter().any(|event| matches!(
            &event.kind,
            event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted { .. })
        )),
        "nothing was committed"
    );
    let spent = held(run);
    assert_eq!(spent.refusal, first.refusal, "no new refusal was made");
    assert!(spent.spent, "the number is spent: {spent:?}");

    // The original record is back: the spent number does not come back with it.
    if matches!(change, Change::UnreadableBinding) {
        std::fs::remove_dir(copy.join("binding.json")).unwrap();
    }
    std::fs::write(copy.join("binding.json"), &original).unwrap();
    drop_the_launch_record(&copy);
    assert_eq!(continue_after_observing(&restarted), Some(first.refusal));
    assert_eq!(held(run).granted, None, "the old number is never granted");
    wait_for_error(&mut restarted).await;
    sdk::wait_retired().await;
    restarted.rig.settle().await;
    assert_eq!(held(run).granted, None);
    assert!(held(run).refusal > first.refusal, "a new number");
    assert_eq!(restarted.rig.mock.requests().len(), sent_before);
    assert_eq!(binding_of(&copy)["session_id"], session_before);
    restarted.process.runtime.cancel(run).ok();
    restarted.rig.settle().await;
}

// Given: an Orchestrator held in a `wait` that a cold stop sealed, whose old session's processes
//        cannot be confirmed stopped, restored by a new process
// When: the user writes to it (the sealed wait's summary is refused for the stop, the run ends),
//       and then continues it explicitly
// Then: the run returns to the sealed summary: the wait's recorded result and one host
//       checkpoint, B and N as for any sealed wait (`assert_wait_summarized_after`), and no stored
//       call is dispatched again
#[tokio::test(flavor = "multi_thread")]
async fn a_sealed_wait_refused_for_its_stop_returns_to_the_sealed_summary() {
    let mut held = held_wait_on(Waiting::Events).await;
    held.edit_copy = Some(Box::new(drop_the_launch_record));
    assert_wait_summarized_of(
        held,
        &[],
        Waiting::Events,
        How::Cold,
        Catalog::Same,
        Wake::RefusedUserInput,
        1,
    )
    .await;
}

/// The process that takes the storage over when the core restarts after a refusal: it holds no
/// refusal of the core before it (its records stay on disk), and it restores runs without any
/// restart activation.
pub(super) struct NewCore {
    process: Process,
    events: event_bus::EventReceiver,
    audit: event_bus::EventReceiver,
}

/// The core restarts: its host services are installed again over the same directories and a new
/// runtime opens the same storage, whose `read` has the changed schema when `changed_read`.
pub(super) fn new_core_over(restarted: &Restarted, changed_read: bool) -> NewCore {
    let run = restarted.run;
    restarted.rig.restart_sdk_host();
    assert_eq!(stop_hold_for_tests(&run.to_string()), None);
    assert_eq!(current_refusal(&run.to_string()), None);
    let process = restarted.rig.next_process(changed_read);
    let (events, audit) = (process.bus.subscribe(), process.bus.subscribe());
    NewCore {
        process,
        events,
        audit,
    }
}

impl NewCore {
    /// The user's Continue (ContinueChat) of the run, which the new core restores from its saved record.
    /// Returns the refusal the observation carried.
    pub(super) fn continue_run(&self, run: RunId) -> Option<u64> {
        let runtime = &self.process.runtime;
        let observation = runtime.observe_chat_resume(run).confirming_stop();
        let observed = observation.observed_refusal();
        runtime
            .resume_chat_observed(run, run_config(), observation)
            .unwrap();
        observed
    }

    /// The run ends in the error phase; returns the reason it is refused for.
    pub(super) async fn refusal(&mut self, restarted: &Restarted) -> String {
        let run = restarted.run;
        error_of(&mut self.events, run).await;
        sdk::wait_retired().await;
        restarted.rig.settle().await;
        let (seen, lag) = self.audit.drain_pending_snapshot_counting_lag();
        assert_eq!(lag, 0);
        let reasons = error_reasons(&seen);
        let [reason] = reasons.as_slice() else {
            panic!("one ending: {reasons:?}");
        };
        reason.clone()
    }
}

/// What the new core's refusal of a run it restored without any activation must be: an existing
/// reason of the record, with no stop judgement, no summary and nothing sent.
pub(super) fn assert_an_existing_refusal(reason: &str, restarted: &Restarted, sent_before: usize) {
    assert!(
        !reason.contains(STOP_UNCONFIRMED_TAG) && !reason.contains(STOP_UNREADABLE_TAG),
        "{reason}"
    );
    assert_eq!(restarted.rig.mock.requests().len(), sent_before);
    assert_eq!(stop_hold_for_tests(&restarted.run.to_string()), None);
    assert!(restarted.rig.children().is_empty());
}

// Given: a run whose lost-copy summary was refused for its old session's stop, and a core restart
//        after that (its holds are gone; the run's records stay)
// When: the user continues the run in the new core, which restores it with no restart activation,
//       and it gets its next input
// Then: nothing was granted and no restart entry exists: the refusal is the record's own existing
//       one (the copy is missing), no stop is judged, no summary is staged or sent, no checkpoint
//       or notice is made, and the old session's record is not changed
#[tokio::test(flavor = "multi_thread")]
async fn after_a_core_restart_a_refused_run_has_no_grant_and_no_restart_entry() {
    let mut restarted = cold_boot_edited(&lose_the_copy_and_the_launch_record).await;
    let (run, sent_before) = (restarted.run, restarted.rig.mock.requests().len());
    refused_input(&mut restarted, INPUT, sent_before).await;
    let copy = restarted.rig.copy_of(run).unwrap();
    let before = std::fs::read(copy.join("binding.json")).unwrap();

    let mut core = new_core_over(&restarted, false);
    assert_eq!(core.continue_run(run), None, "no refusal to confirm");
    let reason = core.refusal(&restarted).await;
    assert_an_existing_refusal(&reason, &restarted, sent_before);
    let (later, lag) = core.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert_eq!(stop_diagnostics(&later), 0);
    assert!(!later.iter().any(|event| match &event.kind {
        event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted { .. }) => true,
        event_bus::EventKind::Diagnostic(diagnostic) => {
            diagnostic.code == event_bus::event::diagnostic_codes::PROVIDER_SESSION_BOUNDARY
        }
        _ => false,
    }));
    if let Ok(after) = std::fs::read(copy.join("binding.json")) {
        assert_eq!(after, before, "the session record was not changed");
    }
    restarted.rig.settle().await;
}

// Given: a run restored by a cold boot onto another `read` schema whose evidence was not consumed
//        (case (4): nothing proves the change), whose summary was refused for its old session's
//        stop, and a core restart after that
// When: the user continues it in the new core, whose own `read` is the changed one, and it gets
//       its next input
// Then: the entry that remains is the run's own probe: it is refused with a number of the new
//       core (no grant carried over), and the explicit Continue (ContinueChat) of that refusal lets the
//       summary through, on a new session that replaces the old one with the current catalog
#[tokio::test(flavor = "multi_thread")]
async fn after_a_core_restart_an_unproven_catalog_is_refused_and_confirmed_afresh() {
    let mut restarted = restart_over_edited_copy(&drop_the_launch_record, None, true, false).await;
    let (run, sent_before) = (restarted.run, restarted.rig.mock.requests().len());
    let session_before = restarted.session_before.clone();
    refused_input(&mut restarted, INPUT, sent_before).await;

    let mut core = new_core_over(&restarted, true);
    assert_eq!(core.continue_run(run), None, "no refusal to confirm");
    let reason = core.refusal(&restarted).await;
    assert!(reason.contains(STOP_UNCONFIRMED_TAG), "{reason}");
    assert_eq!(restarted.rig.mock.requests().len(), sent_before);
    let refusal = current_refusal(&run.to_string()).expect("the new core holds the refusal");
    assert_eq!(held(run).granted, None);

    assert_eq!(core.continue_run(run), Some(refusal));
    until_phase(&mut core.events, run, AgentRunPhase::Waiting).await;
    let binding = binding_of(&restarted.rig.copy_of(run).unwrap());
    assert_eq!(binding["transition"]["method"], "host_summary");
    assert_eq!(binding["transition"]["replaced"], session_before);
    assert_eq!(binding["transition"]["finding"], "catalog_changed");
    assert_ne!(binding["session_id"], session_before, "a new session");
    let (seen, lag) = core.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    let compacted = seen
        .iter()
        .filter(|event| {
            matches!(
                &event.kind,
                event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted { .. })
            )
        })
        .count();
    assert_eq!(compacted, 1, "one summary");
    core.process.runtime.cancel(run).unwrap();
    core.process.runtime.wait(run).await.unwrap();
    restarted.rig.settle().await;
}

// Given: an Orchestrator held in a sealed `wait` whose summary was refused for its old session's
//        stop, and a core restart after that
// When: the user continues the run in the new core
// Then: no grant and no restart entry exist for the sealed wait either: nothing is staged, sent,
//       summarized or recorded as a stop judgement, and the run is refused for an existing reason
#[tokio::test(flavor = "multi_thread")]
async fn after_a_core_restart_a_refused_sealed_wait_has_no_grant_and_no_restart_entry() {
    let held = held_wait_on(Waiting::Events).await;
    let (parent, child, sent_before) = (held.parent, held.child, held.sent_before);
    let HeldWait { rig, original, .. } = held;
    let cold = Cold {
        children: &[child],
        edit_copy: Some(&drop_the_launch_record),
        ..Cold::default()
    };
    let mut restarted = cold_boot_of(rig, parent, original, Value::Null, cold, || {}).await;
    until_waiting_with(&mut restarted.events, parent, "WaitTool").await;
    refused_input(&mut restarted, USER_TEXT, sent_before).await;

    let mut core = new_core_over(&restarted, false);
    assert_eq!(core.continue_run(parent), None, "no refusal to confirm");
    let reason = core.refusal(&restarted).await;
    assert_an_existing_refusal(&reason, &restarted, sent_before);
    core.process.runtime.cancel(child).ok();
    restarted.rig.settle().await;
}
