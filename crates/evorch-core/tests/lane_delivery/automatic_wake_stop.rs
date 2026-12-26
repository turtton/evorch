//! The Stop of a lead that a lane report restarted automatically and that failed again
//! (`ObservedStop::AutomaticWakeFailure`, #1863), through the production core: the report is not
//! delivered to the stopped lead again, and a Continue still resumes it.
use super::*;
use workbench_protocol::commands::{ObservedStop, StopChat};
use workbench_protocol::namespaces::ExecutionCommand;

/// Receives events until every `(run, phase)` of `wanted` has been reached, in any order.
async fn reach(core: &mut Core, wanted: &[(RunId, AgentRunPhase)]) {
    let mut pending: Vec<(String, AgentRunPhase)> = wanted
        .iter()
        .map(|(run, phase)| (run.to_string(), *phase))
        .collect();
    while !pending.is_empty() {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            core.next_event().await.kind
        {
            pending.retain(|(run, phase)| !(*run == run_id && *phase == to));
        }
    }
}

fn report(core: &Core, lane: RunId, summary: &str) {
    core.script(
        lane,
        tool(
            &format!("report-{summary}"),
            "lane_report",
            serde_json::json!({"status":"ready","summary":summary,"artifact_refs":[{"kind":"path","path":"artifact:one"}]}),
        ),
        "report the milestone",
    );
}

/// A finished lead whose lane reports: the report restarts it automatically, and its model call
/// fails. Returns the lead, the lane and the execution the screen would show.
async fn failed_lead(core: &mut Core) -> (RunId, runtime::lanes::LaneOpened, String) {
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "core-lane", brief())
        .unwrap();
    core.phase(&[lane.root_run_id], AgentRunPhase::Waiting)
        .await;
    core.finish(lead).await;
    core.model.failing.lock().unwrap().insert(lead.to_string());
    report(core, lane.root_run_id, REPORT);
    reach(core, &[(lane.root_run_id, AgentRunPhase::Waiting)]).await;
    core.drive(LEAD).await;
    core.boot.runtime.wait(lead).await.ok();
    reach(core, &[(lead, AgentRunPhase::Error)]).await;
    let execution = core
        .boot
        .runtime
        .automatic_wake_failure(lead)
        .expect("the lead the report restarted failed, so it is marked");
    (lead, lane, execution)
}

fn stop(core: &Core, id: &str, lead: RunId, expected: ObservedStop) -> ReplyResult {
    let reply = core.backend.request(
        RequestEnvelope {
            request_id: RequestId::new(id).unwrap(),
            session_id: SessionId::new("session").unwrap(),
            body: RequestBody::Command(Command::Execution(ExecutionCommand::StopChat(StopChat {
                thread: ThreadId::new(LEAD).unwrap(),
                expected_root: workbench_protocol::ids::RunId::new(lead.to_string()).unwrap(),
                expected,
            }))),
        },
        Provenance::human(Surface::Cli, ClientId::new("client").unwrap()),
    );
    reply.result
}

fn shown(execution: &str) -> ObservedStop {
    ObservedStop::AutomaticWakeFailure {
        execution: workbench_protocol::ids::RunId::new(execution).unwrap(),
    }
}

/// The lead runs again and the lane reports once more, which the stopped lead must not receive.
async fn the_lead_stays_stopped(core: &mut Core, lead: RunId, lane: RunId) {
    core.model.failing.lock().unwrap().remove(&lead.to_string());
    report(core, lane, "a second report");
    reach(core, &[(lane, AgentRunPhase::Waiting)]).await;
    let outcome = core.drive(LEAD).await;
    // Whether the destination answers Stopped or a nack naming the Stop, it is the Stop that held it.
    assert!(format!("{outcome:?}").contains("Stopped"), "{outcome:?}");
    assert!(!core.saw(lead, "a second report"));
}

/// The refusal the screen resynchronizes on: the target it drew has changed, nothing was stopped.
fn assert_target_changed(result: ReplyResult) {
    let ReplyResult::Error(error) = result else {
        panic!("the Stop must be refused: {result:?}");
    };
    assert_eq!(
        error.details,
        Some(workbench_protocol::errors::ErrorDetails::StopTargetChanged),
        "{error:?}"
    );
}

