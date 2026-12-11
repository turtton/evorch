//! ADR 0050, local side: the link's rounds against a scripted cluster. The cluster is an in-memory
//! stand-in behind the same `ClusterLink` the relay-backed link implements, so what is asserted is
//! the bridge's own behaviour: what it commits, what it sends and when it stops. No round waits
//! on a clock; each is driven to its end.
use config::FederationCluster;
use evorch_core::federation::bridge::{Bridge, Flow, LinkState};
use serde_json::json;
use std::sync::Arc;
use storage::federation_link::{FedLaneState, NewFedLane, NewOutbound, OpKind};
use storage::{Storage, StorageConfig, StorageHandle};

#[path = "support/federation_fake.rs"]
mod fake;
use fake::{Connector, kubectl};

struct Fixture {
    _dir: tempfile::TempDir,
    storage: Storage,
    connector: Arc<Connector>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(StorageConfig {
            db_path: dir.path().join("local.db"),
            ..Default::default()
        })
        .unwrap();
        Self {
            _dir: dir,
            storage,
            connector: Arc::new(Connector::default()),
        }
    }

    fn h(&self) -> StorageHandle {
        self.storage.handle()
    }

    fn bridge(&self, clusters: Vec<FederationCluster>) -> Bridge {
        Bridge::new(
            self.h(),
            clusters,
            self.connector.clone(),
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(|| {}),
        )
    }

    /// A binding for a registration, and one lane opened in it.
    fn lane(&self, cluster: &str, context: &str, key: &str) -> (String, String) {
        let binding = self
            .h()
            .federation_ensure_binding(cluster.into(), context.into(), "evorch".into())
            .unwrap();
        let lane_id = format!("fed-lane-{key}");
        self.h()
            .federation_open_intent(NewFedLane {
                lane_id: lane_id.clone(),
                lead_thread_id: "lead".into(),
                creation_key: key.into(),
                request_hash: format!("hash-{key}"),
                binding_id: binding.clone(),
                remote_project_id: "project".into(),
                policy: "attached".into(),
                objective_preview: "work".into(),
                open_payload_json: json!({"remote_project_id": "project", "brief_json": "{}"})
                    .to_string(),
                at_ns: 5,
            })
            .unwrap();
        (binding, lane_id)
    }
}

// Given: a lane whose open is queued, and a cluster whose reply to the first send is lost
// When: rounds run, the cluster then adds a journal row for the lane, and the lead queues a send
// Then: the open is sent again with the same operation id and the cluster applies it once, the
//       lane learns its remote id, the row is accepted at the cursor, and the send waits for the
//       open and is then applied once too
#[tokio::test]
async fn a_lost_reply_is_sent_again_under_the_same_operation_id_and_applied_once() {
    let f = Fixture::new();
    let cluster = f.connector.add("homelab", "instance-1");
    let registered = kubectl("homelab", "ctx", "statefulset/core");
    let bridge = f.bridge(vec![registered]);
    let (binding, lane) = f.lane("homelab", "ctx", "k1");
    let mut state = LinkState::default();
    cluster.lock().unwrap().lose_next_reply = true;

    let first = bridge.round(&binding, &mut state).await;
    assert_eq!(first, Flow::Failed, "the lost reply drops the link");
    assert!(!state.has_link());
    let pending = f
        .h()
        .federation_outbound(binding.clone(), format!("open-{lane}"))
        .unwrap()
        .unwrap();
    assert!(
        pending.attempted && pending.state == "pending",
        "attempted and unanswered"
    );

    let second = bridge.round(&binding, &mut state).await;
    assert_ne!(second, Flow::Failed);
    {
        let c = cluster.lock().unwrap();
        assert_eq!(c.applied, [format!("open-{lane}")], "applied once");
    }
    let fed = f.h().federated_lane(lane.clone()).unwrap().unwrap();
    assert_eq!(fed.state, FedLaneState::Open);
    assert_eq!(
        fed.remote_lane_id.as_deref(),
        Some(format!("remote-{lane}").as_str())
    );

    cluster
        .lock()
        .unwrap()
        .append("n1", &format!("remote-{lane}"), &lane, "ready", false);
    bridge.round(&binding, &mut state).await;
    assert_eq!(
        f.h()
            .federation_binding(binding.clone())
            .unwrap()
            .unwrap()
            .cursor,
        1
    );
}

