//! ADR 0048 b2 5a/5c-U/3b with a full resident table (turtton/evorch#1905): a restarted run whose
//! restart summary meets a table with no free place waits in line (EX-1: this wait never
//! stalls) instead of ending in the error phase. It leaves the line for a cancel, for a quiesce
//! (planned restart or clean stop) and for a clean stop that retires the run, and it makes its
//! summary, once, when a place is granted.
use super::*;

/// Reads the bus until `run` is shown queued for a resident place by `runtime` (the process that
/// holds the run now: the old process's table row is not the new process's). A run that ends
/// (a terminal phase) while it is awaited fails the test at once: it will never be queued.
pub(super) async fn until_queued_for_place_on(
    runtime: &runtime::AgentRuntime,
    events: &mut event_bus::EventReceiver,
    run: RunId,
) {
    loop {
        let queued = runtime.list_agents().into_iter().any(|agent| {
            agent.run_id == run
                && agent.phase == AgentRunPhase::Running
                && agent.waiting == Some(runtime::WaitingObservation::ResidentSession)
        });
        if queued {
            return;
        }
        let event = events.recv().await.expect("the bus stays open");
        if let event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to: to @ (AgentRunPhase::Error | AgentRunPhase::Done | AgentRunPhase::Stopped),
            ..
        }) = &event.kind
        {
            assert_ne!(
                run_id,
                &run.to_string(),
                "the run ended ({to:?}) before it was queued for a place"
            );
        }
    }
}

/// The parent's own `RunProgress` events (the model's activity, with no compaction or request
/// composition): what tells the clients to read the run's wait again. The wait announces itself
/// when it starts and when it stops.
fn parent_progress(seen: &[event_bus::Event], run: RunId) -> usize {
    seen.iter()
        .filter(|event| {
            matches!(
                &event.kind,
                event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::RunProgress {
                    run_id,
                    activity: event_bus::RunActivity::Model,
                    compaction_operation_id: None,
                    context: None,
                }) if *run_id == run.to_string()
            )
        })
        .count()
}

/// Whether `run` is shown as waiting for a resident place by `runtime`.
fn shown_waiting(runtime: &runtime::AgentRuntime, run: RunId) -> bool {
    runtime.list_agents().into_iter().any(|agent| {
        agent.run_id == run && agent.waiting == Some(runtime::WaitingObservation::ResidentSession)
    })
}

/// A sealed Orchestrator `wait` restarted cold under a limit of one place, whose restart summary
/// is queued behind the one place its child took. `summary` holds what the fixture stored before
/// the stop, for [`assert_wait_summarized_after`]; a test that restarts the run again sets how.
struct Queued {
    restarted: Restarted,
    summary: WaitSummary,
}

impl Queued {
    /// The requests the model has received when the parent is queued: those before the stop, and
    /// the child's one request that ended the parent's sealed wait.
    fn sent_while_queued(&self) -> usize {
        self.summary.sent_before + 1
    }
}

async fn parent_queued_for_the_only_place() -> Queued {
    let held = held_wait_on(Waiting::Runs).await;
    // What the old session's MCP server did, read before anything restarts.
    let old_list = mcp_lists(&held.old_copy);
    let old_calls = observed(&held.old_copy, "mcp-calls.jsonl");
    let old_responses = observed(&held.old_copy, "mcp-responses.jsonl");
    let HeldWait {
        rig,
        parent,
        child,
        instruction,
        original,
        old_session,
        old_copy,
        open_wait,
        stored_calls,
        sent_before,
        executed_before,
        ..
    } = held;
    let one = |_: &std::path::Path| sdk::set_max_resident_sessions(1);
    let cold = Cold {
        children: &[child],
        edit_copy: Some(&one),
        ..Cold::default()
    };
    let mut restarted = cold_boot_of(rig, parent, original.clone(), Value::Null, cold, || {}).await;
    until_waiting_with(&mut restarted.events, parent, "WaitTool").await;
    assert_eq!(sdk::max_resident_sessions(), 1);
    // The child takes the one place, and its new turn ends the parent's sealed wait: the parent's
    // restart summary meets a full table.
    let child_input = "after the restart";
    restarted
        .process
        .runtime
        .send_message(child, child_input.into())
        .unwrap();
    until_queued_for_place_on(&restarted.process.runtime, &mut restarted.events, parent).await;
    let child_request = restarted.rig.mock.requests()[sent_before].clone();
    assert!(child_request.last_user_text.contains(child_input));
    Queued {
        restarted,
        summary: WaitSummary {
            parent,
            child,
            instruction,
            open_wait,
            stored_calls,
            original,
            old_session,
            old_copy,
            sent_before,
            executed_before,
            waiting: Waiting::Runs,
            how: How::Cold,
            catalog: Catalog::Same,
            wake: Wake::Child,
            restarts: 1,
            old_list,
            old_calls,
            old_responses,
            child_request: Some(child_request),
            summary_of: "seal",
            finding: None,
            earlier: Vec::new(),
            completed_here: 1,
        },
    }
}