// Given: a lead that a lane report restarted automatically and that failed again
// When: the screen's Stop for the execution it shows is sent through the core
// Then: it is accepted, the mark is gone, and what the lane reports next is not delivered to the lead
//       (it stays held); a Continue then resumes the lead and releases the hold
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_keeps_a_later_lane_report_from_waking_the_lead_until_it_is_continued() {
    let mut core = Core::open().await;
    let (lead, lane, execution) = failed_lead(&mut core).await;
    let result = stop(&core, "stop-1", lead, shown(&execution));
    assert!(matches!(result, ReplyResult::Success(_)), "{result:?}");
    assert_eq!(core.boot.runtime.automatic_wake_failure(lead), None);

    the_lead_stays_stopped(&mut core, lead, lane.root_run_id).await;
    assert_eq!(
        core.boot.runtime.inspect_agent(lead).unwrap().phase,
        AgentRunPhase::Error
    );

    core.boot
        .runtime
        .resume_chat(
            lead,
            runtime::RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                project_root: Some(core._dir.path().canonicalize().unwrap()),
                ..Default::default()
            },
        )
        .unwrap();
    reach(&mut core, &[(lead, AgentRunPhase::Waiting)]).await;
    // The Continue itself may already have delivered what was held; either way nothing is held any more.
    let outcome = core.drive(LEAD).await;
    assert!(
        matches!(
            outcome,
            LaneDeliveryOutcome::Empty | LaneDeliveryOutcome::Delivered { .. }
        ),
        "the hold is released by the Continue: {outcome:?}"
    );
    core.boot.shutdown().await.unwrap();
}

// Given: a lead that failed after an automatic restart, and the screen's Stop drawn for it
// When: another lane report restarts the lead, whose next execution is held Running, and the Stop for
//       the execution the screen drew is sent, then the existing RootOnly Stop for what runs now
// Then: the first is refused as a changed target and touches nothing (the lead is not marked stopped);
//       the RootOnly is accepted, and what the lane reports next is not delivered to the stopped lead
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_for_an_old_execution_is_refused_while_it_runs_and_the_existing_stop_then_works() {
    let mut core = Core::open().await;
    let (lead, lane, execution) = failed_lead(&mut core).await;
    let held = core.hold_next_call(lead);
    report(&core, lane.root_run_id, "another report");
    reach(&mut core, &[(lane.root_run_id, AgentRunPhase::Waiting)]).await;
    core.drive(LEAD).await;
    // The restarted lead is inside its model call: it runs, and has no mark to stop.
    held.entered.notified().await;
    assert_eq!(core.boot.runtime.automatic_wake_failure(lead), None);
    assert_eq!(
        core.boot.runtime.inspect_agent(lead).unwrap().phase,
        AgentRunPhase::Running
    );

    assert_target_changed(stop(&core, "stop-old", lead, shown(&execution)));
    assert!(!core.boot.runtime.graceful_stop_requested(lead));
    assert_eq!(
        core.boot.runtime.inspect_agent(lead).unwrap().phase,
        AgentRunPhase::Running
    );

    let accepted = stop(&core, "stop-running", lead, ObservedStop::RootOnly);
    assert!(matches!(accepted, ReplyResult::Success(_)), "{accepted:?}");
    assert!(core.boot.runtime.graceful_stop_requested(lead));
    held.release.notify_one();
    core.boot.runtime.wait(lead).await.ok();
    assert_eq!(core.boot.runtime.automatic_wake_failure(lead), None);
    the_lead_stays_stopped(&mut core, lead, lane.root_run_id).await;
    core.boot.shutdown().await.unwrap();
}

// Given: a lead that failed on a message of the person, not after an automatic restart
// When: a Stop for an execution it does not have, and the existing RootOnly Stop, are sent
// Then: both are refused as a changed target and nothing changes
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_failure_offers_no_stop_to_either_shape() {
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    core.model.failing.lock().unwrap().insert(lead.to_string());
    core.boot
        .runtime
        .send_message(lead, "a message of the person".into())
        .unwrap();
    reach(&mut core, &[(lead, AgentRunPhase::Error)]).await;
    assert_eq!(core.boot.runtime.automatic_wake_failure(lead), None);

    for (id, expected) in [
        ("stop-fake", shown(&lead.to_string())),
        ("stop-root", ObservedStop::RootOnly),
    ] {
        let result = stop(&core, id, lead, expected);
        assert!(matches!(result, ReplyResult::Error(_)), "{id}: {result:?}");
    }
    assert!(!core.boot.runtime.graceful_stop_requested(lead));
    core.boot.shutdown().await.unwrap();
}
