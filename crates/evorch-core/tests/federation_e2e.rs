//! ADR 0050, local side, end to end: a real lead core (bootstrap, storage, the lane tools, the
//! production link and the shared outbox) against a scripted cluster behind `ClusterLink`. The
//! script answers with the federation protocol's own types and validates both directions.
//!
//! Each test keeps three records that do not read from one another: what the script journaled
//! (the expected ids, fixed by the script), what this core accepted into `federation_notices`,
//! and what the lead's conversation holds (its delivery receipts and its own requests). They must
//! agree. Nothing waits for time: a round of the link is driven to its end, and every wait is for
//! an event the runtime emits. The tests against a real cluster core behind `connect-stdio` are in
//! `federation_real.rs`.
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use event_bus::AgentRunPhase;
use evorch_core::federation::bridge::{Bridge, Flow, LinkState};
use runtime::RunId;

#[path = "support/federation_fake.rs"]
mod fake;
#[path = "support/federation_lead.rs"]
mod lead;
use lead::*;

struct Wired {
    core: Core,
    lead: RunId,
    bridge: Bridge,
    connector: Arc<fake::Connector>,
    cluster: fake::Shared,
    binding: String,
    lane: String,
    remote: String,
    link: LinkState,
}

/// A lead that has opened a lane (through the real `lane_open`) and a link that has sent it.
async fn wired() -> Wired {
    let mut core = Core::open().await;
    let lead = core.start_lead();
    core.phase(lead, AgentRunPhase::Waiting).await;
    core.call(
        lead,
        "open-1",
        "lane_open",
        serde_json::json!({"brief": brief()}),
    )
    .await;
    let storage = core.boot.runtime.federation_storage().unwrap();
    let lanes = storage.federated_live_lanes(LEAD.into()).unwrap();
    assert_eq!(
        lanes.len(),
        1,
        "the project default put the lane on the cluster"
    );
    let lane = lanes[0].lane_id.clone();
    let binding = lanes[0].binding_id.clone();
    assert!(
        core.conversation(lead).contains("opening"),
        "the lead was told it is opening"
    );

    let connector = Arc::new(fake::Connector::default());
    let cluster = connector.add("homelab", "instance-1");
    let bridge = Bridge::new(
        storage,
        core.boot.runtime.federation_clusters().to_vec(),
        connector.clone(),
        core.boot.runtime.federation_wake_handle(),
        Arc::new(|| {}),
    );
    let mut link = LinkState::default();
    bridge.round(&binding, &mut link).await;
    let remote = format!("remote-{lane}");
    Wired {
        core,
        lead,
        bridge,
        connector,
        cluster,
        binding,
        lane,
        remote,
        link,
    }
}