/// What a restart summary that waits has not done: nothing was sent for the parent, nothing was
/// recorded, and its old session is still the record's.
fn assert_nothing_done_for_the_waiting_parent(queued: &Queued, requests_expected: usize) {
    let restarted = &queued.restarted;
    let parent = restarted.run;
    assert_eq!(
        restarted.rig.mock.requests().len(),
        requests_expected,
        "nothing was sent for the waiting parent"
    );
    let binding = binding_of(
        &restarted
            .rig
            .copy_of(parent)
            .expect("the parent's copy stays"),
    );
    assert_eq!(binding["session_id"], queued.summary.old_session);
    assert!(binding["transition"].is_null(), "{binding}");
    assert_eq!(
        restarted.rig.executed.count(),
        queued.summary.executed_before
    );
}

// Given: a sealed Orchestrator `wait` restarted under a limit of one resident place, and its
//        child, given new input, taking that place so that the parent's restart summary (5a)
//        meets a full table
// When: the parent waits, the thread is read, and then a second place is made available
// Then: the parent waits in line without an error (shown as `Running` waiting for a session, and
//       as `waiting: "resident_session"` on the root run of `thread_read`), sends nothing and
//       records nothing; once the place is granted it makes its one summary (restart, seal and
//       compaction), continues on a new session with the wait's result recorded once and no
//       stored call dispatched again, and its next turn reuses the input of the one before
#[tokio::test(flavor = "multi_thread")]
async fn a_sealed_parents_restart_summary_waits_for_a_full_table_and_resumes_when_a_place_frees() {
    let mut queued = parent_queued_for_the_only_place().await;
    let parent = queued.restarted.run;
    let child = queued.summary.child;
    // The parent's own B is not sent; the child's turn is the one request since the restart.
    assert_nothing_done_for_the_waiting_parent(&queued, queued.sent_while_queued());
    // The wait was announced to the clients, with the parent's own progress event.
    let (queued_events, lag) = queued.restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event of the new process was missed");
    let announced = parent_progress(&queued_events, parent);
    assert!(announced >= 1, "the wait of {parent} was not announced");

    // The line is read as the root run's wait: the child, which holds the one place, reads the
    // thread (its turn needs no place of its own).
    queued
        .restarted
        .process
        .runtime
        .send_message(
            child,
            format!(r#"go [call-tool:thread_read:{{"thread":"{THREAD}"}}]"#),
        )
        .unwrap();
    let read = until_tool_output(&mut queued.restarted.events, "thread_read").await;
    let overview: Value = serde_json::from_str(&read).unwrap_or_else(|_| panic!("{read}"));
    assert_eq!(overview["root_run"]["run_id"], parent.to_string(), "{read}");
    assert_eq!(overview["root_run"]["phase"], "Running", "{read}");
    assert_eq!(
        overview["root_run"]["waiting"], "resident_session",
        "{read}"
    );
    until_phase(&mut queued.restarted.events, child, AgentRunPhase::Waiting).await;
    assert!(shown_waiting(&queued.restarted.process.runtime, parent));
    // The child's reading turn is two requests (the call, then the reply after its result); the
    // parent's B is still not sent.
    let child_turn = 2;
    assert_nothing_done_for_the_waiting_parent(&queued, queued.sent_while_queued() + child_turn);

    // A place is made available: the line is served in order, with one summary.
    sdk::set_max_resident_sessions(2);
    until_phase(&mut queued.restarted.events, parent, AgentRunPhase::Waiting).await;
    assert!(!shown_waiting(&queued.restarted.process.runtime, parent));
    // The wait's end was announced as well: before the summary's own events, the parent's
    // progress event came again.
    let (after, lag) = queued.restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event of the new process was missed");
    let summarized_at = after
        .iter()
        .position(|event| {
            matches!(
                &event.kind,
                event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted { .. })
            )
        })
        .expect("the summary was made");
    assert!(
        parent_progress(&after[..summarized_at], parent) >= 1,
        "the end of the wait of {parent} was not announced before its summary"
    );
    let Queued { restarted, summary } = queued;
    let seen: Vec<event_bus::Event> = queued_events.into_iter().chain(after).collect();
    assert_eq!(compacted_count(&seen), 1, "one summary");
    let completed = completed_calls(&seen);
    assert_eq!(
        completed
            .iter()
            .filter(|id| **id == summary.open_wait)
            .count(),
        1,
        "the wait's original result is recorded once: {completed:?}"
    );
    let started = started_calls(&seen);
    for call in &summary.stored_calls {
        assert!(!started.contains(call), "{call} was dispatched again");
    }
    let binding = binding_of(&restarted.rig.copy_of(parent).unwrap());
    assert_eq!(binding["transition"]["method"], "host_summary");
    assert_eq!(binding["transition"]["replaced"], summary.old_session);
    assert_eq!(
        binding["transition"]["reasons"],
        json!(["cold", "seal", "compaction"])
    );

    restarted.process.runtime.cancel(child).unwrap();
    restarted.process.runtime.wait(child).await.unwrap();
    restarted.process.runtime.cancel(parent).unwrap();
    restarted.process.runtime.wait(parent).await.unwrap();
    restarted.rig.settle().await;
}

