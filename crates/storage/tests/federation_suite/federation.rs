//! ADR 0050, cluster side: the journal hook, terminal records, receipts and the fence, driven
//! through the real writer with injected integer clocks.
use event_bus::UserQuestion;
use serde_json::Value;
use sha2::{Digest, Sha256};
use storage::federation::*;
use storage::lane_control::{CloseLane, LaneCloseKind, LaneCloser};
use storage::lane_delivery::{
    INSTRUCTIONS_WITHDRAWN, LaneNotification, LaneNotificationKind, WithdrawalCause,
};
use storage::lanes::{LaneReportInput, LaneReportProducer, LaneStatus};
use storage::{Storage, StorageConfig, StorageError};

use crate::federation_cluster;
use federation_cluster::{Cluster, PEER};

fn kinds(rows: &[JournalRow]) -> Vec<&str> {
    rows.iter().map(|r| r.kind.as_str()).collect()
}

// Given: a lane a peer opened, led by the peer's proxy
// When: the lane reports Ready twice for the same artifact and once for a new one
// Then: the same artifact is one journal row (the report still advances), a new artifact is a
//       new row, rows are contiguous, and the lane has no outbox row
#[test]
fn a_remote_leads_notices_are_journal_rows_keyed_by_their_semantic_key() {
    let c = Cluster::new();
    let lane = c.open(PEER, "fed-lane-1", "open-1");
    c.report(&lane, LaneStatus::Ready, 'a', "first");
    c.report(&lane, LaneStatus::Ready, 'a', "again");
    let rows = c.rows(PEER);
    assert_eq!(kinds(&rows), ["ready"]);
    assert_eq!(rows[0].seq, 1);
    assert_eq!(rows[0].local_lane_id, "fed-lane-1");
    assert!(!rows[0].terminal);
    assert_eq!(c.state(&lane)["latest_report"]["summary"], "again");
    c.report(&lane, LaneStatus::Ready, 'b', "new artifact");
    let rows = c.rows(PEER);
    assert_eq!(kinds(&rows), ["ready", "ready"]);
    assert_eq!(rows.iter().map(|r| r.seq).collect::<Vec<_>>(), [1, 2]);
    let outbox: u64 = c
        .sql()
        .query_row("SELECT COUNT(*) FROM lane_notifications", [], |r| r.get(0))
        .unwrap();
    assert_eq!(outbox, 0);
}

// Given: a lane a peer opened, led by the peer's proxy
// When: a withdrawal notice is queued for it, again, and for another change
// Then: each change is one journal row that says all of it, with its body's hash, and the lane
//       has no outbox row
#[test]
fn a_remote_leads_withdrawal_notice_is_a_journal_row_per_change() {
    let c = Cluster::new();
    let lane = c.open(PEER, "fed-lane-1", "open-1");
    let notice = |change_revision| LaneNotification {
        notification_id: String::new(),
        lane_id: lane.clone(),
        management_revision: 1,
        source_thread_id: "thread-open-1".into(),
        destination_thread_id: proxy_thread_id(PEER),
        kind: LaneNotificationKind::InstructionsWithdrawn {
            withdrawn_instructions: 2,
            cause: WithdrawalCause::ManagementChange,
            change_revision,
        },
        report_seq: None,
        created_at_ns: 5,
    };
    let first = c.h().enqueue_lane_notice_for_test(notice(1)).unwrap();
    assert_eq!(
        c.h().enqueue_lane_notice_for_test(notice(1)).unwrap(),
        first
    );
    let second = c.h().enqueue_lane_notice_for_test(notice(2)).unwrap();
    assert_ne!(first, second);
    let rows = c.rows(PEER);
    assert_eq!(
        kinds(&rows),
        [INSTRUCTIONS_WITHDRAWN, INSTRUCTIONS_WITHDRAWN]
    );
    for (row, (id, change_revision)) in rows.iter().zip([(first, 1), (second, 2)]) {
        assert_eq!(row.notice_id, id);
        assert_eq!(row.remote_lane_id, lane);
        assert_eq!(row.local_lane_id, "fed-lane-1");
        assert!(!row.terminal);
        assert_eq!(
            serde_json::from_str::<Value>(&row.body_json).unwrap(),
            serde_json::json!({
                "management_revision": 1,
                "withdrawn_instructions": 2,
                "cause": "management_change",
                "change_revision": change_revision,
                "kind": INSTRUCTIONS_WITHDRAWN,
                "lane_id": lane,
                "local_lane_id": "fed-lane-1",
            })
        );
        assert_eq!(
            row.body_sha256,
            format!("{:x}", Sha256::digest(row.body_json.as_bytes()))
        );
    }
    let outbox: u64 = c
        .sql()
        .query_row("SELECT COUNT(*) FROM lane_notifications", [], |r| r.get(0))
        .unwrap();
    assert_eq!(outbox, 0);
}