// Given: bindings whose cluster restarted with a new instance, whose journal ends before the
//        position accepted, whose head went below one it reported, and one that is healthy
// When: each runs a round
// Then: the first two stop for good with their own reasons and are never connected to again, an
//       operation that left shows as unknown and one that never left stays pending, and the
//       healthy binding goes on
#[tokio::test]
async fn a_changed_or_regressed_cluster_stops_its_binding_and_nothing_else() {
    let f = Fixture::new();
    let a = f.connector.add("a", "a-1");
    let b = f.connector.add("b", "b-1");
    let c = f.connector.add("c", "c-1");
    let d = f.connector.add("d", "d-1");
    let bridge = f.bridge(vec![
        kubectl("a", "ctx-a", "x"),
        kubectl("b", "ctx-b", "x"),
        kubectl("c", "ctx-c", "x"),
        kubectl("d", "ctx-d", "x"),
    ]);
    let (a_binding, a_lane) = f.lane("a", "ctx-a", "ka");
    let (b_binding, _) = f.lane("b", "ctx-b", "kb");
    let (c_binding, c_lane) = f.lane("c", "ctx-c", "kc");
    let (d_binding, _) = f.lane("d", "ctx-d", "kd");
    let (mut sa, mut sb, mut sc, mut sd) = (
        LinkState::default(),
        LinkState::default(),
        LinkState::default(),
        LinkState::default(),
    );
    for _ in 0..2 {
        for (binding, state) in [
            (&a_binding, &mut sa),
            (&b_binding, &mut sb),
            (&c_binding, &mut sc),
            (&d_binding, &mut sd),
        ] {
            bridge.round(binding, state).await;
        }
    }
    for (cluster, name) in [(&a, "a"), (&b, "b"), (&c, "c"), (&d, "d")] {
        for n in 1..=3 {
            let lane = format!("remote-fed-lane-k{name}");
            cluster.lock().unwrap().append(
                &format!("{name}{n}"),
                &lane,
                &format!("fed-lane-k{name}"),
                "milestone",
                false,
            );
        }
    }
    for (binding, state) in [
        (&a_binding, &mut sa),
        (&b_binding, &mut sb),
        (&c_binding, &mut sc),
        (&d_binding, &mut sd),
    ] {
        bridge.round(binding, state).await;
    }
    // a: the cluster is restored with another instance id. b: its journal loses rows it showed.
    a.lock().unwrap().instance = "a-restored".into();
    b.lock().unwrap().journal.truncate(1);
    // d reported a head of 5 in a states reply but its journal now ends at 4.
    d.lock().unwrap().append(
        "d4",
        "remote-fed-lane-kd",
        "fed-lane-kd",
        "milestone",
        false,
    );
    f.h()
        .federation_apply_states(d_binding.clone(), "d-1".into(), 5, vec![], vec![], 30)
        .unwrap();
    // An operation queued for a before it learns of the change leaves and meets the new instance.
    f.h()
        .federation_enqueue(
            a_lane.clone(),
            storage::federation_link::NewOutbound {
                op_id: "send-1".into(),
                lane_id: a_lane.clone(),
                kind: storage::federation_link::OpKind::Send,
                payload_json: json!({"message": "m", "expected_management_revision": 1, "expected_brief_revision": 1}).to_string(),
                request_hash: "h".into(),
                at_ns: 9,
            },
        )
        .unwrap();
    let mut a_after = LinkState::default();
    assert_eq!(bridge.round(&a_binding, &mut a_after).await, Flow::Halted);
    assert_eq!(
        bridge.round(&b_binding, &mut LinkState::default()).await,
        Flow::Halted
    );
    assert_eq!(
        bridge.round(&d_binding, &mut LinkState::default()).await,
        Flow::Halted
    );
    let reason = |binding: &str| {
        f.h()
            .federation_binding(binding.into())
            .unwrap()
            .unwrap()
            .halted
            .map(|h| h.reason)
    };
    assert_eq!(reason(&a_binding).as_deref(), Some("instance_mismatch"));
    assert_eq!(reason(&b_binding).as_deref(), Some("cursor_ahead"));
    assert_eq!(reason(&d_binding).as_deref(), Some("journal_regressed"));
    assert_eq!(reason(&c_binding), None);
    let connects = (a.lock().unwrap().connects, b.lock().unwrap().connects);
    assert_eq!(
        bridge.round(&a_binding, &mut LinkState::default()).await,
        Flow::Halted
    );
    assert_eq!(
        (a.lock().unwrap().connects, b.lock().unwrap().connects),
        connects,
        "no connection for a halted binding"
    );
    let send = f
        .h()
        .federation_outbound(a_binding.clone(), "send-1".into())
        .unwrap()
        .unwrap();
    assert!(
        !send.attempted && send.state == "pending",
        "never left, so it is not unknown"
    );

    c.lock()
        .unwrap()
        .append("c4", "remote-fed-lane-kc", &c_lane, "milestone", false);
    assert_ne!(bridge.round(&c_binding, &mut sc).await, Flow::Halted);
    assert_eq!(
        f.h().federation_binding(c_binding).unwrap().unwrap().cursor,
        4
    );
}