// Given: a sealed Orchestrator `wait` restarted under a limit of one resident place, and its
//        child, given new input, taking that place so that the parent's restart summary (5a)
//        meets a full table (the close condition of turtton/evorch#1905)
// When: the parent waits in line, and then a second place is made available
// Then: the parent resumes by itself: the stored result of its wait, the host's input B and the
//       wire's B, the tool catalog the MCP server listed and the pairing of every call with its
//       result are held against the records the fixture stored before the stop, and its next
//       requests reuse the input of the one before them (see `assert_wait_summarized_after`)
#[tokio::test(flavor = "multi_thread")]
async fn a_sealed_parent_resumes_by_itself_with_a_summary_that_holds_its_records_once_a_place_frees()
 {
    let mut queued = parent_queued_for_the_only_place().await;
    let parent = queued.restarted.run;
    let child = queued.summary.child;
    assert_nothing_done_for_the_waiting_parent(&queued, queued.sent_while_queued());

    sdk::set_max_resident_sessions(2);
    until_waiting_with(&mut queued.restarted.events, parent, "WaitTool").await;
    let Queued {
        mut restarted,
        summary,
    } = queued;
    assert_wait_summarized_after(&mut restarted, summary).await;

    restarted.process.runtime.cancel(child).unwrap();
    restarted.process.runtime.wait(child).await.unwrap();
    restarted.process.runtime.cancel(parent).unwrap();
    restarted.process.runtime.wait(parent).await.unwrap();
    restarted.rig.settle().await;
}

fn core_owned_recipes(runs: &[RunId]) -> BTreeMap<RunId, RecoveryRecipe> {
    runs.iter()
        .map(|run| {
            (
                *run,
                RecoveryRecipe {
                    settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                    policy: ResumePolicy::CoreOwned,
                    goal_id: None,
                    lane: None,
                    descriptor: None,
                },
            )
        })
        .collect()
}

fn compacted_count(seen: &[event_bus::Event]) -> usize {
    seen.iter()
        .filter(|event| {
            matches!(
                &event.kind,
                event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted { .. })
            )
        })
        .count()
}

/// What a run that left the line for a quiesce has stored when it acknowledged: an active intent
/// with a checkpoint, and the input it had before (nothing was sent for it).
fn assert_acknowledged_without_input(
    old: &runtime::AgentRuntime,
    run: RunId,
    input: &Option<runtime::quiesce::ProviderInput>,
) {
    assert!(
        !sdk::resident_waiting(&run.to_string()),
        "the run left the line when the quiesce asked"
    );
    let intent = old
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .expect("the run has a resume intent");
    assert!(intent.active, "{intent:?}");
    assert!(intent.checkpoint.is_some(), "{intent:?}");
    assert_eq!(
        &intent.provider_input, input,
        "nothing was sent for the run"
    );
}