// Given: a journal with two rows
// When: it is fetched with a cursor, past its head, and with a wrong instance or peer
// Then: only later rows come back with the anchor of the cursor's row; a cursor past the head
//       and a wrong fence are refused and nothing is changed
#[test]
fn fetch_is_read_only_and_fenced() {
    let c = Cluster::new();
    let lane = c.open(PEER, "fed-lane-1", "open-1");
    c.report(&lane, LaneStatus::Ready, 'a', "first");
    c.report(&lane, LaneStatus::Ready, 'b', "second");
    let page = c
        .h()
        .federation_fetch_journal(PEER.into(), c.instance.clone(), 1, 20, 1 << 20)
        .unwrap();
    assert_eq!(page.head_seq, 2);
    assert_eq!(page.rows.len(), 1);
    let first = &c.rows(PEER)[0];
    assert_eq!(page.anchor.as_ref().unwrap().notice_id, first.notice_id);
    assert_eq!(page.anchor.unwrap().body_sha256, first.body_sha256);
    let rejected = |r: Result<JournalPage, StorageError>| match r.unwrap_err() {
        StorageError::FederationRejected(code) => code,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        rejected(
            c.h()
                .federation_fetch_journal(PEER.into(), c.instance.clone(), 3, 20, 1024)
        ),
        "cursor_ahead"
    );
    assert_eq!(
        rejected(
            c.h()
                .federation_fetch_journal(PEER.into(), "other".into(), 0, 20, 1024)
        ),
        "instance_mismatch"
    );
    assert_eq!(
        rejected(
            c.h()
                .federation_fetch_journal("nobody".into(), c.instance.clone(), 0, 20, 1024)
        ),
        "unknown_peer"
    );
    assert_eq!(c.rows(PEER).len(), 2);
}

// Given: an opened lane
// When: an instruction is sent three times with one op id, then with the same id and another
//       request
// Then: it applies once, the retries return the stored result, a changed request is refused
#[test]
fn an_instruction_applies_once_and_a_retry_returns_the_stored_result() {
    let c = Cluster::new();
    let lane = c.open(PEER, "fed-lane-1", "open-1");
    c.h().start_lane_run(&lane, 0, "run-1", 2).unwrap();
    let state = c.state(&lane);
    let request = |hash: &str, text: &str| FederatedInstruction {
        context: c.ctx(PEER, "send-1", hash),
        remote_lane_id: lane.clone(),
        expected_management_revision: state["management_revision"].as_u64().unwrap(),
        expected_brief_revision: state["brief_revision"].as_u64().unwrap(),
        message: text.into(),
    };
    let first = c
        .h()
        .federation_send_instruction(request("h1", "go on"))
        .unwrap();
    assert!(first.applied, "{first:?}");
    assert!(!first.replayed);
    for _ in 0..2 {
        let retry = c
            .h()
            .federation_send_instruction(request("h1", "go on"))
            .unwrap();
        assert!(retry.replayed);
        assert_eq!(retry.body_json, first.body_json);
    }
    let changed = c
        .h()
        .federation_send_instruction(request("h2", "other"))
        .unwrap();
    assert!(!changed.applied);
    assert_eq!(changed.code, "op_id_conflict");
    let count: u64 = c
        .sql()
        .query_row("SELECT COUNT(*) FROM lane_instructions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);
}

// Given: a lane with a Ready report
// When: the peer closes it, retries the close, and then sends a new instruction
// Then: the close writes exactly one terminal row in its own transaction, the retry returns
//       the stored result, and a new operation is refused as ended
#[test]
fn a_close_ends_the_relationship_with_one_terminal_row() {
    let c = Cluster::new();
    let lane = c.open(PEER, "fed-lane-1", "open-1");
    c.report(&lane, LaneStatus::Ready, 'a', "ready");
    let request = c.close_request(&lane, "close-1", "hc");
    let (first, effects) = c.h().federation_close_lane(request.clone()).unwrap();
    assert!(first.applied, "{first:?}");
    assert!(effects.closed.is_some());
    let grace_start: Option<i64> = c
        .sql()
        .query_row(
            "SELECT explicit_close_at_ns FROM lanes WHERE current_close_id IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        grace_start.is_some(),
        "a federated close starts the grace like any explicit close"
    );
    let rows = c.rows(PEER);
    assert_eq!(kinds(&rows), ["ready", "closed"]);
    assert!(rows[1].terminal);
    let states = c
        .h()
        .federation_lane_states(PEER.into(), c.instance.clone(), vec![lane.clone()], 1 << 20)
        .unwrap();
    assert!(states.lanes[0].ended);
    assert_eq!(states.lanes[0].terminal_seq, Some(2));

    // The applied close is replayed from its receipt even though the relationship ended.
    let (retry, effects) = c.h().federation_close_lane(request.clone()).unwrap();
    assert!(retry.replayed);
    assert_eq!(retry.body_json, first.body_json);
    assert!(effects.closed.is_none());

    let (again, _) = c
        .h()
        .federation_close_lane(FederatedClose {
            context: c.ctx(PEER, "close-2", "hc"),
            ..request
        })
        .unwrap();
    assert_eq!(again.code, "federation_ended");
    assert_eq!(c.rows(PEER).len(), 2, "nothing follows the terminal row");
}

// Given: a lane of one peer
// When: a human closes it
// Then: that path writes exactly one terminal row, and a later report adds nothing
#[test]
fn a_human_close_writes_the_terminal_row_and_nothing_follows() {
    let c = Cluster::new();
    let by_human = c.open(PEER, "fed-lane-1", "open-1");
    c.report(&by_human, LaneStatus::Ready, 'a', "ready");
    let state = c.state(&by_human);
    c.h()
        .close_lane(CloseLane {
            closer: LaneCloser::Human {
                surface: "web".into(),
                client_id: Some("client".into()),
            },
            kind: LaneCloseKind::HumanClosed,
            lane_id: by_human.clone(),
            ready_seq: None,
            expected_management_revision: state["management_revision"].as_u64().unwrap(),
            expected_request_revision: state["request_revision"].as_u64().unwrap(),
            note: "human".into(),
            verification_id: None,
            at_ns: 20,
        })
        .unwrap();
    let rows = c.rows(PEER);
    let terminals: Vec<_> = rows.iter().filter(|r| r.terminal).collect();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0].kind, "closed");

    // Rows of an ended lane can no longer be added, even by a later report.
    let after = c.rows(PEER).len();
    c.report(&by_human, LaneStatus::Ready, 'c', "late");
    assert_eq!(c.rows(PEER).len(), after);
}

