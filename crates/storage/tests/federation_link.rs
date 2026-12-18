//! ADR 0050, local side: accepting the cluster's journal, the intents and operations of the
//! lead's lanes, and what a stopped binding shows. Driven through the real writer with
//! injected integer clocks.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use storage::federation_link::*;
use storage::{Storage, StorageConfig, StorageError, StorageHandle};

const LEAD: &str = "lead-thread";
const INSTANCE: &str = "instance-1";

struct Local {
    _dir: tempfile::TempDir,
    storage: Storage,
    binding: String,
}

fn sha(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn row(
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

fn page(head: u64, anchor: Option<Anchor>, rows: Vec<IncomingRow>) -> IncomingPage {
    IncomingPage {
        head_seq: head,
        anchor,
        rows,
    }
}

fn anchor_of(row: &IncomingRow) -> Anchor {
    Anchor {
        notice_id: row.notice_id.clone(),
        body_sha256: row.body_sha256.clone(),
    }
}

impl Local {
    fn new() -> Self {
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

    fn h(&self) -> StorageHandle {
        self.storage.handle()
    }

    fn open(&self, key: &str) -> FedLane {
        self.open_for(LEAD, key)
    }

    fn open_for(&self, lead: &str, key: &str) -> FedLane {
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

    fn accept(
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

    fn binding(&self) -> Binding {
        self.h()
            .federation_binding(self.binding.clone())
            .unwrap()
            .unwrap()
    }

    fn outbox(&self) -> Vec<String> {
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

// Given: a lane the lead opened and a page of the cluster's journal for it
// When: the page is accepted, then offered again, then continued
// Then: the notices, the lead's outbox rows and the cursor commit together, the lane learns its
//       remote id from the first row, and the same page changes nothing
#[test]
fn a_contiguous_page_is_accepted_once_and_continues_from_its_last_row() {
    let local = Local::new();
    let lane = local.open("k1");
    let ready = row(
        1,
        "n1",
        "remote-1",
        &lane.lane_id,
        "ready",
        false,
        json!({}),
    );
    let failed = row(
        2,
        "n2",
        "remote-1",
        &lane.lane_id,
        "failed",
        false,
        json!({}),
    );
    let outcome = local.accept(0, None, 2, vec![ready.clone(), failed.clone()]);
    assert_eq!(
        outcome,
        AcceptOutcome::Accepted {
            cursor: 2,
            rows: 2,
            quarantined: 0
        }
    );
    let after = local.binding();
    assert_eq!((after.cursor, after.head_seen), (2, 2));
    assert_eq!(after.anchor, Some(anchor_of(&failed)));
    let lane = local.h().federated_lane(lane.lane_id).unwrap().unwrap();
    assert_eq!(lane.remote_lane_id.as_deref(), Some("remote-1"));
    assert_eq!(lane.state, FedLaneState::Open);
    assert_eq!(local.outbox(), ["ready", "failed"]);

    assert_eq!(
        local.accept(0, None, 2, vec![ready, failed.clone()]),
        AcceptOutcome::Stale,
        "a page asked for an earlier cursor is not applied"
    );
    let next = row(
        3,
        "n3",
        "remote-1",
        &lane.lane_id,
        "milestone",
        false,
        json!({}),
    );
    assert_eq!(
        local.accept(2, Some(anchor_of(&failed)), 3, vec![next]),
        AcceptOutcome::Accepted {
            cursor: 3,
            rows: 1,
            quarantined: 0
        }
    );
    assert_eq!(local.outbox(), ["ready", "failed", "milestone"]);
}

// Given: pages that do not continue what was accepted
// When: each is offered
// Then: the binding stops for the reason that names it, nothing of the page is kept, and the
//       operations that may have left show as unknown while those that never left do not
#[test]
fn a_page_that_does_not_continue_the_journal_stops_the_binding() {
    type Case = (
        &'static str,
        Box<dyn Fn(&Local, &IncomingRow) -> AcceptOutcome>,
    );
    let cases: [Case; 4] = [
        (
            "journal_gap",
            Box::new(|l, first| {
                let skipped = row(
                    3,
                    "n3",
                    "remote-1",
                    first.local_lane_id.as_str(),
                    "ready",
                    false,
                    json!({}),
                );
                l.accept(1, Some(anchor_of(first)), 3, vec![skipped])
            }),
        ),
        (
            "journal_diverged",
            Box::new(|l, first| {
                let other = Anchor {
                    notice_id: "other".into(),
                    body_sha256: first.body_sha256.clone(),
                };
                let next = row(
                    2,
                    "n2",
                    "remote-1",
                    first.local_lane_id.as_str(),
                    "ready",
                    false,
                    json!({}),
                );
                l.accept(1, Some(other), 2, vec![next])
            }),
        ),
        (
            "journal_conflict",
            Box::new(|l, first| {
                let different = row(
                    2,
                    "n1",
                    "remote-1",
                    first.local_lane_id.as_str(),
                    "ready",
                    false,
                    json!({}),
                );
                l.accept(1, Some(anchor_of(first)), 2, vec![different])
            }),
        ),
        (
            "journal_unreadable",
            Box::new(|l, first| {
                let mut broken = row(
                    2,
                    "n2",
                    "remote-1",
                    first.local_lane_id.as_str(),
                    "ready",
                    false,
                    json!({}),
                );
                broken.remote_lane_id.clear();
                l.accept(1, Some(anchor_of(first)), 2, vec![broken])
            }),
        ),
    ];
    for (reason, offer) in cases {
        let local = Local::new();
        let lane = local.open("k1");
        let first = row(
            1,
            "n1",
            "remote-1",
            &lane.lane_id,
            "ready",
            false,
            json!({}),
        );
        local.accept(0, None, 1, vec![first.clone()]);
        let (sent, _) = local
            .h()
            .federation_enqueue(
                lane.lane_id.clone(),
                NewOutbound {
                    op_id: "send-1".into(),
                    lane_id: lane.lane_id.clone(),
                    kind: OpKind::Send,
                    payload_json: "{}".into(),
                    request_hash: "h".into(),
                    at_ns: 6,
                },
            )
            .unwrap();
        let (queued, _) = local
            .h()
            .federation_enqueue(
                lane.lane_id.clone(),
                NewOutbound {
                    op_id: "send-2".into(),
                    lane_id: lane.lane_id.clone(),
                    kind: OpKind::Send,
                    payload_json: "{}".into(),
                    request_hash: "h2".into(),
                    at_ns: 6,
                },
            )
            .unwrap();
        // The open operation was never answered; mark the first send as one that left.
        let open = local
            .h()
            .federation_outbound(local.binding.clone(), format!("open-{}", lane.lane_id))
            .unwrap()
            .unwrap();
        local.h().federation_mark_attempted(open.id).unwrap();
        let before = local.outbox().len();
        assert_eq!(
            offer(&local, &first),
            AcceptOutcome::Halted(reason.into()),
            "{reason}"
        );
        let after = local.binding();
        assert_eq!(
            after.halted.as_ref().map(|h| h.reason.as_str()),
            Some(reason)
        );
        assert_eq!(after.cursor, 1, "{reason}: nothing of the page is kept");
        let state = |id: &str| {
            local
                .h()
                .federation_outbound(local.binding.clone(), id.into())
                .unwrap()
                .unwrap()
                .state
        };
        assert_eq!(
            state(&format!("open-{}", lane.lane_id)),
            "unknown",
            "{reason}: it may have reached the cluster"
        );
        assert_eq!(state(&sent.op_id), "pending", "{reason}: it never left");
        assert_eq!(state(&queued.op_id), "pending");
        assert_eq!(
            local.outbox().len(),
            before + 1,
            "{reason}: the lead is told once"
        );
        assert_eq!(
            local.outbox().last().map(String::as_str),
            Some("binding_halted")
        );
        let execution = local.h().federated_execution(lane.clone()).unwrap();
        assert_eq!(execution.halted.as_deref(), Some(reason));
        assert_eq!(
            (
                execution.unknown_ops,
                execution.pending_ops,
                execution.not_sent_ops
            ),
            (1, 0, 2),
            "what never left is shown as not sent, apart from what waits to be sent"
        );
        assert!(matches!(
            local.h().federation_enqueue(
                lane.lane_id.clone(),
                NewOutbound {
                    op_id: "send-3".into(),
                    lane_id: lane.lane_id.clone(),
                    kind: OpKind::Send,
                    payload_json: "{}".into(),
                    request_hash: "h3".into(),
                    at_ns: 7,
                }
            ),
            Err(StorageError::FederationRejected("binding_halted"))
        ));
        assert_eq!(
            local.accept(1, Some(anchor_of(&first)), 1, vec![]),
            AcceptOutcome::Stale,
            "a later page does not lift the stop"
        );
    }
}

// Given: a registration answer for a binding that accepted rows
// When: the cluster reports a journal shorter than the cursor, shorter than what it reported
//       before, another instance, or the row at the cursor changed
// Then: each is its own permanent stop; a cluster that only grew is accepted
#[test]
fn registration_tells_a_restored_cluster_from_one_that_only_grew() {
    let check = |head: u64, instance: &str, anchor_notice: &str| {
        let local = Local::new();
        let lane = local.open("k1");
        let rows = vec![
            row(
                1,
                "n1",
                "remote-1",
                &lane.lane_id,
                "ready",
                false,
                json!({}),
            ),
            row(
                2,
                "n2",
                "remote-1",
                &lane.lane_id,
                "ready",
                false,
                json!({}),
            ),
        ];
        local.accept(0, None, 4, rows.clone());
        // head_seen is 4 while the cursor is 2 (rows 3 and 4 not fetched yet)
        local
            .h()
            .federation_register_result(
                local.binding.clone(),
                Registration {
                    instance_id: instance.into(),
                    head_seq: head,
                    anchor: Some((
                        head,
                        Anchor {
                            notice_id: anchor_notice.into(),
                            body_sha256: rows[1].body_sha256.clone(),
                        },
                    )),
                },
                30,
            )
            .unwrap()
    };
    assert_eq!(check(5, INSTANCE, "x"), RegisterOutcome::Ready);
    assert_eq!(check(4, INSTANCE, "x"), RegisterOutcome::Ready);
    assert_eq!(
        check(3, INSTANCE, "x"),
        RegisterOutcome::Halted("journal_regressed".into())
    );
    assert_eq!(
        check(1, INSTANCE, "x"),
        RegisterOutcome::Halted("cursor_ahead".into())
    );
    assert_eq!(
        check(4, "instance-2", "x"),
        RegisterOutcome::Halted("instance_mismatch".into())
    );
}

// Given: a row whose body does not match its hash, an unknown lane, and a terminal row with a
//        damaged body
// When: they are accepted in one page
// Then: each is stored and shown as quarantined with its reason, the lead is told, the
//       terminal envelope still ends its lane, and the rows after them are accepted
#[test]
fn damaged_bodies_and_unknown_lanes_are_set_aside_without_blocking_the_rest() {
    let local = Local::new();
    let a = local.open("a");
    let b = local.open("b");
    let mut damaged = row(1, "n1", "remote-a", &a.lane_id, "ready", false, json!({}));
    damaged.body_sha256 = "0".repeat(64);
    let unknown = row(
        2,
        "n2",
        "remote-x",
        "fed-lane-none",
        "ready",
        false,
        json!({}),
    );
    let mut closed = row(
        3,
        "n3",
        "remote-b",
        &b.lane_id,
        "closed",
        true,
        json!({"close_id": "c1"}),
    );
    closed.body_json = "not json".into();
    closed.body_sha256 = sha("not json");
    let fine = row(4, "n4", "remote-a", &a.lane_id, "ready", false, json!({}));
    let outcome = local.accept(0, None, 4, vec![damaged, unknown, closed, fine]);
    assert_eq!(
        outcome,
        AcceptOutcome::Accepted {
            cursor: 4,
            rows: 4,
            quarantined: 3
        }
    );
    let notices = local.h().federation_notices(local.binding.clone()).unwrap();
    let reasons: Vec<_> = notices
        .iter()
        .filter(|n| n.stream == INSTANCE)
        .map(|n| (n.seq, n.state.as_str(), n.reason.as_deref()))
        .collect();
    assert_eq!(
        reasons,
        [
            (1, "quarantined", Some("body_damaged")),
            (2, "quarantined", Some("unknown_lane")),
            (3, "quarantined", Some("body_damaged")),
            (4, "accepted", None)
        ]
    );
    let closed = local.h().federated_lane(b.lane_id).unwrap().unwrap();
    assert_eq!(
        closed.state,
        FedLaneState::Closed,
        "the envelope alone ends the lane"
    );
    assert!(
        local
            .outbox()
            .iter()
            .any(|kind| kind == "journal_quarantined")
    );
    assert_eq!(local.outbox().last().map(String::as_str), Some("ready"));
    let execution = local
        .h()
        .federated_execution(local.h().federated_lane(a.lane_id).unwrap().unwrap())
        .unwrap();
    assert_eq!(execution.quarantined, 1);
}

// Given: a terminal row for a lane whose open was never answered, then the open's answer
// When: the open answer arrives after the terminal record
// Then: the lane stays closed (the late answer does not reopen it) and its waiting operations
//       were refused with the end
#[test]
fn a_terminal_record_is_final_even_before_the_open_is_answered() {
    let local = Local::new();
    let lane = local.open("k1");
    let (send, _) = local
        .h()
        .federation_enqueue(
            lane.lane_id.clone(),
            NewOutbound {
                op_id: "send-1".into(),
                lane_id: lane.lane_id.clone(),
                kind: OpKind::Send,
                payload_json: "{}".into(),
                request_hash: "h".into(),
                at_ns: 6,
            },
        )
        .unwrap();
    let closed = row(
        1,
        "n1",
        "remote-1",
        &lane.lane_id,
        "closed",
        true,
        json!({}),
    );
    local.accept(0, None, 1, vec![closed]);
    let open = local
        .h()
        .federation_outbound(local.binding.clone(), format!("open-{}", lane.lane_id))
        .unwrap()
        .unwrap();
    local
        .h()
        .federation_apply_answer(
            open.id,
            OpAnswer {
                applied: true,
                code: String::new(),
                body_json: json!({"remote_lane_id": "remote-1"}).to_string(),
            },
            25,
        )
        .unwrap();
    let after = local
        .h()
        .federated_lane(lane.lane_id.clone())
        .unwrap()
        .unwrap();
    assert_eq!(after.state, FedLaneState::Closed);
    assert_eq!(after.remote_lane_id.as_deref(), Some("remote-1"));
    let send = local
        .h()
        .federation_outbound(local.binding.clone(), send.op_id)
        .unwrap()
        .unwrap();
    assert_eq!(send.state, "rejected");
    assert!(matches!(
        local.h().federation_enqueue(
            lane.lane_id.clone(),
            NewOutbound {
                op_id: "send-2".into(),
                lane_id: lane.lane_id,
                kind: OpKind::Send,
                payload_json: "{}".into(),
                request_hash: "h2".into(),
                at_ns: 7,
            }
        ),
        Err(StorageError::FederationRejected("federation_ended"))
    ));
}

// Given: the same creation key asked twice and once with another request
// When: the intents are opened
// Then: one lane and one open operation exist, a different request under the key is refused,
//       and a retried operation takes no new slot while a full queue refuses a new one
#[test]
fn an_intent_is_one_lane_and_the_queue_is_bounded() {
    let local = Local::new();
    let lane = local.open("k1");
    let again = local.open("k1");
    assert_eq!(lane.lane_id, again.lane_id);
    let (_, created) = local
        .h()
        .federation_open_intent(NewFedLane {
            lane_id: lane.lane_id.clone(),
            lead_thread_id: LEAD.into(),
            creation_key: "k1".into(),
            request_hash: "hash-k1".into(),
            binding_id: local.binding.clone(),
            remote_project_id: "project".into(),
            policy: "attached".into(),
            objective_preview: "do it".into(),
            open_payload_json: "{}".into(),
            at_ns: 9,
        })
        .unwrap();
    assert!(!created);
    assert!(matches!(
        local.h().federation_open_intent(NewFedLane {
            lane_id: "fed-lane-other".into(),
            lead_thread_id: LEAD.into(),
            creation_key: "k1".into(),
            request_hash: "another".into(),
            binding_id: local.binding.clone(),
            remote_project_id: "project".into(),
            policy: "attached".into(),
            objective_preview: "x".into(),
            open_payload_json: "{}".into(),
            at_ns: 9,
        }),
        Err(StorageError::FederationRejected("lane_conflict"))
    ));
    let op = |id: &str| NewOutbound {
        op_id: id.into(),
        lane_id: lane.lane_id.clone(),
        kind: OpKind::Send,
        payload_json: "{}".into(),
        request_hash: id.into(),
        at_ns: 6,
    };
    for index in 0..255 {
        local
            .h()
            .federation_enqueue(lane.lane_id.clone(), op(&format!("op-{index}")))
            .unwrap();
    }
    let (_, created) = local
        .h()
        .federation_enqueue(lane.lane_id.clone(), op("op-0"))
        .unwrap();
    assert!(!created, "a retry takes no slot");
    assert!(matches!(
        local
            .h()
            .federation_enqueue(lane.lane_id.clone(), op("one-more")),
        Err(StorageError::FederationRejected("federation_queue_full"))
    ));
    assert!(matches!(
        local.h().federation_enqueue(
            lane.lane_id.clone(),
            NewOutbound {
                request_hash: "other".into(),
                ..op("op-0")
            }
        ),
        Err(StorageError::FederationRejected("op_id_conflict"))
    ));
}

// Given: two milestones and a ready notice for one lane, none presented yet
// When: they are accepted
// Then: only the newest milestone stays pending, and the question a lead must answer is held
//       as soon as its notice is accepted, until the lane ends
#[test]
fn a_milestone_replaces_an_unpresented_one_and_a_question_is_held_at_acceptance() {
    let local = Local::new();
    let lane = local.open("k1");
    let question = json!({"id": "q1", "group_id": "g1", "group_size": 1, "group_index": 0, "routing_revision": 2, "management_revision": 1, "heading": "h", "body": "b", "options": [], "blocking": true, "answer": null});
    let rows = vec![
        row(
            1,
            "n1",
            "remote-1",
            &lane.lane_id,
            "milestone",
            false,
            json!({}),
        ),
        row(
            2,
            "n2",
            "remote-1",
            &lane.lane_id,
            "milestone",
            false,
            json!({}),
        ),
        row(
            3,
            "n3",
            "remote-1",
            &lane.lane_id,
            "question",
            false,
            json!({"question": question}),
        ),
    ];
    local.accept(0, None, 3, rows.clone());
    assert_eq!(local.outbox(), ["milestone", "question"]);
    let (held, next) = local
        .h()
        .federated_pending_questions(LEAD.into(), None, 20, 16 * 1024, true)
        .unwrap();
    assert_eq!(next, None);
    assert_eq!(held.len(), 1);
    assert_eq!(held[0]["id"], "q1");
    assert_eq!(held[0]["lane_id"], lane.lane_id);
    let (found, members) = local
        .h()
        .federated_question_group(LEAD.into(), "g1".into())
        .unwrap()
        .unwrap();
    assert_eq!((found.lane_id, members.len()), (lane.lane_id.clone(), 1));
    let end = row(
        4,
        "n4",
        "remote-1",
        &lane.lane_id,
        "closed",
        true,
        json!({}),
    );
    local.accept(3, Some(anchor_of(&rows[2])), 4, vec![end]);
    assert!(
        local
            .h()
            .federated_pending_questions(LEAD.into(), None, 20, 16 * 1024, true)
            .unwrap()
            .0
            .is_empty()
    );
}

// Given: the cluster refuses an operation with its current values
// When: the answer is applied
// Then: the operation is rejected, the lane keeps the values it was given, and the lead is
//       told with them; a refused open leaves the lane failed and refuses what waited behind it
#[test]
fn a_refused_operation_carries_the_current_values_to_the_lead() {
    let local = Local::new();
    let lane = local.open("k1");
    let open = local
        .h()
        .federation_outbound(local.binding.clone(), format!("open-{}", lane.lane_id))
        .unwrap()
        .unwrap();
    local
        .h()
        .federation_apply_answer(
            open.id,
            OpAnswer {
                applied: true,
                code: String::new(),
                body_json: json!({"remote_lane_id": "remote-1"}).to_string(),
            },
            20,
        )
        .unwrap();
    let (close, _) = local
        .h()
        .federation_enqueue(
            lane.lane_id.clone(),
            NewOutbound {
                op_id: "close-1".into(),
                lane_id: lane.lane_id.clone(),
                kind: OpKind::Close,
                payload_json: "{}".into(),
                request_hash: "h".into(),
                at_ns: 6,
            },
        )
        .unwrap();
    let current = json!({"current": {"ended": false, "terminal_seq": null, "state": {"request_revision": 7}}});
    local
        .h()
        .federation_apply_answer(
            close.id,
            OpAnswer {
                applied: false,
                code: "stale_ready".into(),
                body_json: current.to_string(),
            },
            21,
        )
        .unwrap();
    let after = local
        .h()
        .federated_lane(lane.lane_id.clone())
        .unwrap()
        .unwrap();
    assert_eq!(after.current.unwrap()["request_revision"], 7);
    assert_eq!(local.outbox(), ["op_rejected"]);
    let failed = local.open("k2");
    let (queued, _) = local
        .h()
        .federation_enqueue(
            failed.lane_id.clone(),
            NewOutbound {
                op_id: "send-k2".into(),
                lane_id: failed.lane_id.clone(),
                kind: OpKind::Send,
                payload_json: "{}".into(),
                request_hash: "h".into(),
                at_ns: 6,
            },
        )
        .unwrap();
    let open = local
        .h()
        .federation_outbound(local.binding.clone(), format!("open-{}", failed.lane_id))
        .unwrap()
        .unwrap();
    local
        .h()
        .federation_apply_answer(
            open.id,
            OpAnswer {
                applied: false,
                code: "project_unknown".into(),
                body_json: "{}".into(),
            },
            22,
        )
        .unwrap();
    let failed = local.h().federated_lane(failed.lane_id).unwrap().unwrap();
    assert_eq!(failed.state, FedLaneState::OpenFailed);
    let queued = local
        .h()
        .federation_outbound(local.binding.clone(), queued.op_id)
        .unwrap()
        .unwrap();
    assert_eq!(queued.state, "rejected");
}

// Given: two leads whose lanes are on one binding, one of them with an operation that never left
// When: the binding stops
// Then: each lead is told once, the operation shows as not sent (not as waiting), and a lead
//       whose notice was already made is not told twice
#[test]
fn a_stop_reaches_every_lead_of_the_binding_and_unsent_work_is_not_sent() {
    let local = Local::new();
    let first = local.open("k1");
    local.open_for("lead-2", "k2");
    local
        .h()
        .federation_halt(
            local.binding.clone(),
            halt::INSTANCE_MISMATCH.into(),
            "restored".into(),
            30,
        )
        .unwrap();
    local
        .h()
        .federation_halt(
            local.binding.clone(),
            halt::INSTANCE_MISMATCH.into(),
            "restored".into(),
            31,
        )
        .unwrap();
    let kinds = local.outbox();
    assert_eq!(
        kinds.iter().filter(|k| *k == "binding_halted").count(),
        2,
        "once for each lead: {kinds:?}"
    );
    let execution = local.h().federated_execution(first).unwrap();
    assert_eq!(
        (
            execution.pending_ops,
            execution.not_sent_ops,
            execution.unknown_ops
        ),
        (0, 1, 0)
    );
}

// Given: a lane opened under one policy whose policy the cluster then changed
// When: the cluster's current values are read and the lead lists by the new policy
// Then: the lane is found under the new policy and no longer under the old one
#[test]
fn a_policy_changed_on_the_cluster_is_the_one_listed_and_filtered_on() {
    let local = Local::new();
    let lane = local.open("k1");
    local.accept(
        0,
        None,
        1,
        vec![row(
            1,
            "n1",
            "remote-1",
            &lane.lane_id,
            "ready",
            false,
            json!({}),
        )],
    );
    let list = |policy: storage::lanes::LanePolicy| {
        local
            .h()
            .lane_list(storage::lanes::LaneListRequest {
                lead_thread_id: LEAD.into(),
                policy: Some(policy),
                cursor: None,
                limit: 20,
                include_closed: false,
            })
            .unwrap()
            .items
            .len()
    };
    assert_eq!(list(storage::lanes::LanePolicy::Attached), 1);
    assert_eq!(list(storage::lanes::LanePolicy::Summary), 0);
    local
        .h()
        .federation_apply_states(
            local.binding.clone(),
            INSTANCE.into(),
            1,
            vec![StateView {
                remote_lane_id: "remote-1".into(),
                ended: false,
                state_json: json!({"policy": "summary", "management_revision": 2}).to_string(),
            }],
            vec![],
            40,
        )
        .unwrap();
    assert_eq!(list(storage::lanes::LanePolicy::Summary), 1);
    assert_eq!(list(storage::lanes::LanePolicy::Attached), 0);
}

// Given: a cluster lane whose status read marks its latest report as unreadable (#1899)
// When: the lead lists its lanes, and again after a status read without the mark
// Then: the listing shows the lane as unreadable with no report, then as readable
#[test]
fn a_cluster_lane_whose_latest_report_cannot_be_read_is_listed_as_unreadable() {
    let local = Local::new();
    let lane = local.open("k1");
    local.accept(
        0,
        None,
        1,
        vec![row(
            1,
            "n1",
            "remote-1",
            &lane.lane_id,
            "ready",
            false,
            json!({}),
        )],
    );
    let apply = |at_ns: i64, state: serde_json::Value| {
        local
            .h()
            .federation_apply_states(
                local.binding.clone(),
                INSTANCE.into(),
                1,
                vec![StateView {
                    remote_lane_id: "remote-1".into(),
                    ended: false,
                    state_json: state.to_string(),
                }],
                vec![],
                at_ns,
            )
            .unwrap();
    };
    let item = || {
        local
            .h()
            .lane_list(storage::lanes::LaneListRequest {
                lead_thread_id: LEAD.into(),
                policy: None,
                cursor: None,
                limit: 20,
                include_closed: false,
            })
            .unwrap()
            .items
            .remove(0)
    };
    apply(
        40,
        json!({
            "policy": "attached",
            "management_revision": 1,
            "latest_report": null,
            "latest_report_unreadable": true,
        }),
    );
    let broken = item();
    assert!(broken.latest_report_unreadable);
    assert!(broken.latest_report.is_none());

    apply(
        41,
        json!({"policy": "attached", "management_revision": 1, "latest_report": null}),
    );
    assert!(!item().latest_report_unreadable);
}

// Given: notices accepted for the lead
// When: the inbox of durable references is read
// Then: the federation notices are in it, in notification order, after a given reference
#[test]
fn accepted_notices_are_listed_in_the_inbox_of_references() {
    let local = Local::new();
    let lane = local.open("k1");
    local.accept(
        0,
        None,
        2,
        vec![
            row(
                1,
                "n1",
                "remote-1",
                &lane.lane_id,
                "ready",
                false,
                json!({}),
            ),
            row(
                2,
                "n2",
                "remote-1",
                &lane.lane_id,
                "failed",
                false,
                json!({}),
            ),
        ],
    );
    let all = local
        .h()
        .federation_inbox(LEAD.into(), String::new())
        .unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].1["source"], "federation");
    let rest = local
        .h()
        .federation_inbox(LEAD.into(), all[0].0.clone())
        .unwrap();
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].0, all[1].0);
}

// Given: a question larger than what is left of a page that already holds entries
// When: the questions are paged, first as a continuation, then as a page of its own
// Then: it is not added to the full page and the cursor stays where it was; alone, it is returned
#[test]
fn a_question_that_does_not_fit_the_page_waits_for_the_next_one() {
    let local = Local::new();
    let lane = local.open("k1");
    let big = "x".repeat(4000);
    let question = json!({"id": "q1", "group_id": "g1", "group_size": 1, "group_index": 0, "routing_revision": 2, "management_revision": 1, "heading": "h", "body": big, "options": [], "blocking": true, "answer": null});
    local.accept(
        0,
        None,
        1,
        vec![row(
            1,
            "n1",
            "remote-1",
            &lane.lane_id,
            "question",
            false,
            json!({"question": question}),
        )],
    );
    let (items, next) = local
        .h()
        .federated_pending_questions(LEAD.into(), None, 20, 1000, false)
        .unwrap();
    assert!(items.is_empty());
    assert_eq!(next.as_deref(), Some(""));
    let (items, next) = local
        .h()
        .federated_pending_questions(LEAD.into(), None, 20, 1000, true)
        .unwrap();
    assert_eq!((items.len(), next), (1, None));
}