/// The parent's sealed wait ended in the process that stopped (the child's turn did it, once), so
/// the process after it does not see that result complete again.
fn assert_wait_ended_before_the_stop(queued: &mut Queued) {
    let (seen, lag) = queued.restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event of the process was missed");
    let completed = completed_calls(&seen);
    assert_eq!(
        completed
            .iter()
            .filter(|id| **id == queued.summary.open_wait)
            .count(),
        1,
        "the wait's result completed once, before the stop: {completed:?}"
    );
    queued.summary.completed_here = 0;
}

// Given: a sealed parent whose restart summary waits for the only place
// When: a quiesce asks for an acknowledgement, is cancelled, and a second place is made available
// Then: the parent leaves the line and acknowledges, with nothing sent for it, when the quiesce
//       asks; it queues again (at the end) when the quiesce is cancelled; and it makes its one
//       summary once the place is granted
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_restart_summary_leaves_the_line_for_a_quiesce_and_queues_again_when_it_is_cancelled()
 {
    let queued = parent_queued_for_the_only_place().await;
    let parent = queued.restarted.run;
    let child = queued.summary.child;
    let Queued {
        mut restarted,
        summary,
    } = queued;
    let runtime = &restarted.process.runtime;
    let before = host_input(&restarted.process, parent);

    let attempt = runtime.begin_restart_quiesce().unwrap();
    runtime.wait_quiesced().await.unwrap();
    assert_acknowledged_without_input(runtime, parent, &Some(before));
    assert!(!shown_waiting(runtime, parent));

    runtime.cancel_restart_quiesce(&attempt).unwrap();
    until_queued_for_place_on(runtime, &mut restarted.events, parent).await;
    sdk::set_max_resident_sessions(2);
    until_waiting_with(&mut restarted.events, parent, "WaitTool").await;
    assert_wait_summarized_after(&mut restarted, summary).await;

    restarted.process.runtime.cancel(child).unwrap();
    restarted.process.runtime.wait(child).await.unwrap();
    restarted.process.runtime.cancel(parent).unwrap();
    restarted.process.runtime.wait(parent).await.unwrap();
    restarted.rig.settle().await;
}

// Given: a sealed parent whose restart summary waits for the only place
// When: the run is cancelled
// Then: it ends in the error phase with the reason `cancelled`, nothing was sent, offered or
//       recorded for it, and it leaves the line: a place made available afterwards is not given
//       to it
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_waiting_restart_summary_ends_the_run_and_takes_it_out_of_the_line() {
    let mut queued = parent_queued_for_the_only_place().await;
    let parent = queued.restarted.run;
    let child = queued.summary.child;
    let sent = queued.sent_while_queued();
    assert_nothing_done_for_the_waiting_parent(&queued, sent);
    assert_eq!(sdk::resident_trees(), 1, "only the child's session");

    queued.restarted.process.runtime.cancel(parent).unwrap();
    until_phase_error(&mut queued.restarted.events, parent).await;
    let (seen, _) = queued.restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(error_reason(&seen), event_bus::CANCELLED_REASON);
    assert!(!sdk::resident_waiting(&parent.to_string()));
    assert!(!shown_waiting(&queued.restarted.process.runtime, parent));

    sdk::set_max_resident_sessions(2);
    assert_eq!(
        sdk::resident_trees(),
        1,
        "the place made available was not granted to the cancelled run"
    );
    assert_eq!(queued.restarted.rig.mock.requests().len(), sent);
    assert_eq!(compacted_count(&seen), 0, "no summary was made");
    queued.restarted.process.runtime.cancel(child).unwrap();
    queued.restarted.process.runtime.wait(child).await.unwrap();
    queued.restarted.rig.settle().await;
}