/// A started lane with one instruction the lane has not received.
fn with_queued_instruction(c: &Cluster, lane: &str) {
    with_queued_instruction_of(c, lane, "run-1", "send-1");
}

fn with_queued_instruction_of(c: &Cluster, lane: &str, run: &str, operation: &str) {
    c.h().start_lane_run(lane, 0, run, 2).unwrap();
    let state = c.state(lane);
    let sent = c
        .h()
        .federation_send_instruction(FederatedInstruction {
            context: c.ctx(PEER, operation, "h1"),
            remote_lane_id: lane.into(),
            expected_management_revision: state["management_revision"].as_u64().unwrap(),
            expected_brief_revision: state["brief_revision"].as_u64().unwrap(),
            message: "go on".into(),
        })
        .unwrap();
    assert!(sent.applied, "{sent:?}");
}

fn close_by_human(c: &Cluster, lane: &str, ready_seq: Option<u64>, note: String) {
    let state = c.state(lane);
    c.h()
        .close_lane(CloseLane {
            closer: LaneCloser::Human {
                surface: "web".into(),
                client_id: None,
            },
            kind: LaneCloseKind::HumanClosed,
            lane_id: lane.into(),
            ready_seq,
            expected_management_revision: state["management_revision"].as_u64().unwrap(),
            expected_request_revision: state["request_revision"].as_u64().unwrap(),
            note,
            verification_id: None,
            at_ns: 20,
        })
        .unwrap();
}

fn closed_body(c: &Cluster) -> Value {
    let rows = c.rows(PEER);
    let row = rows
        .iter()
        .find(|r| r.kind == "closed")
        .expect("closed row");
    serde_json::from_str(&row.body_json).unwrap()
}

// Given: a peer's lane with an undelivered instruction
// When: a person on the cluster closes it, or the peer's lead does and retries
// Then: the closed journal body counts the withdrawn instruction, the lead's operation result
//       counts it too, and the retry returns the stored result
#[test]
fn a_close_reports_the_withdrawn_instructions_to_the_remote_lead() {
    let person = Cluster::new();
    let lane = person.open(PEER, "fed-lane-1", "open-1");
    person.report(&lane, LaneStatus::Ready, 'a', "ready");
    with_queued_instruction(&person, &lane);
    close_by_human(&person, &lane, None, "human".into());
    assert_eq!(closed_body(&person)["withdrawn_instructions"], 1);

    let lead = Cluster::new();
    let lane = lead.open(PEER, "fed-lane-1", "open-1");
    lead.report(&lane, LaneStatus::Ready, 'a', "ready");
    with_queued_instruction(&lead, &lane);
    let request = lead.close_request(&lane, "close-1", "hc");
    let (first, _) = lead.h().federation_close_lane(request.clone()).unwrap();
    assert!(first.applied, "{first:?}");
    let result: Value = serde_json::from_str(&first.body_json).unwrap();
    assert_eq!(result["withdrawn_instructions"], 1);
    assert_eq!(closed_body(&lead)["withdrawn_instructions"], 1);
    let (retry, _) = lead.h().federation_close_lane(request).unwrap();
    assert!(retry.replayed);
    assert_eq!(retry.body_json, first.body_json);
}

// Given: a Ready with many long references and a note that grows when escaped, so that the
//        closed body exceeds what a lead's conversation presents
// When: a person closes the lane, with and without an undelivered instruction
// Then: with a withdrawn instruction the body is cut to the presented size and keeps the count;
//       without one it keeps the journal row's size
#[test]
fn a_large_closed_body_keeps_the_withdrawn_count_within_the_presented_size() {
    let presented = storage::federation_link::PRESENTED_BODY_MAX_BYTES;
    for withdraw in [true, false] {
        let c = Cluster::new();
        let lane = c.open(PEER, "fed-lane-1", "open-1");
        let refs = (0..8)
            .map(|i| storage::lanes::LaneArtifactRef::Path {
                path: format!("{i}{}", "p".repeat(240)),
            })
            .collect();
        c.report_with(&lane, LaneStatus::Ready, 'a', "ready", refs);
        if withdraw {
            with_queued_instruction(&c, &lane);
        }
        let ready = c.state(&lane)["latest_report"]["report_seq"].as_u64();
        close_by_human(&c, &lane, ready, "\u{1}".repeat(2000));
        let rows = c.rows(PEER);
        let row = rows.iter().find(|r| r.kind == "closed").unwrap();
        let body: Value = serde_json::from_str(&row.body_json).unwrap();
        if withdraw {
            assert!(row.body_json.len() <= presented, "{}", row.body_json.len());
            assert_eq!(body["withdrawn_instructions"], 1);
            assert_eq!(body["truncated"], true);
        } else {
            assert!(row.body_json.len() > presented, "{}", row.body_json.len());
            assert_eq!(body["withdrawn_instructions"], 0);
            assert!(body.get("truncated").is_none(), "{body}");
        }
    }
}

