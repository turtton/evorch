//! A peer's lane (ADR 0050) starts, takes instructions once and is told when its start is
//! refused for good, through the same runtime path a local lane uses.
use super::tests::{Fixture, brief};
use super::*;
use event_bus::{AgentRunPhase, EventKind, LifecycleEvent};
use storage::federation::{FederatedClose, FederatedInstruction, OpContext};

const PEER: &str = "peer-a";

fn context(instance: &str, op: &str, hash: &str) -> OpContext {
    OpContext {
        peer_id: PEER.into(),
        expected_instance: instance.into(),
        op_id: op.into(),
        request_hash: hash.into(),
        at_ns: 10,
    }
}

fn request(instance: &str, op: &str, root: &std::path::Path) -> FederationOpenRequest {
    FederationOpenRequest {
        context: context(instance, op, "open"),
        local_lane_id: format!("fed-lane-{op}"),
        project_id: "project-1".into(),
        project_root: root.to_path_buf(),
        brief: brief(),
    }
}

fn remote_lane_id(outcome: &storage::federation::OpOutcome) -> String {
    assert!(outcome.applied, "{outcome:?}");
    let body: serde_json::Value = serde_json::from_str(&outcome.body_json).unwrap();
    body["remote_lane_id"].as_str().unwrap().to_owned()
}

fn kinds(f: &Fixture, instance: &str) -> Vec<String> {
    f.runtime
        .federation_fetch_journal(PEER, instance, 0, 100, 1 << 20)
        .unwrap()
        .rows
        .into_iter()
        .map(|row| row.kind)
        .collect()
}

// Given: a peer registered with the cluster core
// When: it opens a lane, sends one instruction three times and closes the lane
// Then: the root starts, the instruction reaches the
//       lane once, the close writes the terminal row, and a retried open starts nothing new
#[tokio::test]
async fn a_peers_lane_starts_takes_an_instruction_once_and_closes() {
    let mut f = Fixture::new();
    let project = tempfile::tempdir().unwrap();
    let instance = f
        .runtime
        .federation_register_peer(PEER)
        .unwrap()
        .instance_id;
    let opened = f
        .runtime
        .federation_open_lane(request(&instance, "open-1", project.path()))
        .unwrap();
    let lane_id = remote_lane_id(&opened);
    let lane = f.storage.handle().lane(&lane_id).unwrap().unwrap();
    let seed: StartSeed = serde_json::from_str(&lane.start_seed).unwrap();
    let root = seed.run_id;
    f.phase(root, AgentRunPhase::Waiting).await;

    let retried = f
        .runtime
        .federation_open_lane(request(&instance, "open-1", project.path()))
        .unwrap();
    assert!(retried.replayed);
    assert_eq!(remote_lane_id(&retried), lane_id);
    let started = f
        .model
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(run, _, _)| run == &root.to_string())
        .count();
    assert_eq!(started, 1);

    let instruct = || FederatedInstruction {
        context: context(&instance, "send-1", "send"),
        remote_lane_id: lane_id.clone(),
        expected_management_revision: lane.management_revision,
        expected_brief_revision: lane.brief_revision,
        message: "continue with the second half".into(),
    };
    let first = f.runtime.federation_send_instruction(instruct()).unwrap();
    assert!(first.applied, "{first:?}");
    for _ in 0..2 {
        let again = f.runtime.federation_send_instruction(instruct()).unwrap();
        assert!(again.replayed);
    }
    let rows: u64 = f
        .storage
        .handle()
        .lane_instructions(&lane_id, 0, 100)
        .unwrap()
        .len() as u64;
    assert_eq!(rows, 1);

    f.storage
        .handle()
        .append_lane_report_with_delivery(
            lane_id.clone(),
            lane.management_revision,
            event_bus::LaneReportInput {
                status: event_bus::LaneStatus::Ready,
                summary: "done".into(),
                artifact_revision: None,
                failure_episode: None,
                artifact_refs: vec![
                    event_bus::LaneArtifactRef::PullRequest {
                        repo: "turtton/evorch".into(),
                        number: 1930,
                    },
                    event_bus::LaneArtifactRef::Path {
                        path: "out/report.html".into(),
                    },
                ],
                needs_human: false,
                question_refs: vec![],
                reason_code: None,
                producer: event_bus::LaneReportProducer::LaneAgent,
            },
            11,
        )
        .unwrap();
    assert_eq!(kinds(&f, &instance), ["ready"]);
    let states = f
        .runtime
        .federation_lane_states(PEER, &instance, vec![lane_id.clone()], 1 << 20)
        .unwrap();
    let state: serde_json::Value = serde_json::from_str(&states.lanes[0].state_json).unwrap();
    let closed = f
        .runtime
        .federation_close_lane(FederatedClose {
            context: context(&instance, "close-1", "close"),
            remote_lane_id: lane_id.clone(),
            ready_seq: state["latest_report"]["report_seq"].as_u64().unwrap(),
            expected_management_revision: state["management_revision"].as_u64().unwrap(),
            expected_request_revision: state["request_revision"].as_u64().unwrap(),
            note: "accepted".into(),
        })
        .unwrap();
    assert!(closed.applied, "{closed:?}");
    assert_eq!(kinds(&f, &instance), ["ready", "closed"]);
    // The close of a Ready with typed references is applied and records them as reported.
    let record = f
        .storage
        .handle()
        .current_lane_close(lane_id.clone())
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&record.artifact_refs).unwrap(),
        serde_json::json!([
            {"kind": "pull_request", "repo": "turtton/evorch", "number": 1930},
            {"kind": "path", "path": "out/report.html"}
        ])
    );
}