// Given: a sealed parent whose restart summary waits for the only place, and a request of
//        another run that queued behind it
// When: the clock-free wait limit of every request in line is forced to expire
// Then: the request behind it ends with the table's stall, and the restart summary stays in line
//       (EX-1: it has no deadline); once a place is made available it makes its one summary
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_restart_summary_never_stalls_while_the_request_behind_it_does() {
    let mut queued = parent_queued_for_the_only_place().await;
    let parent = queued.restarted.run;
    let child = queued.summary.child;
    let behind = queued
        .restarted
        .process
        .runtime
        .delegate_background_as_child(parent, runtime::Role::Worker, "behind task", run_config())
        .unwrap();
    until_queued_for_place_on(
        &queued.restarted.process.runtime,
        &mut queued.restarted.events,
        behind,
    )
    .await;

    sdk::expire_resident_waits_for_tests();
    until_phase_error(&mut queued.restarted.events, behind).await;
    assert!(
        sdk::resident_waiting(&parent.to_string()),
        "the restart summary is still in line"
    );
    assert!(shown_waiting(&queued.restarted.process.runtime, parent));
    assert_nothing_done_for_the_waiting_parent(&queued, queued.sent_while_queued());

    sdk::set_max_resident_sessions(2);
    until_phase(&mut queued.restarted.events, parent, AgentRunPhase::Waiting).await;
    let (seen, _) = queued.restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(compacted_count(&seen), 1, "one summary");
    queued.restarted.process.runtime.cancel(child).unwrap();
    queued.restarted.process.runtime.wait(child).await.unwrap();
    queued.restarted.process.runtime.cancel(parent).unwrap();
    queued.restarted.process.runtime.wait(parent).await.unwrap();
    queued.restarted.rig.settle().await;
}

// Given: a sealed parent whose restart summary waits for the only place
// When: a planned restart quiesces the core (begun once), and the planned handoff goes on to a
//       process with room for both
// Then: the parent leaves the line and acknowledges with nothing sent; after the handoff its
//       finished wait is summarized once (5c-U), nothing is dispatched again, and its next turn
//       reuses the input before it
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_restart_summary_leaves_the_line_for_a_planned_restart_and_is_summarized_after_it()
 {
    let mut queued = parent_queued_for_the_only_place().await;
    let parent = queued.restarted.run;
    let child = queued.summary.child;
    assert_wait_ended_before_the_stop(&mut queued);
    let mut summary = queued.summary;
    let Restarted {
        rig,
        process,
        original,
        old_input,
        _keep,
        ..
    } = queued.restarted;
    drop(_keep);

    process
        .runtime
        .begin_planned_restart_quiesce(&core_owned_recipes(&[parent, child]))
        .unwrap();
    process.runtime.wait_quiesced().await.unwrap();
    assert_acknowledged_without_input(&process.runtime, parent, &old_input);
    sdk::set_max_resident_sessions(2);
    let mut restarted = planned_of_full(
        rig,
        parent,
        &[child],
        original,
        None,
        Planned {
            delegated: false,
            changed_read: false,
            consume_evidence: true,
        },
        || {},
        PlannedGraph {
            old: Some(&process.runtime),
            quiesced: true,
            ..PlannedGraph::default()
        },
    )
    .await;
    drop(process);
    until_waiting_with(&mut restarted.events, parent, "WaitTool").await;
    summary.how = How::Planned;
    summary.summary_of = "completed_batch";
    summary.finding = Some("completed_batch:before_model_request");
    assert_wait_summarized_after(&mut restarted, summary).await;

    restarted.process.runtime.cancel(child).unwrap();
    restarted.process.runtime.wait(child).await.unwrap();
    restarted.process.runtime.cancel(parent).unwrap();
    restarted.process.runtime.wait(parent).await.unwrap();
    restarted.rig.settle().await;
}