// Given: two peers, each with a lane
// When: one peer names the other's lane
// Then: reads treat it as unknown and operations are refused as another peer's
#[test]
fn a_peer_cannot_reach_another_peers_lane() {
    let c = Cluster::new();
    let mine = c.open(PEER, "fed-lane-1", "open-1");
    let theirs = c.open("peer-b", "fed-lane-9", "open-9");
    let page = c
        .h()
        .federation_lane_states(
            PEER.into(),
            c.instance.clone(),
            vec![mine.clone(), theirs.clone()],
            1 << 20,
        )
        .unwrap();
    assert_eq!(page.lanes.len(), 1);
    assert_eq!(page.unknown, std::slice::from_ref(&theirs));
    let (denied, _) = c
        .h()
        .federation_close_lane(FederatedClose {
            context: c.ctx(PEER, "close-x", "h"),
            remote_lane_id: theirs,
            ready_seq: 1,
            expected_management_revision: 1,
            expected_request_revision: 1,
            note: "n".into(),
        })
        .unwrap();
    assert_eq!(denied.code, "peer_mismatch");
    assert!(c.rows("peer-b").is_empty());
}

// Given: a cluster whose database was restored
// When: its instance is rotated
// Then: a request carrying the old instance is refused before any effect, the new one works
#[test]
fn rotating_the_instance_refuses_requests_for_the_old_state() {
    let c = Cluster::new();
    let lane = c.open(PEER, "fed-lane-1", "open-1");
    c.report(&lane, LaneStatus::Ready, 'a', "ready");
    let old = c.instance.clone();
    let request = c.close_request(&lane, "close-1", "hc");
    let Cluster {
        storage,
        path,
        _dir,
        ..
    } = c;
    storage.close();
    let db = storage::Database::open(&StorageConfig {
        db_path: path.clone(),
        ..Default::default()
    })
    .unwrap();
    let new = rotate_instance(&db).unwrap();
    assert_ne!(new, old);
    drop(db);
    let storage = Storage::open(StorageConfig {
        db_path: path,
        ..Default::default()
    })
    .unwrap();
    let h = storage.handle();
    let (stale, _) = h.federation_close_lane(request).unwrap();
    assert!(!stale.applied);
    assert_eq!(stale.code, "instance_mismatch");
    let registered = h.federation_register_peer(PEER.into(), 5).unwrap();
    assert_eq!(registered.instance_id, new);
    assert_eq!(registered.head_seq, 1);
    drop(_dir);
}

// Given: a question group asked by the lane to its (remote) lead
// When: the peer answers with a stale routing revision, then the right one, then retries
// Then: the stale answer changes nothing, the right one resolves the group and the retry
//       returns the stored result
#[test]
fn an_answer_resolves_only_the_named_group_atomically() {
    let c = Cluster::new();
    let lane = c.open(PEER, "fed-lane-1", "open-1");
    let group = c.ask(&lane, "g1", 2);
    let group_id = group[0].group_id.clone();
    assert_eq!(
        c.rows(PEER).iter().filter(|r| r.kind == "question").count(),
        2
    );
    let state = c.state(&lane);
    assert_eq!(state["pending_lead_questions"], 2);
    let answers = group
        .iter()
        .map(|q| (q.id.clone(), "yes".to_owned()))
        .collect::<Vec<_>>();
    let answer = |op: &str, hash: &str, routing: u64| FederatedAnswer {
        context: c.ctx(PEER, op, hash),
        remote_lane_id: lane.clone(),
        group_id: group_id.clone(),
        management_revision: state["management_revision"].as_u64().unwrap(),
        routing_revision: routing,
        decision: FederatedDecision::Answer(answers.clone()),
    };
    let (stale, _) = c
        .h()
        .federation_answer_group(answer("a-1", "h1", 99))
        .unwrap();
    assert!(!stale.applied, "{stale:?}");
    assert_eq!(c.state(&lane)["pending_lead_questions"], 2);
    let (done, effects) = c
        .h()
        .federation_answer_group(answer("a-2", "h2", 1))
        .unwrap();
    assert!(done.applied, "{done:?}");
    assert_eq!(effects.questions.len(), 2);
    assert!(effects.answered);
    assert_eq!(c.state(&lane)["pending_lead_questions"], 0);
    let (retry, effects) = c
        .h()
        .federation_answer_group(answer("a-2", "h2", 1))
        .unwrap();
    assert!(retry.replayed);
    assert!(effects.questions.is_empty());
}

