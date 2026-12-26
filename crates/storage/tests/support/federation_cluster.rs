//! The cluster side of the federation tests (ADR 0050): a real writer with injected integer clocks,
//! shared by the journal tests and the tests that carry a cluster's state to the local side.
#![allow(dead_code)]

use event_bus::UserQuestion;
use rusqlite::Connection;
use serde_json::Value;
use storage::federation::*;
use storage::lane_delivery::ArtifactRevision;
use storage::lanes::{
    LaneBrief, LanePolicy, LaneReportInput, LaneReportProducer, LaneStatus, NewLane,
};
use storage::{Storage, StorageConfig, StorageHandle};

pub const PEER: &str = "peer-a";

pub struct Cluster {
    pub _dir: tempfile::TempDir,
    pub path: std::path::PathBuf,
    pub storage: Storage,
    pub instance: String,
}

impl Cluster {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cluster.db");
        let storage = Storage::open(StorageConfig {
            db_path: path.clone(),
            ..Default::default()
        })
        .unwrap();
        let instance = storage
            .handle()
            .federation_register_peer(PEER.into(), 1)
            .unwrap()
            .instance_id;
        Self {
            _dir: dir,
            path,
            storage,
            instance,
        }
    }
    pub fn h(&self) -> StorageHandle {
        self.storage.handle()
    }
    pub fn sql(&self) -> Connection {
        let conn = Connection::open(&self.path).unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        conn
    }
    pub fn ctx(&self, peer: &str, op: &str, hash: &str) -> OpContext {
        OpContext {
            peer_id: peer.into(),
            expected_instance: self.instance.clone(),
            op_id: op.into(),
            request_hash: hash.into(),
            at_ns: 10,
        }
    }
    pub fn open(&self, peer: &str, local: &str, op: &str) -> String {
        let proxy = proxy_thread_id(peer);
        let lane_id = format!("lane-{op}");
        self.h().federation_register_peer(peer.into(), 1).unwrap();
        let opened = self
            .h()
            .federation_open_lane(FederatedOpen {
                context: self.ctx(peer, op, "h"),
                local_lane_id: local.into(),
                lane: NewLane {
                    lane_id: lane_id.clone(),
                    thread_id: format!("thread-{op}"),
                    origin_thread_id: proxy,
                    origin_run_id: external_run_id(peer),
                    creation_key: op.into(),
                    brief: LaneBrief {
                        verification_requirements: Default::default(),
                        objective: "implement".into(),
                        inputs: vec![],
                        deliverables: vec![],
                        acceptance_criteria: vec!["verified".into()],
                        constraints: vec![],
                        workspace: Default::default(),
                        report_policy: LanePolicy::Attached,
                    },
                    start_seed: "seed".into(),
                    project_id: None,
                    project_root: None,
                    title: None,
                    at_ns: 2,
                },
            })
            .unwrap();
        assert!(opened.outcome.applied, "{:?}", opened.outcome);
        lane_id
    }
    pub fn report(&self, lane: &str, status: LaneStatus, sha: char, summary: &str) {
        self.report_with(lane, status, sha, summary, vec![]);
    }
    pub fn report_with(
        &self,
        lane: &str,
        status: LaneStatus,
        sha: char,
        summary: &str,
        artifact_refs: Vec<storage::lanes::LaneArtifactRef>,
    ) {
        self.h()
            .append_lane_report_with_delivery(
                lane.into(),
                1,
                LaneReportInput {
                    status,
                    summary: summary.into(),
                    artifact_refs,
                    needs_human: false,
                    question_refs: vec![],
                    reason_code: None,
                    producer: LaneReportProducer::LaneAgent,
                    artifact_revision: Some(ArtifactRevision::CommitSha(
                        sha.to_string().repeat(40),
                    )),
                    failure_episode: None,
                },
                3,
            )
            .unwrap();
    }
    pub fn ask(&self, lane: &str, nonce: &str, count: u32) -> Vec<UserQuestion> {
        let group = UserQuestion::new_group(
            nonce,
            "run-1",
            "run-1",
            "chat:Orchestrator:thread-open-1",
            "scope",
            0,
            (0..count)
                .map(|i| event_bus::QuestionPrompt {
                    heading: format!("q{i}"),
                    body: format!("body {i}"),
                    options: vec![],
                    blocking: true,
                })
                .collect(),
        );
        let first = group[0].clone();
        self.h()
            .create_lane_questions(
                lane.into(),
                group.clone(),
                storage::lane_delivery::QuestionRequester {
                    run_id: first.run_id,
                    root_run_id: first.root_run_id,
                    thread_id: "thread-open-1".into(),
                },
                storage::lane_delivery::LaneDeliveryBinding::Bound,
                4,
            )
            .unwrap();
        group
    }
    pub fn rows(&self, peer: &str) -> Vec<JournalRow> {
        self.h()
            .federation_fetch_journal(peer.into(), self.instance.clone(), 0, 100, 1 << 20)
            .unwrap()
            .rows
    }
    pub fn state(&self, lane: &str) -> Value {
        let page = self
            .h()
            .federation_lane_states(
                PEER.into(),
                self.instance.clone(),
                vec![lane.into()],
                1 << 20,
            )
            .unwrap();
        serde_json::from_str(&page.lanes[0].state_json).unwrap()
    }
    pub fn close_request(&self, lane: &str, op: &str, hash: &str) -> FederatedClose {
        let state = self.state(lane);
        FederatedClose {
            context: self.ctx(PEER, op, hash),
            remote_lane_id: lane.into(),
            ready_seq: state["latest_report"]["report_seq"].as_u64().unwrap(),
            expected_management_revision: state["management_revision"].as_u64().unwrap(),
            expected_request_revision: state["request_revision"].as_u64().unwrap(),
            note: "accepted".into(),
        }
    }
}