// Given: a sealed parent whose restart summary waits for the only place
// When: the core is stopped cleanly, and the new process has one place, held by someone else
// Then: the parent left the line and acknowledged with nothing sent for it; in the new process
//       its finished wait (5c-U) waits for the place without an error and sends nothing, and
//       once the place is free it is summarized once, nothing is dispatched again, and the next
//       turn reuses the input before it
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_restart_summary_leaves_the_line_for_a_clean_stop_and_waits_again_after_it() {
    let mut queued = parent_queued_for_the_only_place().await;
    let parent = queued.restarted.run;
    let child = queued.summary.child;
    assert_wait_ended_before_the_stop(&mut queued);
    let mut summary = queued.summary;
    let sent_before = summary.sent_before;
    let Restarted {
        rig,
        process,
        original,
        old_input,
        _keep,
        ..
    } = queued.restarted;
    drop(_keep);

    let first_build = core_instance::handoff::running_elf_identity().unwrap();
    let record = StopRecord {
        id: "sdk-cold-boot-again",
        epoch: 2,
        old_build: &first_build,
        excluded: &[],
    };
    let check =
        |old: &runtime::AgentRuntime| assert_acknowledged_without_input(old, parent, &old_input);
    let held = std::cell::RefCell::new(None);
    let fill = |_: &std::path::Path| {
        sdk::set_max_resident_sessions(1);
        *held.borrow_mut() =
            Some(sdk::ResidentPermit::admit().expect("the table is empty while the core is down"));
    };
    let cold = Cold {
        children: &[child],
        record: Some(record),
        old: Some(&process.runtime),
        edit_copy: Some(&fill),
        after_quiesced: Some(&check),
        ..Cold::default()
    };
    let mut restarted = cold_boot_of(rig, parent, original, Value::Null, cold, || {}).await;
    drop(process);
    until_queued_for_place_on(&restarted.process.runtime, &mut restarted.events, parent).await;
    assert_eq!(
        restarted.rig.mock.requests().len(),
        sent_before + 1,
        "nothing was sent for the waiting parent"
    );

    drop(held.take());
    until_waiting_with(&mut restarted.events, parent, "WaitTool").await;
    summary.restarts = 2;
    summary.summary_of = "completed_batch";
    summary.finding = Some("completed_batch:before_model_request");
    assert_wait_summarized_after(&mut restarted, summary).await;

    restarted.process.runtime.cancel(child).unwrap();
    restarted.process.runtime.wait(child).await.unwrap();
    restarted.process.runtime.cancel(parent).unwrap();
    restarted.process.runtime.wait(parent).await.unwrap();
    restarted.rig.settle().await;
}

// Given: a chat whose transcript copy was lost while the core was down (3b), restarted under a
//        limit of one place that someone else holds
// When: the run gets its next input
// Then: the summary waits for the place and sends nothing; once the place is free it is made
//       once, as for a table with room (see `assert_summarized_restart`)
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_summary_of_a_lost_copy_waits_for_a_full_table_and_resumes_when_a_place_frees() {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let (run, original, session_before) = chat_with_history(&rig, &mut events).await;
    let held = std::cell::RefCell::new(None);
    let edit = |copy: &std::path::Path| {
        lose_the_copy(copy);
        sdk::set_max_resident_sessions(1);
        *held.borrow_mut() =
            Some(sdk::ResidentPermit::admit().expect("the table is empty while the core is down"));
    };
    let cold = Cold {
        consume_evidence: true,
        edit_copy: Some(&edit),
        ..Cold::default()
    };
    let mut restarted = cold_boot_of(rig, run, original, session_before, cold, || {}).await;
    until_phase(&mut restarted.events, run, AgentRunPhase::Waiting).await;
    let permit = held.take().expect("the place is held");
    assert_summarized_restart_with(restarted, "copy_missing", false, Some(permit), None).await;
}