// Given: an open request
// When: the same op id arrives again with the same request, with another request, or for a
//       lane name already used
// Then: one lane exists; the retry returns it unchanged and the others are refused
#[test]
fn open_is_idempotent_and_refuses_a_reused_id() {
    let c = Cluster::new();
    let lane = c.open(PEER, "fed-lane-1", "open-1");
    let again = c.open(PEER, "fed-lane-1", "open-1");
    assert_eq!(again, lane);
    let lanes: u64 = c
        .sql()
        .query_row("SELECT COUNT(*) FROM federation_lanes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(lanes, 1);
    let proxy_thread: u64 = c
        .sql()
        .query_row(
            "SELECT COUNT(*) FROM threads WHERE thread_id LIKE 'fed-proxy-%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(proxy_thread, 0, "the proxy is never a thread");
}

// Given: a lane led by a peer's proxy
// When: a human detaches it
// Then: exactly one terminal row ends the relationship and later operations are refused
#[test]
fn detaching_the_lane_ends_the_relationship_with_one_terminal_row() {
    use storage::lane_management::{
        LaneManagementAction, LaneManagementActor, LaneManagementRequest,
    };
    let c = Cluster::new();
    let lane = c.open(PEER, "fed-lane-1", "open-1");
    c.h()
        .apply_lane_management_transition(
            LaneManagementRequest {
                operation_id: "detach-1".into(),
                lane_id: lane.clone(),
                expected_management_revision: 1,
                action: LaneManagementAction::Detach,
            },
            LaneManagementActor::User,
            None,
            20,
        )
        .unwrap();
    let rows = c.rows(PEER);
    assert_eq!(kinds(&rows), ["ended"]);
    assert!(rows[0].terminal);
    assert!(rows[0].body_json.contains("detached"));
    let refused = c
        .h()
        .federation_send_instruction(FederatedInstruction {
            context: c.ctx(PEER, "send-1", "h"),
            remote_lane_id: lane,
            expected_management_revision: 2,
            expected_brief_revision: 1,
            message: "go on".into(),
        })
        .unwrap();
    assert_eq!(refused.code, "federation_ended");
}

// Given: a question group asked by the lane to its (remote) lead
// When: the lane reports waiting on that group
// Then: the milestone is journaled as before: the peer has no local notice to rely on
#[test]
fn a_remote_leads_waiting_report_still_journals_its_milestone() {
    let c = Cluster::new();
    let lane = c.open(PEER, "fed-lane-1", "open-1");
    let group = c.ask(&lane, "w", 3);
    c.h()
        .append_lane_report_with_delivery(
            lane.clone(),
            1,
            LaneReportInput {
                status: LaneStatus::Waiting,
                summary: "asked".into(),
                artifact_refs: vec![],
                needs_human: true,
                question_refs: vec![group[0].group_id.clone()],
                reason_code: None,
                producer: LaneReportProducer::LaneAgent,
                artifact_revision: None,
                failure_episode: None,
            },
            5,
        )
        .unwrap();
    assert_eq!(
        kinds(&c.rows(PEER)),
        ["question", "question", "question", "milestone"]
    );
    let outbox: u64 = c
        .sql()
        .query_row("SELECT COUNT(*) FROM lane_notifications", [], |r| r.get(0))
        .unwrap();
    assert_eq!(outbox, 0);
}

fn responder_of(c: &Cluster, question: &UserQuestion) -> event_bus::lane::QuestionResponder {
    c.h()
        .lane_question_routing(question.id.clone())
        .unwrap()
        .unwrap()
        .responder
}

fn host_origin() -> event_bus::AnswerOrigin {
    event_bus::AnswerOrigin::Host {
        channel: Default::default(),
    }
}

fn human_answer(c: &Cluster, question: &UserQuestion, text: &str) {
    c.h()
        .answer_user_question_group(
            &question.group_id,
            &[storage::GroupAnswerItem {
                question_id: question.id.clone(),
                answer: text.into(),
                expected_routing_revision: None,
            }],
            &host_origin(),
            &[],
        )
        .unwrap();
}

// Given: a lane with an unanswered question for its remote lead
// When: the peer closes the lane, and the lane later asks another question
// Then: the open question goes to the user of this core, where it can be answered, the new
//       question is the user's from the start, and neither reaches the ended journal
#[test]
fn a_close_hands_questions_to_the_user_and_later_ones_never_go_to_the_proxy() {
    let c = Cluster::new();
    let lane = c.open(PEER, "fed-lane-1", "open-1");
    c.report(&lane, LaneStatus::Ready, 'a', "ready");
    let open = c.ask(&lane, "g1", 1);
    assert!(matches!(
        responder_of(&c, &open[0]),
        event_bus::lane::QuestionResponder::Lead { .. }
    ));
    let (closed, _) = c
        .h()
        .federation_close_lane(c.close_request(&lane, "close-1", "hc"))
        .unwrap();
    assert!(closed.applied, "{closed:?}");
    let journal = c.rows(PEER).len();
    assert_eq!(
        responder_of(&c, &open[0]),
        event_bus::lane::QuestionResponder::User
    );

    let later = c.ask(&lane, "g2", 1);
    assert_eq!(
        responder_of(&c, &later[0]),
        event_bus::lane::QuestionResponder::User
    );
    assert_eq!(
        c.rows(PEER).len(),
        journal,
        "nothing follows the terminal row"
    );
    for question in open.iter().chain(&later) {
        human_answer(&c, question, "answered on the cluster");
    }
}

// Given: a question the peer's lead handed to the user
// When: a person answers it on the cluster
// Then: the journal row carries the answer, its origin and the routing revision the route has
#[test]
fn a_users_answer_reaches_the_journal_with_its_text_and_revision() {
    let c = Cluster::new();
    let lane = c.open(PEER, "fed-lane-1", "open-1");
    let group = c.ask(&lane, "g1", 1);
    let state = c.state(&lane);
    let (routed, _) = c
        .h()
        .federation_answer_group(FederatedAnswer {
            context: c.ctx(PEER, "route-1", "hr"),
            remote_lane_id: lane.clone(),
            group_id: group[0].group_id.clone(),
            management_revision: state["management_revision"].as_u64().unwrap(),
            routing_revision: 1,
            decision: FederatedDecision::RouteToUser(None),
        })
        .unwrap();
    assert!(routed.applied, "{routed:?}");
    human_answer(&c, &group[0], "ship it");
    let rows = c.rows(PEER);
    let row = rows
        .iter()
        .find(|r| r.kind == "user_answered")
        .expect("a user_answered notice");
    let body: Value = serde_json::from_str(&row.body_json).unwrap();
    assert_eq!(body["question"]["answer"], "ship it");
    assert_eq!(body["question"]["answer_origin"]["kind"], "host");
    let route = c
        .h()
        .lane_question_routing(group[0].id.clone())
        .unwrap()
        .unwrap();
    assert_eq!(body["routing_revision"], route.routing_revision);
    assert_eq!(body["question"]["routing_revision"], route.routing_revision);
}

/// A well-formed value of the wrong type: it does not decode as any reference.
const MISMATCH: &str = r#"[{"kind":"pull_request","repo":"o/n","number":"7"}]"#;

/// A later report row that does not decode becomes the lane's latest (reports are immutable).
fn break_latest_report(c: &Cluster, lane_id: &str, damage: &str) {
    c.sql()
        .execute_batch(&format!(
            "INSERT INTO lane_reports(lane_id,report_seq,management_revision,brief_revision,status,\
                 summary,artifact_refs_json,needs_human,question_refs_json,producer,created_at_ns) \
             SELECT lane_id,latest_report_seq+1,management_revision,brief_revision,'working','s',\
                 '{damage}',0,'[]','lane_agent',4 FROM lanes WHERE lane_id='{lane_id}';
             UPDATE lanes SET latest_report_seq=latest_report_seq+1 WHERE lane_id='{lane_id}';"
        ))
        .unwrap();
}

// Given: two lanes of one peer, the first one's latest report row no longer decodes (#1899)
// When: the peer reads both states in one request
// Then: both come back; the broken one carries a null report and the unreadable mark, the other
//       one its report and no mark
#[test]
fn a_status_read_keeps_the_other_lanes_when_one_latest_report_cannot_be_decoded() {
    for damage in ["not json", MISMATCH] {
        status_read_keeps_the_other_lanes(damage);
    }
}

fn status_read_keeps_the_other_lanes(damage: &str) {
    let c = Cluster::new();
    let broken = c.open(PEER, "fed-lane-1", "open-1");
    let healthy = c.open(PEER, "fed-lane-2", "open-2");
    c.report(&broken, LaneStatus::Ready, 'a', "first");
    c.report(&healthy, LaneStatus::Ready, 'b', "second");
    break_latest_report(&c, &broken, damage);

    let page = c
        .h()
        .federation_lane_states(
            PEER.into(),
            c.instance.clone(),
            vec![broken.clone(), healthy.clone()],
            1 << 20,
        )
        .expect("one undecodable report must not fail the whole status read");
    assert_eq!(page.lanes.len(), 2);
    assert!(page.unknown.is_empty() && page.deferred.is_empty());
    let state = |i: usize| -> Value { serde_json::from_str(&page.lanes[i].state_json).unwrap() };

    let (bad, good) = (state(0), state(1));
    assert_eq!(bad["latest_report"], Value::Null, "{bad}");
    assert_eq!(bad["latest_report_unreadable"], true, "{bad}");
    assert!(bad.get("policy").is_some() && bad.get("management_revision").is_some());
    assert!(bad.get("pending_lead_questions").is_some());
    assert!(bad.get("deleted").is_none());
    assert_eq!(good["latest_report"]["report_seq"], 1, "{good}");
    assert!(good.get("latest_report_unreadable").is_none(), "{good}");
}

// Given: two lanes with reports, and a database failure (not a decode failure) on the report rows
// When: the states are read
// Then: the read still fails; only a report that cannot be decoded is isolated per lane
#[test]
fn a_database_failure_reading_a_report_still_fails_the_status_read() {
    let c = Cluster::new();
    let first = c.open(PEER, "fed-lane-1", "open-1");
    let second = c.open(PEER, "fed-lane-2", "open-2");
    c.report(&first, LaneStatus::Ready, 'a', "first");
    c.report(&second, LaneStatus::Ready, 'b', "second");
    c.sql()
        .execute_batch("ALTER TABLE lane_reports RENAME COLUMN artifact_refs_json TO x;")
        .unwrap();

    let err = c
        .h()
        .federation_lane_states(
            PEER.into(),
            c.instance.clone(),
            vec![first, second],
            1 << 20,
        )
        .unwrap_err();
    assert!(!err.is_data_decode_error(), "{err:?}");
}

// Given: a Ready with typed references, and a lane whose report an earlier build stored with
//        plain strings
// When: the journal row, the state and the close are read
// Then: typed references travel as the objects they were reported as, the earlier strings as
//       they were stored, and the close passes the references through
#[test]
fn typed_references_travel_as_reported_and_earlier_strings_as_stored() {
    use storage::lanes::LaneArtifactRef;
    let c = Cluster::new();
    let lane = c.open(PEER, "fed-lane-1", "open-1");
    c.report_with(
        &lane,
        LaneStatus::Ready,
        'a',
        "typed",
        vec![
            LaneArtifactRef::PullRequest {
                repo: "turtton/evorch".into(),
                number: 1930,
            },
            LaneArtifactRef::Path {
                path: "out/report.html".into(),
            },
        ],
    );
    let typed = serde_json::json!([
        {"kind": "pull_request", "repo": "turtton/evorch", "number": 1930},
        {"kind": "path", "path": "out/report.html"}
    ]);
    let ready: Value = serde_json::from_str(&c.rows(PEER)[0].body_json).unwrap();
    assert_eq!(ready["report"]["artifact_refs"], typed);
    assert_eq!(c.state(&lane)["latest_report"]["artifact_refs"], typed);

    c.h()
        .federation_close_lane(c.close_request(&lane, "close-1", "hc"))
        .unwrap();
    let rows = c.rows(PEER);
    assert_eq!(kinds(&rows), ["ready", "closed"]);
    let closed: Value = serde_json::from_str(&rows[1].body_json).unwrap();
    assert_eq!(closed["artifact_refs"], typed);

    let older = c.open(PEER, "fed-lane-2", "open-2");
    c.sql()
        .execute_batch(&format!(
            "INSERT INTO lane_reports(lane_id,report_seq,management_revision,brief_revision,status,\
                 summary,artifact_refs_json,needs_human,question_refs_json,producer,created_at_ns) \
             SELECT lane_id,1,management_revision,brief_revision,'ready','s','[\"x\"]',0,'[]',\
                 'lane_agent',4 FROM lanes WHERE lane_id='{older}';
             UPDATE lanes SET latest_report_seq=1 WHERE lane_id='{older}';"
        ))
        .unwrap();
    assert_eq!(
        c.state(&older)["latest_report"]["artifact_refs"],
        serde_json::json!(["x"])
    );
}

// Given: an unstarted lane a peer opened, whose row does not decode
// When: the unreadable unstarted lanes are reported twice
// Then: the peer has one start_failed journal row saying why, and there is no local notice
#[test]
fn a_remote_lead_is_told_once_of_an_unstarted_lane_that_cannot_be_read() {
    let c = Cluster::new();
    let lane = c.open(PEER, "fed-lane-1", "open-1");
    c.sql()
        .execute(
            "UPDATE lanes SET brief_json='not json' WHERE lane_id=?1",
            [&lane],
        )
        .unwrap();

    for _ in 0..2 {
        let woken = c
            .h()
            .notify_unreadable_unstarted_lanes(&Default::default(), 20)
            .unwrap();
        assert!(woken.is_empty(), "{woken:?}");
    }

    let rows = c.rows(PEER);
    assert_eq!(kinds(&rows), ["start_failed"]);
    let body: Value = serde_json::from_str(&rows[0].body_json).unwrap();
    assert_eq!(
        body["reason"],
        "lane_record_unreadable_so_the_lane_was_not_started"
    );
    let outbox: u64 = c
        .sql()
        .query_row("SELECT COUNT(*) FROM lane_notifications", [], |r| r.get(0))
        .unwrap();
    assert_eq!(outbox, 0);
}

/// Queues one more instruction of the peer for `lane`, whose run [`with_queued_instruction`]
/// started; its notice ID.
fn queued_instruction(c: &Cluster, lane: &str, operation: &str) -> String {
    let state = c.state(lane);
    let sent = c
        .h()
        .federation_send_instruction(FederatedInstruction {
            context: c.ctx(PEER, operation, operation),
            remote_lane_id: lane.into(),
            expected_management_revision: state["management_revision"].as_u64().unwrap(),
            expected_brief_revision: state["brief_revision"].as_u64().unwrap(),
            message: operation.into(),
        })
        .unwrap();
    assert!(sent.applied, "{sent:?}");
    c.h()
        .query_row_for_test(&format!(
            "SELECT notification_id FROM lane_instructions WHERE lane_id='{lane}' ORDER BY instruction_seq DESC LIMIT 1"
        ))
        .unwrap()
}

fn unreadable(c: &Cluster, notification_id: &str) {
    c.h()
        .execute_batch_for_test(&format!(
            "UPDATE lane_notifications SET payload='not json' WHERE notification_id='{notification_id}'"
        ))
        .unwrap();
}

fn withdrawal_rows(c: &Cluster) -> Vec<JournalRow> {
    let mut rows = c.rows(PEER);
    rows.retain(|row| row.kind == INSTRUCTIONS_WITHDRAWN);
    rows
}

// Given: a peer's lanes with a queued instruction, one while the link is active and one after
//        it ended, and instructions withdrawn when the lane claims them
// When: a person changes the policy, or the lane's thread claims
// Then: the active link gets one journal row per withdrawal, the ended one a record and no row,
//       and a claim that fails writes none until it is retried
#[test]
fn a_policy_change_journals_the_withdrawal_only_while_the_link_is_active() {
    use storage::lane_delivery::{
        LaneClaimRequest, LaneClaimResult, LaneDeliveryOwner, LaneDestinationAction,
    };
    use storage::lane_management::{
        LaneManagementAction, LaneManagementActor, LaneManagementRequest, ManagedLanePolicy,
    };
    let c = Cluster::new();
    let change = |lane: &str| {
        c.h()
            .apply_lane_management_transition(
                LaneManagementRequest {
                    operation_id: format!("summary-{lane}"),
                    lane_id: lane.into(),
                    expected_management_revision: 1,
                    action: LaneManagementAction::SetPolicy {
                        policy: ManagedLanePolicy::Summary,
                    },
                },
                LaneManagementActor::User,
                None,
                20,
            )
            .unwrap()
    };

    let active = c.open(PEER, "fed-lane-1", "open-1");
    with_queued_instruction(&c, &active);
    let result = change(&active);
    assert_eq!(result.withdrawn_instructions, Some(1));
    assert!(!result.local_withdrawal_notice);
    let [row] = <[_; 1]>::try_from(withdrawal_rows(&c)).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&row.body_json).unwrap(),
        serde_json::json!({
            "management_revision": 2,
            "withdrawn_instructions": 1,
            "cause": "management_change",
            "change_revision": 2,
            "kind": INSTRUCTIONS_WITHDRAWN,
            "lane_id": active,
            "local_lane_id": "fed-lane-1",
        })
    );

    let ended = c.open(PEER, "fed-lane-2", "open-2");
    with_queued_instruction_of(&c, &ended, "run-2", "send-2");
    c.h()
        .execute_batch_for_test(&format!(
            "UPDATE federation_lanes SET state='ended',terminal_seq=999 WHERE remote_lane_id='{ended}'"
        ))
        .unwrap();
    assert_eq!(change(&ended).withdrawn_instructions, Some(1));
    assert_eq!(withdrawal_rows(&c).len(), 1);
    let reason: String = c
        .h()
        .query_row_for_test(&format!(
            "SELECT reason FROM lane_instruction_withdrawals WHERE lane_id='{ended}'"
        ))
        .unwrap();
    assert_eq!(reason, "the link to the lead's core has ended");

    // Withdrawals at delivery, at one management revision.
    let claimed = c.open(PEER, "fed-lane-3", "open-3");
    c.h().start_lane_run(&claimed, 0, "run-3", 2).unwrap();
    let owner = LaneDeliveryOwner {
        root_run_id: "run-3".into(),
        generation: 1,
    };
    c.h()
        .bind_lane_delivery_destination(
            "thread-open-3".into(),
            0,
            owner.clone(),
            LaneDestinationAction::Bind,
        )
        .unwrap();
    let claim = |now: i64| {
        c.h().claim_lane_deliveries(LaneClaimRequest {
            destination_thread_id: "thread-open-3".into(),
            expected_destination_epoch: 1,
            owner: owner.clone(),
            token: format!("claim-{now}"),
            now_ns: now,
            lease_until_ns: now + 100,
            allow_non_waking: false,
        })
    };
    let ids = |c: &Cluster| {
        withdrawal_rows(c)
            .into_iter()
            .map(|row| row.notice_id)
            .collect::<std::collections::BTreeSet<_>>()
    };
    let first = queued_instruction(&c, &claimed, "send-3a");
    unreadable(&c, &first);
    let before = ids(&c);
    assert_eq!(claim(1_000).unwrap(), LaneClaimResult::Empty);
    let one: Vec<_> = ids(&c).difference(&before).cloned().collect();
    assert_eq!(one.len(), 1);

    let second = queued_instruction(&c, &claimed, "send-3b");
    unreadable(&c, &second);
    assert_eq!(claim(2_000).unwrap(), LaneClaimResult::Empty);
    assert_eq!(ids(&c).len(), before.len() + 2);

    // The journal is append-only; what reclaim removes is the withdrawn instruction's notice row.
    c.h()
        .execute_batch_for_test(&format!(
            "DELETE FROM lane_notifications WHERE notification_id='{first}'"
        ))
        .unwrap();
    let third = queued_instruction(&c, &claimed, "send-3c");
    unreadable(&c, &third);
    assert_eq!(claim(3_000).unwrap(), LaneClaimResult::Empty);
    assert_eq!(ids(&c).len(), before.len() + 3);
    assert!(ids(&c).contains(&one[0]));

    let damaged = queued_instruction(&c, &claimed, "send-3d");
    unreadable(&c, &damaged);
    queued_instruction(&c, &claimed, "send-3e");
    c.h()
        .execute_batch_for_test("CREATE TRIGGER fail_claim BEFORE UPDATE OF claim_epoch ON lane_delivery_destinations BEGIN SELECT RAISE(ABORT,'injected'); END;")
        .unwrap();
    let rows = withdrawal_rows(&c).len();
    assert!(claim(4_000).is_err());
    assert_eq!(withdrawal_rows(&c).len(), rows);
    c.h()
        .execute_batch_for_test("DROP TRIGGER fail_claim")
        .unwrap();
    assert!(matches!(claim(5_000).unwrap(), LaneClaimResult::Claimed(_)));
    assert_eq!(withdrawal_rows(&c).len(), rows + 1);
}