// Given: a lane in a cluster that is registered by (context, namespace)
// When: the registration is removed, names another context, or only moves its workload locator
// Then: no connection is made for the first two and the lead is told once; a changed locator
//       alone is followed
#[tokio::test]
async fn work_follows_the_registration_not_the_workload_name() {
    let f = Fixture::new();
    let cluster = f.connector.add("homelab", "instance-1");
    let (binding, _) = f.lane("homelab", "ctx", "k1");
    let mut state = LinkState::default();

    let removed = f.bridge(vec![]);
    assert_eq!(removed.round(&binding, &mut state).await, Flow::Idle);
    let moved = f.bridge(vec![kubectl("homelab", "other-ctx", "statefulset/core")]);
    assert_eq!(moved.round(&binding, &mut state).await, Flow::Idle);
    assert_eq!(cluster.lock().unwrap().connects, 0);

    let renamed_workload = f.bridge(vec![kubectl("homelab", "ctx", "statefulset/renamed")]);
    renamed_workload.round(&binding, &mut state).await;
    assert_eq!(cluster.lock().unwrap().connects, 1);
}

// Given: two clusters, the first not answering
// When: each binding runs a round
// Then: the first fails and keeps its work, the second accepts its notice in the same pass
#[tokio::test]
async fn a_cluster_that_does_not_answer_holds_back_no_other() {
    let f = Fixture::new();
    let a = f.connector.add("a", "a-1");
    let b = f.connector.add("b", "b-1");
    let bridge = f.bridge(vec![kubectl("a", "ctx-a", "x"), kubectl("b", "ctx-b", "x")]);
    let (a_binding, _) = f.lane("a", "ctx-a", "ka");
    let (b_binding, b_lane) = f.lane("b", "ctx-b", "kb");
    let (mut sa, mut sb) = (LinkState::default(), LinkState::default());
    bridge.round(&b_binding, &mut sb).await;
    b.lock()
        .unwrap()
        .append("n1", "remote-fed-lane-kb", &b_lane, "ready", false);
    a.lock().unwrap().unreachable = true;

    assert_eq!(bridge.round(&a_binding, &mut sa).await, Flow::Failed);
    bridge.round(&b_binding, &mut sb).await;

    assert_eq!(
        f.h().federation_binding(b_binding).unwrap().unwrap().cursor,
        1
    );
    assert!(
        f.h().federation_binding_has_work(a_binding).unwrap(),
        "its work waits"
    );
}