// Given: a lead whose lane runs on a cluster, and a cluster that journals a Ready, a milestone, a
//        Failed, a row whose body is damaged, an intervention and then the Closed
// When: the link reads and accepts them (one page is dropped before its commit and read again)
//       and the lead's conversation receives them
// Then: the ids the script journaled, the notices this core accepted and the receipts of the
//       lead's conversation agree, each presented notice exactly once, the damaged row is shown
//       as set aside without blocking the ones after it, and the lane ends with the Closed
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cluster_the_link_and_the_conversation_keep_the_same_ledger() {
    let mut w = wired().await;
    let expected: Vec<(&str, &str)> = vec![
        ("n-ready", "ready"),
        ("n-milestone", "milestone"),
        ("n-failed", "failed"),
        ("n-damaged", "intervention"),
        ("n-input", "intervention"),
        ("n-closed", "closed"),
    ];
    {
        let mut c = w.cluster.lock().unwrap();
        for (id, kind) in &expected {
            c.append_with(
                id,
                &w.remote,
                &w.lane,
                kind,
                *kind == "closed",
                serde_json::json!({"summary": format!("text-of-{id}")}),
            );
            if *id == "n-damaged" {
                c.corrupt_last_body();
            }
        }
        c.drop_after_next_fetch = true;
    }
    assert_eq!(w.bridge.round(&w.binding, &mut w.link).await, Flow::Failed);
    assert_eq!(
        w.core
            .boot
            .runtime
            .federation_storage()
            .unwrap()
            .federation_binding(w.binding.clone())
            .unwrap()
            .unwrap()
            .cursor,
        0,
        "a page that was read and not committed counts for nothing"
    );
    for _ in 0..6 {
        if w.bridge.round(&w.binding, &mut w.link).await == Flow::Idle {
            break;
        }
    }
    w.core.present_all(w.lead).await;

    let storage = w.core.boot.runtime.federation_storage().unwrap();
    // The cluster's record, fixed by the script.
    let journaled: Vec<String> = w
        .cluster
        .lock()
        .unwrap()
        .journal
        .iter()
        .map(|r| r.notice_id.clone())
        .collect();
    assert_eq!(
        journaled,
        expected
            .iter()
            .map(|(id, _)| id.to_string())
            .collect::<Vec<_>>()
    );
    // What this core accepted: every row once, the damaged one set aside.
    let notices = storage.federation_notices(w.binding.clone()).unwrap();
    let accepted: Vec<&str> = notices
        .iter()
        .filter(|n| n.state == "accepted" && n.stream != "local")
        .map(|n| n.notice_id.as_str())
        .collect();
    let set_aside: Vec<&str> = notices
        .iter()
        .filter(|n| n.state == "quarantined")
        .map(|n| n.notice_id.as_str())
        .collect();
    assert_eq!(
        set_aside,
        ["n-damaged"],
        "the damaged body is shown, not hidden"
    );
    assert_eq!(
        accepted,
        ["n-ready", "n-milestone", "n-failed", "n-input", "n-closed"],
        "the rows after the damaged one were accepted"
    );
    assert_eq!(
        storage
            .federation_binding(w.binding.clone())
            .unwrap()
            .unwrap()
            .cursor,
        6,
        "the cursor stands on the terminal row"
    );
    // What the lead's conversation received: one receipt per presented notice.
    let received = w.core.received(&w.binding);
    let wanted: BTreeMap<String, usize> = ["n-ready", "n-failed", "n-input", "n-closed"]
        .into_iter()
        .map(|id| (id.to_owned(), 1))
        .chain(
            // A milestone is replaced by a newer one that has not been presented; here nothing
            // is newer, so it is presented at most once.
            received
                .get("n-milestone")
                .map(|n| ("n-milestone".to_owned(), *n)),
        )
        .collect();
    assert_eq!(received, wanted, "receipts");
    assert!(received.get("n-milestone").is_none_or(|n| *n <= 1));
    // The same notices are in the canonical conversation the provider is sent.
    w.core
        .boot
        .runtime
        .send_message(w.lead, "continue".into())
        .unwrap();
    w.core.phase(w.lead, AgentRunPhase::Waiting).await;
    let conversation = w.core.conversation(w.lead);
    for id in ["n-ready", "n-failed", "n-input", "n-closed"] {
        assert_eq!(
            conversation.matches(&format!("text-of-{id}")).count(),
            1,
            "{id} appears once in the conversation"
        );
    }
    assert_eq!(conversation.matches("text-of-n-damaged").count(), 0);
    assert!(
        conversation.contains("federation_journal_quarantined"),
        "the lead was told a row was set aside"
    );
    // The lane ended with the terminal row; a later instruction is refused for that reason.
    assert_eq!(
        storage
            .federated_lane(w.lane.clone())
            .unwrap()
            .unwrap()
            .state,
        storage::federation_link::FedLaneState::Closed
    );
    let lead = w.lead;
    w.core
        .call(
            lead,
            "send-1",
            "lane_send",
            serde_json::json!({"operation_id": "op-1", "message": "more", "targets": [{"lane_id": w.lane, "expected_management_revision": 1, "expected_brief_revision": 1}]}),
        )
        .await;
    assert!(w.core.conversation(w.lead).contains("federation_ended"));
    assert_eq!(
        w.cluster.lock().unwrap().applied,
        [format!("open-{}", w.lane)],
        "the ended lane was sent nothing"
    );
    let seen: HashSet<_> = w.cluster.lock().unwrap().fetches.iter().copied().collect();
    assert!(seen.contains(&0));
    // The durable references the lead can read again include the cluster's notices.
    let before = w.core.conversation(w.lead).len();
    w.core
        .call(
            w.lead,
            "inbox-1",
            "lane_list",
            serde_json::json!({"notifications_after": ""}),
        )
        .await;
    let conversation = w.core.conversation(w.lead);
    let reply = &conversation[before..];
    assert!(
        reply.contains(r#"\"source\":\"federation\""#) && reply.contains(r#"\"kind\":\"ready\""#),
        "{reply}"
    );
    assert!(reply.contains("next_notifications_after"), "{reply}");
}

// Given: a lead whose lane runs on a cluster that is then restored from a backup under a new
//        instance id
// When: the link next connects
// Then: the binding stops for good with its reason, the lead is woken with a notice that says so
//       and `lane_list` shows the stop for the lane, a send queued afterwards is refused as
//       halted, and nothing is sent to the restored cluster
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_cluster_stops_visibly_for_the_lead() {
    let mut w = wired().await;
    w.cluster.lock().unwrap().instance = "instance-restored".into();
    let mut fresh = LinkState::default();
    assert_eq!(w.bridge.round(&w.binding, &mut fresh).await, Flow::Halted);
    w.core.present_all(w.lead).await;
    let lead = w.lead;
    w.core
        .call(lead, "list-1", "lane_list", serde_json::json!({}))
        .await;
    let conversation = w.core.conversation(lead);
    assert!(
        conversation.contains("federation_binding_halted"),
        "the lead was told"
    );
    assert!(
        conversation.contains("instance_mismatch"),
        "lane_list shows why it stopped"
    );
    let before = w.cluster.lock().unwrap().applied.len();
    w.core
        .call(
            lead,
            "send-2",
            "lane_send",
            serde_json::json!({"operation_id": "op-2", "message": "more", "targets": [{"lane_id": w.lane, "expected_management_revision": 1, "expected_brief_revision": 1}]}),
        )
        .await;
    assert!(w.core.conversation(lead).contains("binding_halted"));
    assert_eq!(w.cluster.lock().unwrap().applied.len(), before);
    assert_eq!(
        w.bridge.round(&w.binding, &mut LinkState::default()).await,
        Flow::Halted
    );
}

// Given: a lead whose cluster lane journaled a blocking question
// When: the lead answers the group with `lane_answer`, and later the link has sent it
// Then: the tool says "queued" and does not say the question is answered; the question stays
//       open for the lead until the cluster has confirmed the answer, the same answer asked for
//       again under the same operation id is the same operation, and once the cluster confirmed
//       it the question is closed and the cluster applied it once
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_is_queued_until_the_cluster_has_confirmed_it() {
    let mut w = wired().await;
    let question = serde_json::json!({
        "id": "q-1", "group_id": "g-1", "management_revision": 1, "routing_revision": 1,
        "heading": "which way", "body": "left or right", "options": [], "blocking": true,
        "answer": null
    });
    w.cluster.lock().unwrap().questions.push(question.clone());
    w.cluster.lock().unwrap().append_with(
        "n-question",
        &w.remote,
        &w.lane,
        "question",
        false,
        serde_json::json!({ "question": question }),
    );
    w.bridge.round(&w.binding, &mut w.link).await;
    w.core.present_all(w.lead).await;
    let storage = w.core.boot.runtime.federation_storage().unwrap();
    assert!(
        storage
            .federated_question_group(LEAD.into(), "g-1".into())
            .unwrap()
            .is_some(),
        "the group is the lead's to answer"
    );

    let lead = w.lead;
    let answer = serde_json::json!({
        "group_id": "g-1", "management_revision": 1, "routing_revision": 1,
        "operation_id": "answer-1",
        "action": {"kind": "answer", "answers": [{"question_id": "q-1", "text": "left"}]}
    });
    w.core
        .call(lead, "answer-call-1", "lane_answer", answer.clone())
        .await;
    assert!(
        w.core.conversation(lead).contains("queued"),
        "the lead is told it is queued"
    );
    assert!(
        storage
            .federated_question_group(LEAD.into(), "g-1".into())
            .unwrap()
            .is_some(),
        "queued is not answered"
    );
    assert!(
        w.cluster
            .lock()
            .unwrap()
            .applied
            .iter()
            .all(|op| op != "answer-1")
    );
    // The cluster applies the answer and no longer holds the question.
    w.cluster.lock().unwrap().questions.clear();

    w.core
        .call(lead, "answer-call-2", "lane_answer", answer.clone())
        .await;
    w.bridge.round(&w.binding, &mut w.link).await;
    w.bridge.round(&w.binding, &mut w.link).await;
    let op = storage
        .federation_outbound(w.binding.clone(), "answer-1".into())
        .unwrap()
        .unwrap();
    assert_eq!(op.state, "done", "the cluster confirmed it");
    assert_eq!(
        w.cluster
            .lock()
            .unwrap()
            .applied
            .iter()
            .filter(|op| *op == "answer-1")
            .count(),
        1,
        "applied once however often it was asked for"
    );
    assert!(
        storage
            .federated_question_group(LEAD.into(), "g-1".into())
            .unwrap()
            .is_none(),
        "closed once confirmed"
    );

    // Asked for again after the cluster has settled it, the same operation is the same operation:
    // its stored result comes back, and nothing is applied a second time.
    let before = w.core.conversation(lead).len();
    w.core
        .call(lead, "answer-call-3", "lane_answer", answer)
        .await;
    let conversation = w.core.conversation(lead);
    let reply = &conversation[before..];
    assert!(reply.contains("accepted"), "the stored result: {reply}");
    assert!(!reply.contains("unknown_group"), "{reply}");
    assert_eq!(
        w.cluster
            .lock()
            .unwrap()
            .applied
            .iter()
            .filter(|op| *op == "answer-1")
            .count(),
        1
    );
}

// Given: a lead with a local question group of four, and a lane on a cluster that holds a group
//        of five lead-addressed questions, each within the limits of `ask_user`; the first remote
//        question added to the local page would take it past 16 KiB, and the remote group alone
//        does not fit one page
// When: the lead reads `lane_questions` to the end, every page after the first by the cursor the
//       one before returned
// Then: every page's tool result body is a success of at most 16 KiB, the cursor never passes a
//       question not yet returned, no page repeats one, all nine come back exactly once, and each
//       keeps its group, position, size, options in order, text and revisions
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_questions_of_both_sources_are_paged_within_the_bytes_of_the_result() {
    use event_bus::QuestionPrompt;
    use storage::lane_delivery::LaneQuestionCreated;
    let mut w = wired().await;
    let lead = w.lead;

    // The local group: one `ask_user` call by a local lane of this lead, four full questions.
    let local_lane = w
        .core
        .boot
        .runtime
        .open_lane(lead, "local-1", serde_json::from_value(brief()).unwrap())
        .unwrap();
    w.core
        .phase(local_lane.root_run_id, AgentRunPhase::Waiting)
        .await;
    let prompt = |n: usize| QuestionPrompt {
        heading: format!("local {n} {}", "h".repeat(100)),
        body: format!("local body {n} {}", "b".repeat(2000)),
        options: (0..3)
            .map(|o| format!("option {n}.{o} {}", "o".repeat(240)))
            .collect(),
        blocking: true,
    };
    let LaneQuestionCreated::Created(local) = w
        .core
        .boot
        .runtime
        .request_user_questions(
            local_lane.root_run_id,
            "local group".into(),
            (0..4).map(prompt).collect(),
        )
        .unwrap()
    else {
        panic!("the local group was not created");
    };

    // The remote group: five questions the cluster holds for its lead.
    let remote: Vec<serde_json::Value> = (0..5)
        .map(|n| {
            serde_json::json!({
                "id": format!("remote-q-{n}"), "group_id": "remote-group", "group_title": format!("remote {}", "t".repeat(2000)),
                "group_index": n, "group_size": 5,
                "management_revision": 1, "routing_revision": 3,
                "heading": format!("remote {n} {}", "h".repeat(100)),
                "body": format!("remote body {n} {}", "b".repeat(2000)),
                "options": (0..3).map(|o| format!("remote option {n}.{o} {}", "o".repeat(230))).collect::<Vec<_>>(),
                "blocking": true, "answer": null
            })
        })
        .collect();
    {
        let mut cluster = w.cluster.lock().unwrap();
        cluster.questions = remote.clone();
        for (n, question) in remote.iter().enumerate() {
            cluster.append_with(
                &format!("n-remote-{n}"),
                &w.remote,
                &w.lane,
                "question",
                false,
                serde_json::json!({ "question": question }),
            );
        }
    }
    w.bridge.round(&w.binding, &mut w.link).await;
    w.core.present_all(lead).await;

    let mut expected: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    for question in &local {
        expected.insert(question.id.clone(), serde_json::to_value(question).unwrap());
    }
    for question in &remote {
        expected.insert(
            question["id"].as_str().unwrap().to_owned(),
            question.clone(),
        );
    }
    assert_eq!(expected.len(), 9);

    let mut cursor: Option<String> = None;
    let mut seen: Vec<String> = Vec::new();
    let mut shape = Vec::new();
    for page in 0.. {
        let call_id = format!("questions-{page}");
        let input = match &cursor {
            Some(cursor) => serde_json::json!({ "cursor": cursor }),
            None => serde_json::json!({}),
        };
        w.core.call(lead, &call_id, "lane_questions", input).await;
        let body = tool_result_text(&w.core.conversation(lead), &call_id);
        assert!(body.len() <= 16_384, "page {page} is {} bytes", body.len());
        let parsed: serde_json::Value = serde_json::from_str(&body)
            .unwrap_or_else(|e| panic!("page {page} is not a success body: {e}: {body}"));
        let items = parsed["questions"].as_array().unwrap();
        assert!(!items.is_empty(), "page {page} makes progress");
        for item in items {
            let id = item["id"].as_str().unwrap().to_owned();
            assert!(!seen.contains(&id), "{id} came twice");
            let original = &expected[&id];
            for field in [
                "group_id",
                "group_index",
                "group_size",
                "heading",
                "body",
                "options",
                "management_revision",
                "routing_revision",
            ] {
                assert_eq!(item[field], original[field], "{id}.{field}");
            }
            seen.push(id);
        }
        let next = parsed["next_cursor"].as_str().map(str::to_owned);
        shape.push((body.len(), items.len(), next.clone()));
        assert_eq!(parsed["has_more"], next.is_some());
        match next {
            Some(next) => cursor = Some(next),
            None => break,
        }
        assert!(page < 8, "the cursor does not advance");
    }
    println!("pages (body bytes, questions, next cursor): {shape:?}");
    let mut all = seen.clone();
    all.sort();
    assert_eq!(all, expected.keys().cloned().collect::<Vec<_>>());
    assert!(
        shape.len() >= 3,
        "local alone, then the remote group over two pages: {shape:?}"
    );
    // The remote group came in its own order, and no remote question was passed over.
    let remote_order: Vec<_> = seen
        .iter()
        .filter(|id| id.starts_with("remote-q-"))
        .collect();
    assert_eq!(
        remote_order,
        (0..5)
            .map(|n| format!("remote-q-{n}"))
            .collect::<Vec<_>>()
            .iter()
            .collect::<Vec<_>>()
    );
}

impl Wired {
    /// Stop the lead's core and start another on the same directories: the link is built anew on
    /// the new runtime, over the same scripted cluster.
    async fn restart(self) -> Self {
        let Self {
            core,
            lead,
            connector,
            cluster,
            binding,
            lane,
            remote,
            bridge,
            link,
        } = self;
        drop((bridge, link));
        let core = core.restart().await;
        let bridge = Bridge::new(
            core.boot.runtime.federation_storage().unwrap(),
            core.boot.runtime.federation_clusters().to_vec(),
            connector.clone(),
            core.boot.runtime.federation_wake_handle(),
            Arc::new(|| {}),
        );
        Self {
            core,
            lead,
            bridge,
            connector,
            cluster,
            binding,
            lane,
            remote,
            link: LinkState::default(),
        }
    }
}

// Given: notices the link accepted and the lead's core has not yet presented, one of them damaged
// When: the lead's core is stopped and started again before they are presented
// Then: after the restart each valid notice is presented exactly once and the damaged one stays
//       shown as set aside; the cluster's script, this core's accepted notices and the lead's
//       receipts agree
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_between_acceptance_and_presentation_presents_each_notice_once() {
    let mut w = wired().await;
    let expected: Vec<(&str, &str)> = vec![
        ("n-ready", "ready"),
        ("n-damaged", "intervention"),
        ("n-failed", "failed"),
        ("n-closed", "closed"),
    ];
    {
        let mut c = w.cluster.lock().unwrap();
        for (id, kind) in &expected {
            c.append(id, &w.remote, &w.lane, kind, *kind == "closed");
            if *id == "n-damaged" {
                c.corrupt_last_body();
            }
        }
    }
    for _ in 0..6 {
        if w.bridge.round(&w.binding, &mut w.link).await == Flow::Idle {
            break;
        }
    }
    let storage = w.core.boot.runtime.federation_storage().unwrap();
    assert!(
        w.core.received(&w.binding).is_empty(),
        "nothing was presented before the restart"
    );
    assert_eq!(
        storage
            .federation_notices(w.binding.clone())
            .unwrap()
            .iter()
            .filter(|n| n.state == "accepted" && n.stream != "local")
            .count(),
        3
    );

    let mut w = w.restart().await;
    // The lead was stopped with the core: nothing is presented until its user resumes it.
    w.core.boot.runtime.federation_present().await;
    assert!(w.core.received(&w.binding).is_empty());
    let lead = w.core.resume_lead();
    w.core.present_after_restart().await;
    w.core.phase(lead, AgentRunPhase::Waiting).await;
    let storage = w.core.boot.runtime.federation_storage().unwrap();
    let notices = storage.federation_notices(w.binding.clone()).unwrap();
    let journaled: Vec<String> = w
        .cluster
        .lock()
        .unwrap()
        .journal
        .iter()
        .map(|r| r.notice_id.clone())
        .collect();
    assert_eq!(journaled, ["n-ready", "n-damaged", "n-failed", "n-closed"]);
    let received = w.core.received(&w.binding);
    assert_eq!(
        received,
        BTreeMap::from([
            ("n-ready".to_owned(), 1),
            ("n-failed".to_owned(), 1),
            ("n-closed".to_owned(), 1)
        ]),
        "each valid notice was presented once, and not the damaged one"
    );
    assert_eq!(
        notices
            .iter()
            .filter(|n| n.state == "quarantined")
            .map(|n| n.notice_id.as_str())
            .collect::<Vec<_>>(),
        ["n-damaged"]
    );
}

// Given: a lead whose lane reported Ready and a cluster that applies a close and loses the reply
// When: the lead closes through its tool, the link loses the reply, the lead asks for the same close
//       again, and the link reconnects
// Then: the tool answers queued each time and names the same operation; the cluster applied it once
//       however often it was sent, and once the cluster's Closed is read the lane is closed
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_close_whose_reply_was_lost_is_the_same_operation_when_asked_for_again() {
    let mut w = wired().await;
    w.cluster
        .lock()
        .unwrap()
        .append("n-ready", &w.remote, &w.lane, "ready", false);
    w.bridge.round(&w.binding, &mut w.link).await;
    w.core.present_all(w.lead).await;
    let lead = w.lead;
    let close = serde_json::json!({
        "lane_id": w.lane, "ready_seq": 1, "expected_management_revision": 1,
        "expected_request_revision": 1, "note": "accepted"
    });
    w.core
        .call(lead, "close-1", "lane_close", close.clone())
        .await;
    let first = tool_result_text(&w.core.conversation(lead), "close-1");
    assert!(first.contains("queued"), "{first}");
    w.cluster.lock().unwrap().lose_next_reply = true;
    assert_eq!(w.bridge.round(&w.binding, &mut w.link).await, Flow::Failed);

    w.core.call(lead, "close-2", "lane_close", close).await;
    let again = tool_result_text(&w.core.conversation(lead), "close-2");
    assert!(again.contains("queued"), "{again}");
    let operation = |text: &str| -> String {
        serde_json::from_str::<serde_json::Value>(text).unwrap()["operation_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(operation(&first), operation(&again));

    for _ in 0..4 {
        if w.bridge.round(&w.binding, &mut w.link).await == Flow::Idle {
            break;
        }
    }
    let op = operation(&first);
    assert_eq!(
        w.cluster
            .lock()
            .unwrap()
            .applied
            .iter()
            .filter(|id| **id == op)
            .count(),
        1,
        "applied once however often it was sent"
    );
    let storage = w.core.boot.runtime.federation_storage().unwrap();
    assert_eq!(
        storage
            .federation_outbound(w.binding.clone(), op)
            .unwrap()
            .unwrap()
            .state,
        "done"
    );
    w.cluster
        .lock()
        .unwrap()
        .append("n-closed", &w.remote, &w.lane, "closed", true);
    for _ in 0..4 {
        if w.bridge.round(&w.binding, &mut w.link).await == Flow::Idle {
            break;
        }
    }
    assert_eq!(
        storage
            .federated_lane(w.lane.clone())
            .unwrap()
            .unwrap()
            .state,
        storage::federation_link::FedLaneState::Closed
    );
}

// Given: a lead that opened a lane on cluster `a`, whose `lane_open` result was lost
// When: the registration changes (the default target becomes `b`, then there is none) and the lead
//       asks again with the same creation key, and once with a different brief
// Then: the same lane comes back every time, still bound to `a`, and no second lane exists on
//       either side; the different brief is a conflict
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_that_was_asked_again_keeps_its_target_when_the_registration_changes() {
    let mut core = Core::open_with(|root| cluster_table("a", root)).await;
    let lead = core.start_lead();
    core.phase(lead, AgentRunPhase::Waiting).await;
    core.call(
        lead,
        "open-1",
        "lane_open",
        serde_json::json!({"brief": brief()}),
    )
    .await;
    let first: serde_json::Value =
        serde_json::from_str(&last_tool_result_text(&core.conversation(lead), "open-1")).unwrap();
    let lane = first["lane_id"].as_str().unwrap().to_owned();
    assert_eq!(first["created"], true);
    assert_eq!(first["execution"]["cluster"], "a");

    let mut core = core.restart_with(|root| cluster_table("b", root)).await;
    let lead = core.resume_lead();
    core.phase(lead, AgentRunPhase::Waiting).await;
    core.call(
        lead,
        "open-1",
        "lane_open",
        serde_json::json!({"brief": brief()}),
    )
    .await;
    let again: serde_json::Value =
        serde_json::from_str(&last_tool_result_text(&core.conversation(lead), "open-1")).unwrap();
    assert_eq!(again["lane_id"], lane.as_str());
    assert_eq!(again["created"], false);
    assert_eq!(again["execution"]["cluster"], "a", "not moved to b");

    let mut core = core.restart_with(|_| String::new()).await;
    let lead = core.resume_lead();
    core.phase(lead, AgentRunPhase::Waiting).await;
    core.call(
        lead,
        "open-1",
        "lane_open",
        serde_json::json!({"brief": brief()}),
    )
    .await;
    let last: serde_json::Value =
        serde_json::from_str(&last_tool_result_text(&core.conversation(lead), "open-1")).unwrap();
    assert_eq!(last["lane_id"], lane.as_str());
    assert_eq!(last["execution"]["cluster"], "a", "not moved to local");

    let mut other = brief();
    other["objective"] = "a different deliverable".into();
    core.call(
        lead,
        "open-1",
        "lane_open",
        serde_json::json!({"brief": other}),
    )
    .await;
    assert!(
        last_tool_result_text(&core.conversation(lead), "open-1").contains("lane_conflict"),
        "a different request under the same key is a conflict"
    );
    let storage = core.boot.runtime.federation_storage().unwrap();
    assert_eq!(storage.federated_live_lanes(LEAD.into()).unwrap().len(), 1);
}

// Given: two registered clusters, a lane on each, and a lead; the first cluster's request is
//        pending (it has arrived and is held), and the second has journaled a Ready
// When: the second cluster's link runs a round and the lead is given what it accepted, and the lead
//       opens a lane of its own on this core, all while the first request is still pending
// Then: the second cluster's notice reached the lead's conversation once and the local lane was
//       opened, none of it waiting for the first cluster; and once the first is released its
//       round ends
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_whose_request_is_pending_holds_back_neither_the_other_cluster_nor_a_local_lane()
{
    let table = |name: &str, context: &str, root: &std::path::Path| {
        format!(
            "[[federation.clusters]]\nname = {name:?}\nkind = \"kubectl\"\nkube_context = {context:?}\nnamespace = \"ns\"\ntarget = \"statefulset/core\"\nprojects = [{{ local = {:?}, remote = \"remote-project\", default = false }}]\n",
            root.to_string_lossy()
        )
    };
    let mut core =
        Core::open_with(|root| table("a", "ctx-a", root) + &table("b", "ctx-b", root)).await;
    let lead = core.start_lead();
    core.phase(lead, AgentRunPhase::Waiting).await;
    let storage = core.boot.runtime.federation_storage().unwrap();
    let lane_of = |name: &str, context: &str| {
        let binding = storage
            .federation_ensure_binding(name.into(), context.into(), "ns".into())
            .unwrap();
        let lane = format!("fed-lane-{name}");
        storage
            .federation_open_intent(storage::federation_link::NewFedLane {
                lane_id: lane.clone(),
                lead_thread_id: LEAD.into(),
                creation_key: name.into(),
                request_hash: format!("hash-{name}"),
                binding_id: binding.clone(),
                remote_project_id: "project".into(),
                policy: "attached".into(),
                objective_preview: "work".into(),
                open_payload_json:
                    serde_json::json!({"remote_project_id": "project", "brief_json": "{}"})
                        .to_string(),
                at_ns: 5,
            })
            .unwrap();
        (binding, lane)
    };
    let (a_binding, _) = lane_of("a", "ctx-a");
    let (b_binding, b_lane) = lane_of("b", "ctx-b");

    let connector = Arc::new(fake::Connector::default());
    let a = connector.add("a", "a-1");
    let b = connector.add("b", "b-1");
    let bridge = Bridge::new(
        storage.clone(),
        core.boot.runtime.federation_clusters().to_vec(),
        connector,
        core.boot.runtime.federation_wake_handle(),
        Arc::new(|| {}),
    );
    let (mut sa, mut sb) = (LinkState::default(), LinkState::default());
    bridge.round(&b_binding, &mut sb).await;
    b.lock()
        .unwrap()
        .append("n-b", &format!("remote-{b_lane}"), &b_lane, "ready", false);
    let hold = Arc::new(fake::Hold::default());
    a.lock().unwrap().hold = Some(hold.clone());

    let a_round = bridge.round(&a_binding, &mut sa);
    let meanwhile = async {
        hold.arrived.notified().await;
        bridge.round(&b_binding, &mut sb).await;
        core.present_all(lead).await;
        assert_eq!(
            core.received(&b_binding),
            BTreeMap::from([("n-b".to_owned(), 1)]),
            "the second cluster's notice reached the conversation"
        );
        core.call(
            lead,
            "open-local",
            "lane_open",
            serde_json::json!({"brief": brief()}),
        )
        .await;
        let opened: serde_json::Value =
            serde_json::from_str(&tool_result_text(&core.conversation(lead), "open-local"))
                .unwrap();
        assert_eq!(opened["created"], true, "{opened}");
        assert!(
            !opened["lane_id"].as_str().unwrap().starts_with("fed-lane-"),
            "a lane of this core: {opened}"
        );
        hold.release.notify_one();
    };
    let (a_flow, ()) = tokio::join!(a_round, meanwhile);
    assert_ne!(a_flow, Flow::Halted);
}