// Given: a cluster whose provider is not set up for the SDK backend
// When: a peer opens a lane, retries the open, and the core restarts
// Then: the lane's start is held with the reason in the same commit that tells the peer, once and
//       not retryable (no retryable notice precedes it), and the restarted core never tries the lane
#[tokio::test]
async fn a_peers_lane_on_a_provider_that_is_not_set_up_is_told_once_and_held() {
    let f = Fixture::new();
    f.model.refuse_setup.lock().unwrap().insert("*".into());
    let project = tempfile::tempdir().unwrap();
    let instance = f
        .runtime
        .federation_register_peer(PEER)
        .unwrap()
        .instance_id;
    let opened = f
        .runtime
        .federation_open_lane(request(&instance, "open-1", project.path()))
        .unwrap();
    let lane_id = remote_lane_id(&opened);
    while kinds(&f, &instance).is_empty() {
        tokio::task::yield_now().await;
    }
    f.runtime
        .federation_open_lane(request(&instance, "open-1", project.path()))
        .unwrap();
    assert_eq!(kinds(&f, &instance), ["start_failed"]);
    let rows = f
        .runtime
        .federation_fetch_journal(PEER, &instance, 0, 10, 1 << 20)
        .unwrap()
        .rows;
    assert!(rows[0].body_json.contains("\"retryable\":false"));
    assert!(rows[0].body_json.contains("setup_required"));
    let lane = f.storage.handle().lane(&lane_id).unwrap().unwrap();
    assert!(
        lane.start_blocked_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("setup_required: "))
    );
    assert!(!lane.is_started());

    let (restarted, model, _events) = f.restarted();
    assert!(restarted.recover_unstarted_lanes().unwrap().is_empty());
    assert!(model.admissions.lock().unwrap().is_empty());
    assert_eq!(kinds(&f, &instance), ["start_failed"]);
}

// Given: a cluster whose provider admission refuses the lane root, as when the provider is
//        unreachable while the core starts
// When: a peer opens a lane, retries the open, and the core restarts once the provider is back
// Then: the peer is told once and the lane stays recoverable (not blocked, nothing started
//       elsewhere); after the restart the same lane starts exactly once and nothing more is told
#[tokio::test]
async fn a_start_that_fails_is_told_once_and_the_lane_starts_when_the_cause_is_gone() {
    let f = Fixture::new();
    f.model
        .reject_admission
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let project = tempfile::tempdir().unwrap();
    let instance = f
        .runtime
        .federation_register_peer(PEER)
        .unwrap()
        .instance_id;
    let opened = f
        .runtime
        .federation_open_lane(request(&instance, "open-1", project.path()))
        .unwrap();
    let lane_id = remote_lane_id(&opened);
    // The refusal is recorded by a detached watcher that emits no signal of its own, so the
    // journal is the only thing to observe; the test runner's hang watchdog bounds this loop.
    while kinds(&f, &instance).is_empty() {
        tokio::task::yield_now().await;
    }
    assert_eq!(kinds(&f, &instance), ["start_failed"]);
    let rows = f
        .runtime
        .federation_fetch_journal(PEER, &instance, 0, 10, 1 << 20)
        .unwrap()
        .rows;
    assert!(rows[0].body_json.contains("lane route unavailable"));
    assert!(rows[0].body_json.contains("\"retryable\":true"));
    assert!(!rows[0].terminal);
    let lane = f.storage.handle().lane(&lane_id).unwrap().unwrap();
    assert_eq!(lane.start_blocked_reason, None);
    assert!(!lane.is_started());

    f.runtime
        .federation_open_lane(request(&instance, "open-1", project.path()))
        .unwrap();
    assert_eq!(kinds(&f, &instance), ["start_failed"]);

    let (runtime, model, mut events) = f.restarted();
    let seed: StartSeed = serde_json::from_str(&lane.start_seed).unwrap();
    assert_eq!(runtime.recover_unstarted_lanes().unwrap(), [seed.run_id]);
    loop {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = events.recv().await.unwrap().kind
            && run_id == seed.run_id.to_string()
        {
            assert_ne!(to, AgentRunPhase::Error, "{reason:?}");
            if to == AgentRunPhase::Waiting {
                break;
            }
        }
    }
    let started = model
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(run, _, _)| run == &seed.run_id.to_string())
        .count();
    assert_eq!(started, 1);
    assert!(runtime.recover_unstarted_lanes().unwrap().is_empty());
    assert_eq!(kinds(&f, &instance), ["start_failed"]);
}