// Given: 65 open lanes in one binding, more than one status read holds
// When: two rounds run with nothing else to do
// Then: every lane's current values were read, because the lanes read longest ago go first
#[tokio::test]
async fn every_open_lane_is_read_within_two_rounds() {
    let f = Fixture::new();
    let _cluster = f.connector.add("homelab", "instance-1");
    let bridge = f.bridge(vec![kubectl("homelab", "ctx", "statefulset/core")]);
    let mut lanes = Vec::new();
    let mut binding = String::new();
    for n in 0..65 {
        let (b, lane) = f.lane("homelab", "ctx", &format!("k{n:02}"));
        binding = b;
        lanes.push(lane);
    }
    let mut state = LinkState::default();
    // Open them all; each round sends the first waiting operation of up to eight lanes.
    while !f
        .h()
        .federation_next_ops(binding.clone(), 1)
        .unwrap()
        .is_empty()
    {
        bridge.round(&binding, &mut state).await;
    }
    for lane in &lanes {
        let lane = f.h().federated_lane(lane.clone()).unwrap().unwrap();
        assert!(lane.remote_lane_id.is_some(), "opened");
    }
    for _ in 0..2 {
        bridge.round(&binding, &mut state).await;
    }
    for lane in lanes {
        let lane = f.h().federated_lane(lane).unwrap().unwrap();
        assert!(lane.current.is_some(), "{} was read", lane.lane_id);
    }
}

// Given: a lane whose close the cluster applied while its reply was lost, a second close that
//        never left, and a cluster whose journal then ends the lane
// When: the rounds after the reconnect read the journal first
// Then: the lane is closed once; the close that left is answered from the cluster's stored
//       result under the same operation id and applied once, and only the one that never left
//       is refused as ended
#[tokio::test]
async fn a_close_that_left_is_answered_after_the_lane_has_ended() {
    let f = Fixture::new();
    let cluster = f.connector.add("homelab", "instance-1");
    let bridge = f.bridge(vec![kubectl("homelab", "ctx", "statefulset/core")]);
    let (binding, lane) = f.lane("homelab", "ctx", "k1");
    let mut state = LinkState::default();
    bridge.round(&binding, &mut state).await;
    assert_eq!(
        f.h().federated_lane(lane.clone()).unwrap().unwrap().state,
        FedLaneState::Open
    );
    let close = |op: &str, ready: u64| NewOutbound {
        op_id: op.into(),
        lane_id: lane.clone(),
        kind: OpKind::Close,
        payload_json: json!({"ready_seq": ready, "expected_management_revision": 1,
            "expected_request_revision": 1, "note": "done"})
        .to_string(),
        request_hash: format!("hash-{op}"),
        at_ns: 6,
    };
    f.h()
        .federation_enqueue(lane.clone(), close("close-a", 1))
        .unwrap();
    cluster.lock().unwrap().lose_next_reply = true;
    assert_eq!(bridge.round(&binding, &mut state).await, Flow::Failed);
    f.h()
        .federation_enqueue(lane.clone(), close("close-b", 2))
        .unwrap();
    cluster
        .lock()
        .unwrap()
        .append("n-closed", &format!("remote-{lane}"), &lane, "closed", true);

    while bridge.round(&binding, &mut state).await == Flow::More {}

    assert_eq!(
        f.h().federated_lane(lane.clone()).unwrap().unwrap().state,
        FedLaneState::Closed
    );
    let a = f
        .h()
        .federation_outbound(binding.clone(), "close-a".into())
        .unwrap()
        .unwrap();
    assert_eq!(
        a.state, "done",
        "the stored result of the close that left is taken"
    );
    let b = f
        .h()
        .federation_outbound(binding.clone(), "close-b".into())
        .unwrap()
        .unwrap();
    assert_eq!(b.state, "rejected");
    assert!(b.result_json.unwrap().contains("federation_ended"));
    let applied = cluster.lock().unwrap().applied.clone();
    assert_eq!(applied.iter().filter(|op| *op == "close-a").count(), 1);
    assert!(!applied.contains(&"close-b".to_owned()));
}