// Given: the restart summary of a lost copy (3b) that waits for a place that someone else holds,
//        in a process whose quiesce failed before the run could acknowledge
// When: a clean stop retires the run (`join_clean_stop_runs` joins the run's task) while the
//       place is still held, with no clock advanced and no place granted
// Then: the wait ends without an acknowledgement and without an error: the join completes, the
//       run is out of the line and not in a terminal phase, and nothing was sent, staged or
//       recorded for it. The whole sequence from the failure to the retirement is synchronous
//       on the one thread that runs the run's task, so the run cannot acknowledge in between.
#[tokio::test]
async fn a_clean_stop_retires_a_waiting_restart_summary_whose_acknowledgement_cannot_come() {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let (run, original, session_before) = chat_with_history(&rig, &mut events).await;
    let held = std::cell::RefCell::new(None);
    let edit = |copy: &std::path::Path| {
        lose_the_copy(copy);
        sdk::set_max_resident_sessions(1);
        *held.borrow_mut() =
            Some(sdk::ResidentPermit::admit().expect("the table is empty while the core is down"));
    };
    let cold = Cold {
        consume_evidence: true,
        edit_copy: Some(&edit),
        ..Cold::default()
    };
    let mut restarted = cold_boot_of(rig, run, original, session_before.clone(), cold, || {}).await;
    until_phase(&mut restarted.events, run, AgentRunPhase::Waiting).await;
    let permit = held.take().expect("the place is held");
    let sent_before = restarted.rig.mock.requests().len();
    restarted
        .process
        .runtime
        .send_message(run, "after the loss".into())
        .unwrap();
    until_queued_for_place_on(&restarted.process.runtime, &mut restarted.events, run).await;

    let runtime = &restarted.process.runtime;
    let attempt = runtime.begin_restart_quiesce().unwrap();
    runtime
        .fail_restart_attempt(&attempt, "the quiesce failed before the run acknowledged")
        .unwrap();
    let stop = runtime.begin_clean_stop().unwrap();
    runtime.retire_clean_stop(&stop).unwrap();
    assert!(matches!(
        runtime.quiesce_state(),
        runtime::quiesce::QuiesceState::Failed { .. }
    ));
    assert!(
        sdk::resident_waiting(&run.to_string()),
        "the run was still in line when the stop retired it"
    );

    runtime.join_clean_stop_runs().await.unwrap();
    assert!(!sdk::resident_waiting(&run.to_string()), "it left the line");
    assert_eq!(sdk::resident_trees(), 1, "only the held place is counted");
    let (seen, lag) = restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event of the new process was missed");
    assert_eq!(compacted_count(&seen), 0, "no summary was made");
    assert!(
        !seen.iter().any(|event| matches!(
            &event.kind,
            event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                run_id,
                to: AgentRunPhase::Error | AgentRunPhase::Done | AgentRunPhase::Stopped,
                ..
            }) if run_id == &run.to_string()
        )),
        "the run did not end"
    );
    assert_eq!(
        restarted.rig.mock.requests().len(),
        sent_before,
        "nothing was sent for the run"
    );
    let binding = binding_of(&restarted.rig.copy_of(run).unwrap());
    assert_eq!(binding["session_id"], session_before);
    assert!(binding["transition"].is_null(), "{binding}");
    drop(permit);
    sdk::suspend_all().await;
    restarted.rig.settle().await;
}

/// `runtime.resume_chat(run)` as an operator makes the call: a synchronous one, so it runs on a
/// blocking thread. The test awaits its join handle; a call that did not return would leave the
/// test waiting for it, and the runner's hang limit would end it, never the test itself.
async fn manual_resume(
    runtime: &runtime::AgentRuntime,
    run: RunId,
) -> Result<RunId, runtime::RuntimeError> {
    let runtime = runtime.clone();
    tokio::task::spawn_blocking(move || runtime.resume_chat(run, run_config()))
        .await
        .expect("the resume did not panic")
}

/// Asserts the refusal of the entry for a run the Claude Agent SDK backend served and that has
/// finished (turtton/evorch#1820). The text is one of two (blocked, or releasing its session);
/// they share the parts that say the run has finished and that nothing was sent.
fn assert_refused_as_a_finished_sdk_run(result: &Result<RunId, runtime::RuntimeError>) {
    assert!(
        matches!(
            result,
            Err(runtime::RuntimeError::RunRestoreFailed {
                reason: runtime::RunRestoreFailure::UnsupportedConfig(reason),
                ..
            }) if reason.contains("has finished") && reason.contains("nothing was sent")
        ),
        "{result:?}"
    );
}

