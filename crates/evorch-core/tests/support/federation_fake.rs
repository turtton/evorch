//! A scripted cluster core (C) for the local side's tests (ADR 0050). It sits behind the same
//! `ClusterLink` the relay-backed link implements and answers from the protocol types main
//! defines: every request is validated with the protocol's own `validate` before it is answered,
//! and every reply is validated before it is returned, so the script cannot hold a looser
//! contract than the wire does. It keeps what a real cluster keeps: a journal, the answers it
//! stored under each operation id, and an instance id.
#![allow(dead_code)]
use async_trait::async_trait;
use config::{FederationCluster, FederationClusterKind};
use evorch_core::federation::connector::{ClusterLink, FederationConnector, LinkError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use workbench_protocol::handshake::WireLimits;
use workbench_protocol::namespaces::federation::{
    FederationCommand, FederationOpResult, FederationQuery, FederationReply, FetchJournal,
    GetLaneStates, JournalAnchor, JournalPage, JournalRow, LaneStateView, LaneStatesPage,
    LeadQuestionsPage, ListLeadQuestions, PeerRegistered,
};

pub fn sha(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[derive(Default)]
pub struct Cluster {
    pub instance: String,
    pub journal: Vec<JournalRow>,
    /// Answers by operation id: a retry returns the stored one and applies nothing again.
    pub ops: BTreeMap<String, FederationOpResult>,
    /// Operation ids in the order they were applied.
    pub applied: Vec<String>,
    /// The next `operate` stores its answer but the reply never reaches the caller.
    pub lose_next_reply: bool,
    pub unreachable: bool,
    pub connects: u32,
    /// Fetches that returned rows, with the cursor each was asked from.
    pub fetches: Vec<u64>,
    /// The next fetch returns its page and then drops the link before the caller can use it.
    /// The lead-addressed questions the cluster holds open (its own `UserQuestion` as JSON).
    pub questions: Vec<Value>,
    pub drop_after_next_fetch: bool,
    /// While set, a request for this cluster waits for the test to release it, after saying it
    /// has arrived.
    pub hold: Option<Arc<Hold>>,
}

/// A request held in the cluster: `arrived` says it is there, `release` lets it go. Both keep one
/// permit, so either may come first.
#[derive(Default)]
pub struct Hold {
    pub arrived: tokio::sync::Notify,
    pub release: tokio::sync::Notify,
}

impl Hold {
    async fn wait(&self) {
        self.arrived.notify_one();
        self.release.notified().await;
    }
}

impl Cluster {
    pub fn append(
        &mut self,
        notice: &str,
        remote: &str,
        local: &str,
        kind: &str,
        terminal: bool,
    ) -> u64 {
        self.append_with(notice, remote, local, kind, terminal, json!({}))
    }

    pub fn append_with(
        &mut self,
        notice: &str,
        remote: &str,
        local: &str,
        kind: &str,
        terminal: bool,
        extra: Value,
    ) -> u64 {
        let seq = self.journal.len() as u64 + 1;
        let mut body = json!({"kind": kind, "lane_id": remote, "local_lane_id": local});
        for (key, value) in extra.as_object().cloned().unwrap_or_default() {
            body[key] = value;
        }
        let body = body.to_string();
        self.journal.push(JournalRow {
            seq,
            notice_id: notice.into(),
            remote_lane_id: remote.into(),
            local_lane_id: local.into(),
            kind: kind.into(),
            terminal,
            body_sha256: sha(&body),
            body_json: body,
        });
        seq
    }

    /// Damage the body of the newest row; its recorded hash stays the one of the original text.
    pub fn corrupt_last_body(&mut self) {
        if let Some(row) = self.journal.last_mut() {
            row.body_json = "not json at all".into();
        }
    }

    pub fn anchor(&self, seq: u64) -> Option<JournalAnchor> {
        let row = self
            .journal
            .get(usize::try_from(seq).ok()?.checked_sub(1)?)?;
        Some(JournalAnchor {
            seq,
            notice_id: row.notice_id.clone(),
            body_sha256: row.body_sha256.clone(),
        })
    }
}

pub type Shared = Arc<Mutex<Cluster>>;

pub struct Link(pub Shared);

fn refused(reason: &str) -> LinkError {
    LinkError::Refused(reason.to_owned())
}

fn invalid(error: impl std::fmt::Display) -> LinkError {
    LinkError::Refused(format!("invalid_request: {error}"))
}

#[async_trait]
impl ClusterLink for Link {
    async fn register(&mut self, peer: &str) -> Result<PeerRegistered, LinkError> {
        let hold = self.0.lock().unwrap().hold.clone();
        if let Some(hold) = hold {
            hold.wait().await;
        }
        FederationCommand::RegisterPeer(workbench_protocol::namespaces::federation::RegisterPeer {
            peer_id: peer.to_owned(),
        })
        .validate()
        .map_err(invalid)?;
        let c = self.0.lock().unwrap();
        if c.unreachable {
            return Err(LinkError::Unreachable("down".into()));
        }
        let head = c.journal.len() as u64;
        Ok(PeerRegistered {
            instance_id: c.instance.clone(),
            head_seq: head,
            anchor: c.anchor(head),
        })
    }

    async fn operate(
        &mut self,
        command: FederationCommand,
    ) -> Result<FederationOpResult, LinkError> {
        command.validate().map_err(invalid)?;
        let mut c = self.0.lock().unwrap();
        let (instance, op_id, body) = match &command {
            FederationCommand::OpenRemoteLane(o) => (
                o.expected_instance.clone(),
                o.op_id.clone(),
                json!({"remote_lane_id": format!("remote-{}", o.local_lane_id)}),
            ),
            FederationCommand::SendRemoteInstruction(s) => {
                (s.expected_instance.clone(), s.op_id.clone(), json!({}))
            }
            FederationCommand::CloseRemoteLane(x) => (
                x.expected_instance.clone(),
                x.op_id.clone(),
                json!({"close_id": format!("close-{}", x.op_id)}),
            ),
            FederationCommand::AnswerRemoteGroup(a) => {
                let ids: Vec<String> = match &a.decision {
                    workbench_protocol::namespaces::federation::AnswerDecision::Answer {
                        answers,
                    } => answers.iter().map(|x| x.question_id.clone()).collect(),
                    workbench_protocol::namespaces::federation::AnswerDecision::RouteToUser {
                        ..
                    } => {
                        vec![]
                    }
                };
                (
                    a.expected_instance.clone(),
                    a.op_id.clone(),
                    json!({"question_ids": ids}),
                )
            }
            FederationCommand::RegisterPeer(_) => unreachable!("register has its own call"),
        };
        if c.unreachable {
            return Err(LinkError::Unreachable("down".into()));
        }
        if instance != c.instance {
            return Err(refused("instance_mismatch"));
        }
        let stored = match c.ops.get(&op_id) {
            Some(stored) => stored.clone(),
            None => {
                c.applied.push(op_id.clone());
                let result = FederationOpResult {
                    applied: true,
                    code: String::new(),
                    body_json: body.to_string(),
                };
                c.ops.insert(op_id, result.clone());
                result
            }
        };
        if std::mem::take(&mut c.lose_next_reply) {
            return Err(LinkError::Unreachable("reply lost".into()));
        }
        Ok(stored)
    }

    async fn fetch(&mut self, query: FetchJournal) -> Result<JournalPage, LinkError> {
        FederationQuery::FetchJournal(query.clone())
            .validate(&WireLimits::default())
            .map_err(invalid)?;
        let mut c = self.0.lock().unwrap();
        if c.unreachable {
            return Err(LinkError::Unreachable("down".into()));
        }
        if query.expected_instance != c.instance {
            return Err(refused("instance_mismatch"));
        }
        let head = c.journal.len() as u64;
        if query.after_seq > head {
            return Err(refused("cursor_ahead"));
        }
        let mut bytes = 0_usize;
        let mut rows = Vec::new();
        for row in c.journal.iter().filter(|r| r.seq > query.after_seq) {
            if rows.len() >= query.max_rows as usize
                || (!rows.is_empty() && bytes + row.body_json.len() > query.max_bytes as usize)
            {
                break;
            }
            bytes += row.body_json.len();
            rows.push(row.clone());
        }
        let page = JournalPage {
            head_seq: head,
            anchor: c.anchor(query.after_seq),
            rows,
        };
        FederationReply::Journal(page.clone())
            .validate(&WireLimits::default())
            .map_err(invalid)?;
        if !page.rows.is_empty() {
            c.fetches.push(query.after_seq);
        }
        if std::mem::take(&mut c.drop_after_next_fetch) {
            return Err(LinkError::Unreachable(
                "link dropped after the page was read".into(),
            ));
        }
        Ok(page)
    }

    async fn states(&mut self, query: GetLaneStates) -> Result<LaneStatesPage, LinkError> {
        FederationQuery::GetRemoteLaneStates(query.clone())
            .validate(&WireLimits::default())
            .map_err(invalid)?;
        let c = self.0.lock().unwrap();
        if c.unreachable {
            return Err(LinkError::Unreachable("down".into()));
        }
        let page = LaneStatesPage {
            head_seq: c.journal.len() as u64,
            lanes: query
                .remote_lane_ids
                .into_iter()
                .map(|id| LaneStateView {
                    remote_lane_id: id,
                    ended: false,
                    terminal_seq: None,
                    state_json: json!({"pending_lead_questions": c.questions.len(), "management_revision": 1})
                        .to_string(),
                })
                .collect(),
            unknown: vec![],
            deferred: vec![],
        };
        FederationReply::LaneStates(page.clone())
            .validate(&WireLimits::default())
            .map_err(invalid)?;
        Ok(page)
    }

    async fn questions(
        &mut self,
        query: ListLeadQuestions,
    ) -> Result<LeadQuestionsPage, LinkError> {
        FederationQuery::ListLeadQuestions(query)
            .validate(&WireLimits::default())
            .map_err(invalid)?;
        let questions = self.0.lock().unwrap().questions.clone();
        Ok(LeadQuestionsPage {
            page_json: json!({"questions": questions}).to_string(),
            next_cursor: None,
        })
    }
}

/// One scripted cluster per registered name.
#[derive(Default)]
pub struct Connector(Mutex<BTreeMap<String, Shared>>);

impl Connector {
    pub fn add(&self, name: &str, instance: &str) -> Shared {
        let shared: Shared = Arc::new(Mutex::new(Cluster {
            instance: instance.into(),
            ..Cluster::default()
        }));
        self.0.lock().unwrap().insert(name.into(), shared.clone());
        shared
    }
}

#[async_trait]
impl FederationConnector for Connector {
    async fn connect(
        &self,
        cluster: &FederationCluster,
    ) -> Result<Box<dyn ClusterLink>, LinkError> {
        let shared = self
            .0
            .lock()
            .unwrap()
            .get(&cluster.name)
            .cloned()
            .expect("a scripted cluster");
        let mut c = shared.lock().unwrap();
        c.connects += 1;
        if c.unreachable {
            return Err(LinkError::Unreachable("down".into()));
        }
        drop(c);
        Ok(Box::new(Link(shared)))
    }
}

pub fn kubectl(name: &str, context: &str, target: &str) -> FederationCluster {
    FederationCluster {
        name: name.into(),
        kind: FederationClusterKind::Kubectl,
        kube_context: Some(context.into()),
        namespace: Some("evorch".into()),
        target: Some(target.into()),
        container: None,
        remote_config_dir: None,
        local_config_dir: None,
        projects: vec![],
    }
}
