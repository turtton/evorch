//! The local side of the federation tests (ADR 0050): a real writer with injected integer clocks,
//! shared by the link tests and the tests that carry a cluster's state to the local side.
#![allow(dead_code)]

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use storage::federation_link::*;
use storage::{Storage, StorageConfig, StorageHandle};

pub const LEAD: &str = "lead-thread";
pub const INSTANCE: &str = "instance-1";

pub struct Local {
    pub _dir: tempfile::TempDir,
    pub storage: Storage,
    pub binding: String,
}

pub fn sha(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

pub fn row(
    seq: u64,
    notice: &str,
    lane: &str,
    local: &str,
    kind: &str,
    terminal: bool,
    extra: Value,
) -> IncomingRow {
    let mut body =
        json!({"kind": kind, "lane_id": lane, "local_lane_id": local, "management_revision": 1});
    for (key, value) in extra.as_object().cloned().unwrap_or_default() {
        body[key] = value;
    }
    let text = body.to_string();
    IncomingRow {
        seq,
        notice_id: notice.into(),
        remote_lane_id: lane.into(),
        local_lane_id: local.into(),
        kind: kind.into(),
        terminal,
        body_sha256: sha(&text),
        body_json: text,
    }
}

pub fn page(head: u64, anchor: Option<Anchor>, rows: Vec<IncomingRow>) -> IncomingPage {
    IncomingPage {
        head_seq: head,
        anchor,
        rows,
    }
}

pub fn anchor_of(row: &IncomingRow) -> Anchor {
    Anchor {
        notice_id: row.notice_id.clone(),
        body_sha256: row.body_sha256.clone(),
    }
}

impl Local {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::open(StorageConfig {
            db_path: dir.path().join("local.db"),
            ..Default::default()
        })
        .unwrap();
        let h = storage.handle();
        let binding = h
            .federation_ensure_binding("home".into(), "ctx".into(), "ns".into())
            .unwrap();
        let local = Self {
            _dir: dir,
            storage,
            binding,
        };
        local
            .h()
            .federation_register_result(
                local.binding.clone(),
                Registration {
                    instance_id: INSTANCE.into(),
                    head_seq: 0,
                    anchor: None,
                },
                1,
            )
            .unwrap();
        local
    }

    pub fn h(&self) -> StorageHandle {
        self.storage.handle()
    }

    pub fn open(&self, key: &str) -> FedLane {
        self.open_for(LEAD, key)
    }

    pub fn open_for(&self, lead: &str, key: &str) -> FedLane {
        let (lane, _) = self
            .h()
            .federation_open_intent(NewFedLane {
                lane_id: format!("fed-lane-{key}"),
                lead_thread_id: lead.into(),
                creation_key: key.into(),
                request_hash: format!("hash-{key}"),
                binding_id: self.binding.clone(),
                remote_project_id: "project".into(),
                policy: "attached".into(),
                objective_preview: "do it".into(),
                open_payload_json: "{}".into(),
                at_ns: 5,
            })
            .unwrap();
        lane
    }

    pub fn accept(
        &self,
        cursor: u64,
        anchor: Option<Anchor>,
        head: u64,
        rows: Vec<IncomingRow>,
    ) -> AcceptOutcome {
        self.h()
            .federation_accept_page(
                self.binding.clone(),
                cursor,
                INSTANCE.into(),
                page(head, anchor, rows),
                20,
            )
            .unwrap()
    }

    pub fn binding(&self) -> Binding {
        self.h()
            .federation_binding(self.binding.clone())
            .unwrap()
            .unwrap()
    }

    pub fn outbox(&self) -> Vec<String> {
        let conn = rusqlite::Connection::open(self._dir.path().join("local.db")).unwrap();
        let mut statement = conn
            .prepare("SELECT event_kind FROM lane_notifications WHERE source_kind='federation' AND state='pending' ORDER BY rowid")
            .unwrap();
        statement
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}