// Given: a sealed parent whose restart summary waits for the only place, cancelled in line so
//        that it is a finished run in the error phase, and a place made available afterwards
//        (turtton/evorch#1933: the report was a hang of this call; the call returns at once, and
//        the 180 s of the probe were its `settle` waiting for a child that was still alive)
// When: an operator resumes the parent by hand, twice
// Then: each call returns at once with the refusal of a finished SDK run (turtton/evorch#1820),
//       and the call does not hold what the core's other operations need: the second call gets
//       through the same gates, the runs are listed, and the child's next turn is served; nothing
//       is sent, recorded or summarized for the parent
#[tokio::test(flavor = "multi_thread")]
async fn a_manual_resume_of_a_parent_cancelled_in_line_returns_at_once_and_leaves_the_core_usable()
{
    let mut queued = parent_queued_for_the_only_place().await;
    let parent = queued.restarted.run;
    let child = queued.summary.child;
    let sent = queued.sent_while_queued();
    queued.restarted.process.runtime.cancel(parent).unwrap();
    until_phase_error(&mut queued.restarted.events, parent).await;
    let (seen, _) = queued.restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(error_reason(&seen), event_bus::CANCELLED_REASON);
    let copy_before = queued
        .restarted
        .rig
        .copy_of(parent)
        .map(|dir| binding_of(&dir));
    sdk::set_max_resident_sessions(2);

    let first = manual_resume(&queued.restarted.process.runtime, parent).await;
    assert_refused_as_a_finished_sdk_run(&first);
    let listed = queued.restarted.process.runtime.list_agents();
    assert!(
        listed
            .iter()
            .any(|agent| agent.run_id == parent && agent.phase == AgentRunPhase::Error),
        "the parent is still shown in the error phase: {listed:?}"
    );
    // The gates the first call took (launch, restore, stop-restore, the registry locks) were
    // released when it returned: the second call takes them again.
    let second = manual_resume(&queued.restarted.process.runtime, parent).await;
    assert_refused_as_a_finished_sdk_run(&second);

    // Nothing was done for the parent.
    assert_eq!(
        queued.restarted.rig.mock.requests().len(),
        sent,
        "nothing was sent for the parent"
    );
    assert_eq!(
        queued
            .restarted
            .rig
            .copy_of(parent)
            .map(|dir| binding_of(&dir)),
        copy_before,
        "the parent's copy is as it was"
    );
    assert_eq!(
        queued.restarted.rig.executed.count(),
        queued.summary.executed_before
    );

    // The core serves another run: the child's turn is the call and the reply after its result.
    let input = "after the resume";
    queued
        .restarted
        .process
        .runtime
        .send_message(
            child,
            format!(r#"{input} [call-tool:thread_read:{{"thread":"{THREAD}"}}]"#),
        )
        .unwrap();
    until_tool_output(&mut queued.restarted.events, "thread_read").await;
    until_phase(&mut queued.restarted.events, child, AgentRunPhase::Waiting).await;
    let requests = queued.restarted.rig.mock.requests();
    assert_eq!(
        requests.len(),
        sent + 2,
        "the child's turn, and nothing else"
    );
    assert!(requests[sent].last_user_text.contains(input));
    let (after, _) = queued.restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(compacted_count(&after), 0, "no summary was made");

    queued.restarted.process.runtime.cancel(child).unwrap();
    queued.restarted.process.runtime.wait(child).await.unwrap();
    queued.restarted.rig.settle().await;
}

// Given: a sealed parent whose restart summary waits for the only place
// When: an operator resumes the parent by hand
// Then: the call returns at once with the run's id and the parent stays in line, with nothing
//       sent or recorded for it; once a place is made available it makes its one summary
#[tokio::test(flavor = "multi_thread")]
async fn a_manual_resume_of_a_parent_waiting_in_line_returns_at_once_and_keeps_it_in_line() {
    let mut queued = parent_queued_for_the_only_place().await;
    let parent = queued.restarted.run;
    let child = queued.summary.child;
    let sent = queued.sent_while_queued();

    let resumed = manual_resume(&queued.restarted.process.runtime, parent).await;
    assert!(matches!(&resumed, Ok(run) if *run == parent), "{resumed:?}");
    assert!(shown_waiting(&queued.restarted.process.runtime, parent));
    assert!(sdk::resident_waiting(&parent.to_string()));
    assert_nothing_done_for_the_waiting_parent(&queued, sent);

    sdk::set_max_resident_sessions(2);
    until_phase(&mut queued.restarted.events, parent, AgentRunPhase::Waiting).await;
    let (seen, _) = queued.restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!(compacted_count(&seen), 1, "one summary");
    queued.restarted.process.runtime.cancel(child).unwrap();
    queued.restarted.process.runtime.wait(child).await.unwrap();
    queued.restarted.process.runtime.cancel(parent).unwrap();
    queued.restarted.process.runtime.wait(parent).await.unwrap();
    queued.restarted.rig.settle().await;
}
