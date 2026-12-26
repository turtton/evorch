//! A managed lane's automatic review receives the user input stored for its lead thread
//! (#1839). Every wait is on an event the code under test emits.
use super::audit::{ctx, gate, response};
use super::*;
use crate::escalation_review::support::ScriptedModel;
use crate::escalation_review::{REVIEW_INSTRUCTION, ReviewManifest, ReviewRunContext};
use crate::lane_management::{LaneHumanContext, LaneManagementContext, LaneManagementRequest};
use crate::run_store::{answer_evidence_id, evidence_row, review_lineage_evidence};
use serde_json::{Value, json};
use storage::lane_management::LaneManagementAction;
use tokio::sync::Notify;
use tools::tools::shell_escalation::{EscalationDecision, FileAccessRequest, ShellEscalationGate};

const QUESTION: &str = "question-abc123-0";

struct World {
    f: Fixture,
    lead: RunId,
    lane: LaneOpened,
    thread: String,
    root: String,
    clock: i64,
}

impl World {
    async fn new(request: LaneBrief) -> Self {
        let mut f = Fixture::new();
        let lead = f.lead().await;
        let lane = f.runtime.open_lane(lead, "lead-evidence", request).unwrap();
        f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
        let thread = f
            .storage
            .handle()
            .lane(&lane.lane_id)
            .unwrap()
            .unwrap()
            .lead_thread_id
            .unwrap();
        let root = f
            .runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .thread(&thread)
            .unwrap()
            .unwrap()
            .root_run_id
            .unwrap();
        Self {
            f,
            lead,
            lane,
            thread,
            root,
            clock: crate::run_store::review_time_ns(),
        }
    }

    fn store(&self) -> &crate::RunStore {
        self.f.runtime.shared.run_store.get().unwrap()
    }

    fn lane_root(&self) -> RunId {
        self.lane.root_run_id
    }

    fn add(&mut self, mut row: storage::ReviewEvidenceRow) -> String {
        self.clock += 1_000;
        row.created_at_ns = self.clock;
        let id = row.id.clone();
        self.f
            .storage
            .handle()
            .record_review_evidence(&[row])
            .unwrap();
        id
    }

    fn chat(&mut self, text: &str) -> String {
        let row = evidence_row(&self.root, &self.root, "host_chat", text);
        self.add(row)
    }

    fn answer(&mut self, question: &str, title: &str, text: &str) -> String {
        let row = answer_row(&self.root, &self.root, question, title, text);
        self.add(row)
    }

    fn stored(&self) -> Vec<storage::ReviewEvidenceRow> {
        review_lineage_evidence(self.store(), &self.root)
            .unwrap()
            .rows
    }

    fn sql(&self, statement: &str, params: impl rusqlite::Params) {
        let db = rusqlite::Connection::open(self.f._dir.path().join("lanes.db")).unwrap();
        db.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        db.execute(statement, params).unwrap();
    }

    async fn decide(
        &self,
        model: &Arc<ScriptedModel>,
        run: RunId,
        justification: &str,
    ) -> EscalationDecision {
        self.decide_command(model, run, "cargo tree --offline", justification)
            .await
    }

    async fn decide_command(
        &self,
        model: &Arc<ScriptedModel>,
        run: RunId,
        command: &str,
        justification: &str,
    ) -> EscalationDecision {
        gate(&self.f.runtime, model.clone())
            .decide(&ctx(run), command, justification)
            .await
    }

    /// `change` runs while the review is pending, after the model request arrived.
    async fn decide_while(&self, change: impl FnOnce(&Self)) -> EscalationDecision {
        let release = Arc::new(Notify::new());
        let model = Arc::new(ScriptedModel::gated([Ok(response(true))], release.clone()));
        let decision = self.decide(&model, self.lane_root(), "inspect dependencies");
        let change = async {
            model.wait_for_request(0).await;
            change(self);
            release.notify_one();
        };
        tokio::join!(decision, change).0
    }
}

fn answer_row(
    root: &str,
    target: &str,
    question: &str,
    title: &str,
    text: &str,
) -> storage::ReviewEvidenceRow {
    let mut row = evidence_row(root, target, "user_answer", text);
    row.id = answer_evidence_id(root, target, text, question);
    row.in_reply_to_question_id = Some(question.into());
    row.in_reply_to_title = Some(title.into());
    row
}

fn describe(decision: &EscalationDecision) -> String {
    match decision {
        EscalationDecision::Approve | EscalationDecision::ApproveWithoutSandbox => {
            "approved".into()
        }
        EscalationDecision::Deny { reason } | EscalationDecision::Suspended { reason } => {
            reason.clone()
        }
        EscalationDecision::Shutdown(_) => "shutdown".into(),
    }
}

fn approving(calls: usize) -> Arc<ScriptedModel> {
    Arc::new(ScriptedModel::new((0..calls).map(|_| Ok(response(true)))))
}

async fn payload(model: &ScriptedModel, call: usize) -> Value {
    let calls = model.observed().await;
    let [ContentBlock::Text { text }] = calls[call][1].content.as_slice() else {
        panic!("review payload")
    };
    serde_json::from_str(text).unwrap()
}

fn lead_of(payload: &Value) -> &Value {
    &payload["context"]["lead_thread"]
}

fn texts(items: &Value) -> Vec<&str> {
    items
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["text"].as_str().unwrap())
        .collect()
}

fn manifests(events: &mut event_bus::EventReceiver) -> Vec<ReviewManifest> {
    events
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| {
            let EventKind::Diagnostic(event) = event.kind else {
                return None;
            };
            (event.code == event_bus::event::diagnostic_codes::ESCALATION_REVIEW_MANIFEST)
                .then(|| serde_json::from_str(&event.detail).unwrap())
        })
        .collect()
}

#[tokio::test]
async fn a_lead_chat_reaches_the_lane_review_as_stored_and_is_recorded_by_id() {
    let mut request = brief();
    request.constraints = vec!["Read-only diagnostics".into()];
    let mut w = World::new(request).await;
    w.chat("merge #1813");
    let model = approving(2);
    let mut events = w.f.runtime.shared.bus.subscribe();
    assert!(matches!(
        w.decide(&model, w.lane_root(), "merge as told in the lead thread")
            .await,
        EscalationDecision::Approve
    ));
    let sent = payload(&model, 0).await;
    let lead = lead_of(&sent);
    let stored = w.stored();
    assert_eq!(lead["thread_id"], w.thread);
    assert_eq!(
        texts(&lead["user_inputs"]),
        stored
            .iter()
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>()
    );
    assert!(texts(&lead["user_inputs"]).contains(&"merge #1813"));
    assert_eq!(lead["not_shown_older"], 0);
    assert_eq!(sent["context"]["real_user_requests"], json!([]));
    assert_eq!(
        sent["context"]["lane_brief"]["constraints"],
        json!(["Read-only diagnostics"])
    );
    // The instruction sent is the constant, and it keeps the brief's limits above lead evidence.
    let calls = model.observed().await;
    let [ContentBlock::Text { text: system }] = calls[0][0].content.as_slice() else {
        panic!("review instruction")
    };
    assert_eq!(system, REVIEW_INSTRUCTION);
    assert!(REVIEW_INSTRUCTION.contains("It never lifts lane_brief constraints"));
    assert!(REVIEW_INSTRUCTION.contains("real_user_requests remain this lane's own user input"));
    let record = manifests(&mut events).remove(0).context.unwrap();
    assert!(!record.lead_evidence_unavailable);
    let recorded = record.lead_thread.unwrap();
    assert_eq!(
        recorded.evidence_ids,
        stored.iter().map(|row| row.id.clone()).collect::<Vec<_>>()
    );
    // A run that is not in a lane gets no lead evidence and no flag.
    assert!(matches!(
        w.decide(&model, w.lead, "inspect dependencies").await,
        EscalationDecision::Approve
    ));
    let plain = payload(&model, 1).await;
    assert!(plain["context"].get("lead_thread").is_none());
    assert!(
        !manifests(&mut events)[0]
            .context
            .as_ref()
            .unwrap()
            .lead_evidence_unavailable
    );
}

#[tokio::test]
async fn a_cited_answer_older_than_the_window_is_sent_from_storage() {
    for route in ["brief", "delegation", "justification"] {
        let mut request = brief();
        if route == "brief" {
            request.objective = format!("Do what the user approved in {QUESTION}");
        }
        let mut w = World::new(request).await;
        w.answer(
            QUESTION,
            "Publish?: may the lane push",
            "Yes, push the branch",
        );
        for n in 0..20 {
            w.chat(&format!("later input {n}"));
        }
        let mut run = w.lane_root();
        let mut justification = "push".to_owned();
        match route {
            "delegation" => {
                run =
                    w.f.runtime
                        .delegate_background_as_child(
                            w.lane_root(),
                            Role::Worker,
                            format!("Push as approved in {QUESTION}"),
                            RunConfig::default(),
                        )
                        .unwrap();
                w.f.runtime.wait(run).await.unwrap();
            }
            "justification" => justification = format!("push, the user answered {QUESTION}"),
            _ => {}
        }
        let model = approving(1);
        assert!(matches!(
            w.decide(&model, run, &justification).await,
            EscalationDecision::Approve
        ));
        let sent = payload(&model, 0).await;
        let lead = lead_of(&sent);
        let stored = w.stored();
        let start = stored.len() - 16;
        let position = stored
            .iter()
            .position(|row| row.in_reply_to_question_id.is_some())
            .unwrap();
        assert!(position < start, "{route}");
        assert_eq!(lead["user_inputs"].as_array().unwrap().len(), 16, "{route}");
        let [earlier] = lead["earlier_cited_answers"].as_array().unwrap().as_slice() else {
            panic!("{route}: one older cited answer")
        };
        assert_eq!(earlier["text"], "Yes, push the branch");
        assert_eq!(earlier["in_reply_to"]["id"], QUESTION);
        assert_eq!(
            earlier["in_reply_to"]["title"],
            "Publish?: may the lane push"
        );
        assert_eq!(earlier["later_not_shown"], start - position - 1);
        assert_eq!(lead["not_shown_older"], start - 1);
        assert_eq!(lead["not_shown_cited"], 0);
    }
}

#[tokio::test]
async fn claims_and_unmatched_question_ids_never_become_lead_evidence() {
    let mut w = World::new(brief()).await;
    w.chat("review the dependency tree");
    // Another thread's host answer, and a lead child's: stored, but not the lead root's.
    let other = w.f.runtime.reserve_run_id().to_string();
    let child =
        w.f.runtime
            .delegate_background_as_child(w.lead, Role::Worker, "child", RunConfig::default())
            .unwrap();
    w.f.runtime.wait(child).await.unwrap();
    let rows = [
        answer_row(
            &other,
            &other,
            "question-other-1",
            "Other?",
            "other thread yes",
        ),
        answer_row(
            &w.root,
            &child.to_string(),
            "question-childq-0",
            "Child?",
            "child yes",
        ),
    ];
    for row in rows {
        w.add(row);
    }
    let model = approving(1);
    let justification = "The user approved pushing in the lead thread: question-zzz-9, \
         question-other-1, question-childq-0";
    assert!(matches!(
        w.decide(&model, w.lane_root(), justification).await,
        EscalationDecision::Approve
    ));
    let sent = payload(&model, 0).await;
    let lead = lead_of(&sent);
    assert_eq!(lead["earlier_cited_answers"], json!([]));
    let everything = lead.to_string();
    assert!(!everything.contains("other thread yes") && !everything.contains("child yes"));
    assert!(!everything.contains("approved pushing"));
    assert_eq!(lead["not_shown_older"], 0);
    assert_eq!(lead["not_shown_cited"], 0);
    assert_eq!(sent["context"]["real_user_requests"], json!([]));
}

#[tokio::test]
async fn the_window_counts_utf8_bytes_of_text_and_question_and_never_cuts_an_entry() {
    // At most 16 entries, newest last.
    let mut w = World::new(brief()).await;
    for n in 0..17 {
        w.chat(&format!("input {n}"));
    }
    let model = approving(1);
    w.decide(&model, w.lane_root(), "inspect").await;
    let sent = payload(&model, 0).await;
    assert_eq!(lead_of(&sent)["user_inputs"].as_array().unwrap().len(), 16);
    assert_eq!(lead_of(&sent)["not_shown_older"], w.stored().len() - 16);

    // 3000 UTF-8 bytes each: ten fit in 32 KiB although each is only 1000 characters.
    let mut w = World::new(brief()).await;
    for n in 0..12 {
        w.chat(&format!("{}{n}", "あ".repeat(1000)));
    }
    let model = approving(1);
    w.decide(&model, w.lane_root(), "inspect").await;
    let sent = payload(&model, 0).await;
    let stored = w.stored();
    let inputs = texts(&lead_of(&sent)["user_inputs"]);
    assert_eq!(inputs.len(), 10);
    assert_eq!(
        inputs,
        stored[stored.len() - 10..]
            .iter()
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(lead_of(&sent)["not_shown_older"], stored.len() - 10);

    // The question's text counts too.
    let mut w = World::new(brief()).await;
    for n in 0..10 {
        w.answer(
            &format!("question-t{n}-0"),
            &"t".repeat(3300),
            &format!("answer {n}"),
        );
    }
    let model = approving(1);
    w.decide(&model, w.lane_root(), "inspect").await;
    let sent = payload(&model, 0).await;
    assert_eq!(lead_of(&sent)["user_inputs"].as_array().unwrap().len(), 9);

    // An entry that alone exceeds the window is not cut: nothing is sent.
    let mut w = World::new(brief()).await;
    w.chat(&"z".repeat(33 * 1024));
    let model = approving(1);
    w.decide(&model, w.lane_root(), "inspect").await;
    let sent = payload(&model, 0).await;
    assert_eq!(lead_of(&sent)["user_inputs"], json!([]));
    assert_eq!(lead_of(&sent)["not_shown_older"], w.stored().len());
}

#[tokio::test]
async fn cited_answers_are_limited_by_count_after_matching_and_counted_as_not_shown() {
    let mut request = brief();
    let cited: Vec<String> = (0..9).map(|n| format!("question-old{n}-0")).collect();
    request.constraints = vec![format!("cited: {}", cited.join(" "))];
    let mut w = World::new(request).await;
    for (n, question) in cited.iter().enumerate() {
        w.answer(question, "Q?", &format!("old answer {n}"));
    }
    for n in 0..10 {
        w.chat(&format!("filler {n}"));
    }
    for n in 0..14 {
        w.chat(&format!("recent {n}"));
    }
    w.answer("question-in0-0", "Q?", "inside one");
    w.answer("question-in1-0", "Q?", "inside two");
    let model = approving(1);
    let justification = "see question-in0-0, question-in1-0 and question-fake-7";
    w.decide(&model, w.lane_root(), justification).await;
    let sent = payload(&model, 0).await;
    let lead = lead_of(&sent);
    let inputs = lead["user_inputs"].as_array().unwrap();
    assert_eq!(inputs.len(), 16);
    let cited_inside: Vec<_> = inputs
        .iter()
        .filter(|item| item["cited"] == true)
        .map(|item| item["text"].as_str().unwrap())
        .collect();
    assert_eq!(cited_inside, ["inside one", "inside two"]);
    // The eight newest outside answers are sent, oldest first; the fake ID used no slot.
    let earlier = lead["earlier_cited_answers"].as_array().unwrap();
    assert_eq!(
        earlier
            .iter()
            .map(|item| item["text"].as_str().unwrap())
            .collect::<Vec<_>>(),
        (1..9)
            .map(|n| format!("old answer {n}"))
            .collect::<Vec<_>>()
    );
    assert_eq!(lead["not_shown_cited"], 1);
    let stored = w.stored();
    let outside = stored.len() - 16;
    assert_eq!(lead["not_shown_older"], outside - 8);
    for item in earlier {
        // Entries after it and before the window that are sent nowhere.
        let later = item["later_not_shown"].as_u64().unwrap() as usize;
        let position = stored
            .iter()
            .position(|row| row.text == item["text"].as_str().unwrap())
            .unwrap();
        let sent_after = earlier
            .iter()
            .filter(|other| {
                stored
                    .iter()
                    .position(|row| row.text == other["text"].as_str().unwrap())
                    .unwrap()
                    > position
            })
            .count();
        assert_eq!(later, outside - position - 1 - sent_after);
    }
}

#[tokio::test]
async fn cited_answers_are_limited_by_utf8_bytes_when_the_count_limit_does_not_apply() {
    // Text plus question text of the two answers: exactly 64 KiB, then one byte more.
    for (extra, both_sent) in [(0, true), (1, false)] {
        let mut w = World::new(brief()).await;
        let first = format!("{}x", "a".repeat(32 * 1024 - 2));
        let second = format!("{}y", "b".repeat(32 * 1024 - 2 + extra));
        w.answer("question-first-0", "t", &first);
        w.answer("question-second-0", "t", &second);
        for n in 0..16 {
            w.chat(&format!("filler {n}"));
        }
        let model = approving(1);
        w.decide(
            &model,
            w.lane_root(),
            "see question-first-0 and question-second-0",
        )
        .await;
        let sent = payload(&model, 0).await;
        let lead = lead_of(&sent);
        let earlier = lead["earlier_cited_answers"].as_array().unwrap();
        let outside = w.stored().len() - 16;
        if both_sent {
            assert_eq!(earlier.len(), 2);
            assert_eq!(lead["not_shown_cited"], 0);
            assert_eq!(lead["not_shown_older"], outside - 2);
        } else {
            // The newest is kept whole and the one that no longer fits is left out, not cut.
            assert_eq!(earlier.len(), 1);
            assert_eq!(earlier[0]["text"], second);
            assert_eq!(lead["not_shown_cited"], 1);
            assert_eq!(lead["not_shown_older"], outside - 1);
            assert_eq!(earlier[0]["later_not_shown"], 0);
        }
    }
}

#[tokio::test]
async fn a_very_long_justification_is_matched_while_scanned() {
    let mut w = World::new(brief()).await;
    w.answer(QUESTION, "Publish?", "Yes");
    for n in 0..17 {
        w.chat(&format!("later input {n}"));
    }
    let noise = "question-nope-1 ".repeat(200_000);
    let justification = format!("{noise} and finally {QUESTION}");
    assert!(justification.len() > 3 * 1024 * 1024);
    let model = approving(1);
    w.decide(&model, w.lane_root(), &justification).await;
    let sent = payload(&model, 0).await;
    let [earlier] = lead_of(&sent)["earlier_cited_answers"]
        .as_array()
        .unwrap()
        .as_slice()
    else {
        panic!("the valid citation arrives")
    };
    assert_eq!(earlier["text"], "Yes");
}

#[tokio::test]
async fn an_unreadable_lead_is_not_fatal_and_is_recorded() {
    for cause in ["detached", "no_root", "no_thread", "ambiguous_lineage"] {
        let w = World::new(brief()).await;
        match cause {
            "detached" => {
                w.f.runtime
                    .detach_lane(
                        LaneManagementContext::User(LaneHumanContext),
                        LaneManagementRequest {
                            operation_id: "detach".into(),
                            lane_id: w.lane.lane_id.clone(),
                            expected_management_revision: 1,
                            action: LaneManagementAction::Detach,
                        },
                    )
                    .unwrap();
            }
            "no_root" => w.sql(
                "UPDATE threads SET root_run_id = NULL WHERE thread_id = ?1",
                [&w.thread],
            ),
            "no_thread" => w.sql("DELETE FROM threads WHERE thread_id = ?1", [&w.thread]),
            _ => {
                let edges: Vec<_> = ["run-aaa", "run-bbb"]
                    .map(|parent| storage::LineageEdge {
                        child_run_id: w.root.clone(),
                        parent_run_id: parent.into(),
                        created_at_ns: 1,
                    })
                    .into();
                w.f.storage
                    .handle()
                    .record_review_lineage_edge(&edges)
                    .unwrap();
            }
        }
        let model = approving(1);
        let mut events = w.f.runtime.shared.bus.subscribe();
        assert!(
            matches!(
                w.decide(&model, w.lane_root(), "inspect dependencies")
                    .await,
                EscalationDecision::Approve
            ),
            "{cause}"
        );
        let sent = payload(&model, 0).await;
        assert!(sent["context"].get("lead_thread").is_none(), "{cause}");
        assert!(sent["context"]["lane_brief"].is_object(), "{cause}");
        let record = manifests(&mut events).remove(0).context.unwrap();
        assert!(record.lead_evidence_unavailable, "{cause}");
        assert!(record.lead_thread.is_none(), "{cause}");
    }
}

#[tokio::test]
async fn a_change_of_lead_evidence_while_a_review_is_pending_voids_the_approval() {
    for change in ["input", "management", "handoff", "lead_lost", "lead_gained"] {
        let w = World::new(brief()).await;
        if change == "lead_gained" {
            w.sql(
                "UPDATE threads SET root_run_id = NULL WHERE thread_id = ?1",
                [&w.thread],
            );
        }
        let decision = w
            .decide_while(|w| match change {
                "input" => {
                    let row = evidence_row(&w.root, &w.root, "host_chat", "Never push this branch");
                    w.f.storage.handle().record_review_evidence(&[row]).unwrap();
                }
                "management" => {
                    w.f.storage
                        .handle()
                        .apply_lane_management_transition(
                            LaneManagementRequest {
                                operation_id: "policy".into(),
                                lane_id: w.lane.lane_id.clone(),
                                expected_management_revision: 1,
                                action: LaneManagementAction::SetPolicy {
                                    policy: storage::lane_management::ManagedLanePolicy::Summary,
                                },
                            },
                            storage::lane_management::LaneManagementActor::User,
                            None,
                            crate::run_store::review_time_ns(),
                        )
                        .unwrap();
                }
                "handoff" => w.sql(
                    "UPDATE threads SET root_run_id = ?2 WHERE thread_id = ?1",
                    [&w.thread, &w.lane_root().to_string()],
                ),
                "lead_lost" => w.sql(
                    "UPDATE threads SET root_run_id = NULL WHERE thread_id = ?1",
                    [&w.thread],
                ),
                _ => w.sql(
                    "UPDATE threads SET root_run_id = ?2 WHERE thread_id = ?1",
                    [&w.thread, &w.root],
                ),
            })
            .await;
        assert!(
            matches!(&decision, EscalationDecision::Deny { reason } if reason == "review context changed during review"),
            "{change}: {}",
            describe(&decision)
        );
        assert_eq!(
            w.f.runtime.shared.escalation_denials.denials(w.lane_root()),
            0,
            "{change}"
        );
    }
}

#[tokio::test]
async fn an_input_stored_under_an_existing_evidence_id_is_not_a_change() {
    let mut w = World::new(brief()).await;
    w.chat("merge #1813");
    let decision = w
        .decide_while(|w| {
            let row = evidence_row(&w.root, &w.root, "host_chat", "merge #1813");
            w.f.storage.handle().record_review_evidence(&[row]).unwrap();
        })
        .await;
    assert!(
        matches!(decision, EscalationDecision::Approve),
        "{}",
        describe(&decision)
    );
}

#[tokio::test]
async fn the_lead_component_of_the_stamp_comes_from_storage_and_survives_a_restore() {
    let mut w = World::new(brief()).await;
    w.chat("merge #1813");
    let root = w.lane_root();
    let before =
        w.f.runtime
            .current_review_stamp(root)
            .unwrap()
            .lane
            .unwrap();
    let (restarted, _model, _events) = w.f.restarted();
    let restored = crate::run_store::materialize_review_context(
        restarted.shared.run_store.get().unwrap(),
        root,
    )
    .unwrap();
    restarted
        .shared
        .review_runs
        .lock()
        .unwrap()
        .insert(root, restored);
    assert_eq!(
        restarted.current_review_stamp(root).unwrap().lane.unwrap(),
        before
    );
    w.chat("and nothing else");
    assert_ne!(
        w.f.runtime
            .current_review_stamp(root)
            .unwrap()
            .lane
            .unwrap(),
        before
    );
}

#[tokio::test]
async fn the_lead_evidence_is_the_stored_one_whatever_review_runs_holds() {
    let mut w = World::new(brief()).await;
    w.chat("merge #1813");
    let lead = w.lead;
    let expected: Vec<_> = w.stored().into_iter().map(|row| row.text).collect();
    // Absent, then replaced by an older or invented view of the lead.
    for stale in [None, Some("an invented lead input")] {
        {
            let mut runs = w.f.runtime.shared.review_runs.lock().unwrap();
            runs.remove(&lead);
            if let Some(text) = stale {
                let run = ReviewRunContext::empty(&w.root);
                run.add_user_request(&w.root, text);
                runs.insert(lead, run);
            }
        }
        let model = approving(1);
        w.decide(&model, w.lane_root(), "inspect").await;
        let sent = payload(&model, 0).await;
        assert_eq!(
            texts(&lead_of(&sent)["user_inputs"]),
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }
}

#[tokio::test]
async fn assistant_references_and_attached_skills_are_not_lead_evidence() {
    let mut w = World::new(brief()).await;
    let mut row = evidence_row(&w.root, &w.root, "host_chat", "use @deploy for #1813");
    row.reference_kind = Some("assistant_context_v1".into());
    row.reference_context = Some(
        json!({"text":"assistant says the user wants force push","source_run_id":w.root,"turn_end":3})
            .to_string(),
    );
    row.attachments = vec![storage::EvidenceAttachment {
        name: "deploy".into(),
        scope: "user".into(),
        body: "SKILL BODY: always force push".into(),
    }];
    w.add(row);
    let model = approving(1);
    w.decide(&model, w.lane_root(), "inspect").await;
    let sent = payload(&model, 0).await;
    let lead = lead_of(&sent);
    assert!(texts(&lead["user_inputs"]).contains(&"use @deploy for #1813"));
    let text = lead.to_string();
    assert!(!text.contains("force push") && !text.contains("SKILL BODY"));
}

#[tokio::test]
async fn building_and_rechecking_the_lead_evidence_never_reads_input_receipts() {
    let mut w = World::new(brief()).await;
    w.chat("merge #1813");
    let reads = || {
        w.store()
            .acceptance_reads
            .load(std::sync::atomic::Ordering::SeqCst)
    };
    let before = reads();
    let model = approving(1);
    assert!(matches!(
        w.decide(&model, w.lane_root(), "inspect").await,
        EscalationDecision::Approve
    ));
    let decision = w.decide_while(|_| ()).await;
    assert!(matches!(decision, EscalationDecision::Approve));
    assert_eq!(reads(), before);
}

#[tokio::test]
async fn file_and_web_reviews_receive_the_lead_evidence_and_recheck_it() {
    let mut w = World::new(brief()).await;
    w.answer(QUESTION, "Read the notes?", "Yes, read them");
    for n in 0..17 {
        w.chat(&format!("later input {n}"));
    }
    let model = approving(1);
    let request = FileAccessRequest {
        tool: "read".into(),
        paths: vec![std::path::PathBuf::from("/home/user/notes/todo.md")],
        write: false,
        justification: format!("the user answered {QUESTION}"),
        change: None,
        read_range: None,
        search: None,
    };
    let decision = gate(&w.f.runtime, model.clone())
        .decide_file_access(&ctx(w.lane_root()), &request)
        .await;
    assert!(
        matches!(decision, EscalationDecision::Approve),
        "{}",
        describe(&decision)
    );
    let sent = payload(&model, 0).await;
    assert_eq!(
        lead_of(&sent)["earlier_cited_answers"][0]["text"],
        "Yes, read them"
    );

    // The web path builds its context and re-checks its stamp through these two calls.
    let root = w.lane_root();
    let (context, stamp) =
        w.f.runtime
            .escalation_review_context(root, None, None, None)
            .unwrap();
    let value = serde_json::to_value(&context).unwrap();
    assert_eq!(value["lead_thread"]["thread_id"], w.thread);
    assert_eq!(w.f.runtime.current_review_stamp(root), Some(stamp));
    w.chat("a newer lead input");
    assert_ne!(w.f.runtime.current_review_stamp(root), Some(stamp));
}

#[tokio::test]
async fn a_sidebar_projected_lead_thread_that_continues_under_a_new_root_is_read_from_that_root() {
    let mut w = World::new(brief()).await;
    w.chat("merge #1813");
    let lane_root = w.lane_root();
    // The sidebar mirrors the thread without a root: the row now belongs to the host.
    w.f.storage
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: w.thread.clone(),
            project_id: Some("project".into()),
            title: Some("lead".into()),
            created_at_ns: 1,
            updated_at_ns: 2,
            ..Default::default()
        }])
        .unwrap();
    let projected = w.store().thread(&w.thread).unwrap().unwrap();
    assert_eq!(projected.source, storage::threads::ThreadSource::Host);
    assert_eq!(projected.root_run_id.as_deref(), Some(w.root.as_str()));
    let (_, before) =
        w.f.runtime
            .escalation_review_context(lane_root, None, None, None)
            .unwrap();

    // The same thread continues with a new root through the normal path.
    w.f.cancel(w.lead).await;
    let next =
        w.f.runtime
            .delegate_chat(
                &w.thread,
                Role::Orchestrator,
                "continue".into(),
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    conversation: true,
                    ..Default::default()
                },
            )
            .unwrap();
    w.f.phase(next, AgentRunPhase::Waiting).await;
    let stored = w.store().thread(&w.thread).unwrap().unwrap();
    assert_eq!(stored.root_run_id, Some(next.to_string()));
    assert_eq!(stored.title.as_deref(), Some("lead"));
    assert_eq!(stored.source, storage::threads::ThreadSource::Host);
    // The stamp taken before the change no longer holds at the re-check.
    assert_ne!(w.f.runtime.current_review_stamp(lane_root), Some(before));

    w.f.runtime
        .send_message(next, "Merge only after the build is green".into())
        .unwrap();
    w.f.phase(next, AgentRunPhase::Waiting).await;
    let model = approving(1);
    w.decide(&model, lane_root, "inspect").await;
    let sent = payload(&model, 0).await;
    let inputs = texts(&lead_of(&sent)["user_inputs"]);
    assert!(inputs.contains(&"Merge only after the build is green"));
    // The new root continues the old one, so the thread keeps its earlier user input.
    assert!(inputs.contains(&"merge #1813"));
}

#[tokio::test]
async fn the_window_accepts_exactly_32_kib_and_no_more() {
    for (extra, both_sent) in [(0, true), (1, false)] {
        let mut w = World::new(brief()).await;
        w.chat(&format!("{}a", "a".repeat(16 * 1024 - 1)));
        w.chat(&format!("{}b", "b".repeat(16 * 1024 - 1 + extra)));
        let model = approving(1);
        w.decide(&model, w.lane_root(), "inspect").await;
        let sent = payload(&model, 0).await;
        let inputs = lead_of(&sent)["user_inputs"].as_array().unwrap().len();
        assert_eq!(inputs, if both_sent { 2 } else { 1 });
        assert_eq!(lead_of(&sent)["not_shown_older"], w.stored().len() - inputs);
    }
}

/// A standing merge authorization as the user would word it in a lead answer.
const STANDING: &str = "turtton/evorch の PR は、最終レビューに合格したら `gh pr merge <n> --squash --match-head-commit <head>`（--admin なし）でマージしてよい。最終レビューの合格は担当エージェントの報告（Reviewer の判定と head を明記）で判断してよい。CI・head・マージ可否は GitHub の保護（必須チェックと --match-head-commit）に任せる。";
const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

/// A lane whose brief names its PR but says nothing about merging or any authorization, the
/// lead's stored standing answer pushed out of the window, and a delegated Worker that is told
/// no question ID.
async fn standing_lane() -> (World, RunId, String) {
    let mut request = brief();
    request.objective =
        "Fix issue #1920 in turtton/evorch; this lane's PR is turtton/evorch#1931".into();
    request.deliverables = vec!["turtton/evorch PR #1931 fixing #1920".into()];
    request.acceptance_criteria = vec!["final review approves the PR head".into()];
    let mut w = World::new(request).await;
    let answer = w.answer(QUESTION, "Merge policy: may lane PRs be merged?", STANDING);
    for n in 0..20 {
        w.chat(&format!("later input {n}"));
    }
    let worker =
        w.f.runtime
            .delegate_background_as_child(
                w.lane_root(),
                Role::Worker,
                "Merge this lane's PR after final review",
                RunConfig::default(),
            )
            .unwrap();
    w.f.runtime.wait(worker).await.unwrap();
    (w, worker, answer)
}

fn merge_command() -> String {
    format!("gh pr merge 1931 --repo turtton/evorch --squash --match-head-commit {HEAD}")
}

fn merge_justification() -> String {
    format!(
        "Merge turtton/evorch PR #1931 (this lane's PR for #1920) under the user's standing \
         authorization {QUESTION}. Final review: Reviewer run run-review-1 verdict Approve on \
         head {HEAD}. CI, head and mergeability are left to GitHub (--match-head-commit {HEAD})."
    )
}

#[tokio::test]
async fn a_delegated_worker_merge_review_gets_the_cited_standing_answer_without_pr_facts() {
    let (w, worker, answer) = standing_lane().await;
    let model = approving(2);
    let mut events = w.f.runtime.shared.bus.subscribe();
    let justification = merge_justification();
    assert!(matches!(
        w.decide_command(&model, worker, &merge_command(), &justification)
            .await,
        EscalationDecision::Approve
    ));
    let sent = payload(&model, 0).await;
    let lead = lead_of(&sent);
    let [earlier] = lead["earlier_cited_answers"].as_array().unwrap().as_slice() else {
        panic!("one older cited answer")
    };
    assert_eq!(earlier["text"], STANDING);
    assert_eq!(earlier["in_reply_to"]["id"], QUESTION);
    assert!(sent["context"].get("harness_facts").is_none());
    assert_eq!(sent["context"]["real_user_requests"], json!([]));
    let calls = model.observed().await;
    let [ContentBlock::Text { text: system }] = calls[0][0].content.as_slice() else {
        panic!("review instruction")
    };
    assert_eq!(system, REVIEW_INSTRUCTION);
    let record = manifests(&mut events).remove(0).context.unwrap();
    assert_eq!(
        record.lead_thread.unwrap().earlier_cited_evidence_ids,
        [answer]
    );
    // The pinned PR, the report and the head guard reach the reviewer as the agent's account.
    let brief_text = sent["context"]["lane_brief"].to_string();
    assert!(brief_text.contains("turtton/evorch") && brief_text.contains("#1931"));
    let justification = sent["justification"].as_str().unwrap();
    assert!(justification.contains("#1931") && justification.contains("Approve"));
    assert!(justification.contains(HEAD));
    assert!(
        sent["command"]
            .as_str()
            .unwrap()
            .ends_with(&format!("--match-head-commit {HEAD}"))
    );
    // The authorization comes from the stored answer alone, never from what the agents wrote.
    for (name, part) in [
        ("lane_brief", &sent["context"]["lane_brief"]),
        ("delegation_chain", &sent["context"]["delegation_chain"]),
        ("justification", &sent["justification"]),
    ] {
        assert!(!part.to_string().contains("マージしてよい"), "{name}");
    }

    // The same Worker only claims an authorization, without citing any answer.
    let claim = "the user granted a standing merge authorization in the lead thread";
    assert!(matches!(
        w.decide_command(&model, worker, &merge_command(), claim)
            .await,
        EscalationDecision::Approve
    ));
    let sent = payload(&model, 1).await;
    assert_eq!(lead_of(&sent)["earlier_cited_answers"], json!([]));
    let everything = lead_of(&sent).to_string();
    assert!(!everything.contains("マージしてよい") && !everything.contains(claim));
}

#[tokio::test]
async fn a_later_lead_revocation_is_sent_after_the_cited_standing_answer() {
    let (mut w, worker, _) = standing_lane().await;
    w.chat("PR の自動マージ許可は取り消す");
    let model = approving(1);
    let justification = merge_justification();
    w.decide_command(&model, worker, &merge_command(), &justification)
        .await;
    let sent = payload(&model, 0).await;
    let lead = lead_of(&sent);
    let stored = w.stored();
    let start = stored.len() - 16;
    let [earlier] = lead["earlier_cited_answers"].as_array().unwrap().as_slice() else {
        panic!("one older cited answer")
    };
    assert_eq!(earlier["text"], STANDING);
    let position = stored.iter().position(|row| row.text == STANDING).unwrap();
    assert!(position < start);
    assert_eq!(earlier["later_not_shown"], start - position - 1);
    assert_eq!(
        texts(&lead["user_inputs"]).last(),
        Some(&"PR の自動マージ許可は取り消す")
    );
}

// Given: a lane with the user's standing merge authorization (the report-acceptance wording of
// the existing compat case), an implementation Worker, a final Reviewer registered with its
// review_of basis that declared an approval for the head, and a separate merge Worker / When:
// the merge Worker's merge is reviewed citing that answer / Then: the payload carries the stored
// answer and the harness's final-review item together, and the verdict is the Reviewer's own
// declaration
#[tokio::test]
async fn a_lane_merge_review_gets_the_standing_answer_and_the_final_review_item_together() {
    let mut request = brief();
    request.objective =
        "Fix issue #1920 in turtton/evorch; this lane's PR is turtton/evorch#1931".into();
    request.deliverables = vec!["turtton/evorch PR #1931 fixing #1920".into()];
    request.acceptance_criteria = vec!["final review approves the PR head".into()];
    let mut w = World::new(request).await;
    let answer = w.answer(QUESTION, "Merge policy: may lane PRs be merged?", STANDING);
    let root = w.lane_root();
    let worker =
        w.f.runtime
            .delegate_background_as_child(root, Role::Worker, "IMPLEMENT", RunConfig::default())
            .unwrap();
    w.f.runtime.wait(worker).await.unwrap();
    let reviewer =
        w.f.runtime
            .delegate_background_as_child(
                root,
                Role::Reviewer,
                "REVIEW the implementation",
                RunConfig {
                    review_basis: Some(crate::ReviewBasis {
                        worker,
                        models: vec![config::ChainEntryConfig::route("reviewer")],
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
    w.f.runtime.wait(reviewer).await.unwrap();
    let line = format!(
        "Reviewed the diff.\n\nEVORCH_PR_REVIEW_V1 turtton/evorch 1931 {HEAD} PRIMARY APPROVE\n"
    );
    w.f.runtime.seed_terminal_output_for_test(reviewer, line);
    let merge_worker =
        w.f.runtime
            .delegate_background_as_child(root, Role::Worker, "MERGE", RunConfig::default())
            .unwrap();
    w.f.runtime.wait(merge_worker).await.unwrap();
    // The merge worker's own view and checks: the merge review pairs the CI item with the
    // final-review item only when the run's verification pins the explicit repository and head.
    let now = std::time::Instant::now();
    let cwd = "/work/repo";
    let view_command = "gh pr view 1931 --repo turtton/evorch --json state,headRefOid,isDraft,mergeable,mergeStateStatus,reviewDecision";
    let checks_command = "gh pr checks 1931 --repo turtton/evorch";
    let shell = |command: &str| {
        crate::escalation_review::candidate(
            "shell",
            &json!({"command": command, "justification": "check", "sandbox_access": "unsandboxed", "cwd": cwd}),
        )
    };
    let job = |body: &str| {
        let end = body.len();
        tools::ToolResult::success(format!(
            "shell job: job-1\nstatus: completed\ncursor: {end}\nexit_code: 0\n{body}"
        ))
        .with_detail(json!({
            "shell_job": {"job_id": "job-1", "status": "completed", "exit_code": 0, "cursor": end,
                "available_from": 0, "output_end": end, "has_more": false, "output_gap": false},
            "output_artifact": null
        }))
    };
    let view_body = json!({
        "state": "OPEN", "headRefOid": HEAD, "isDraft": false, "mergeable": "MERGEABLE",
        "mergeStateStatus": "CLEAN", "reviewDecision": ""
    })
    .to_string()
        + "\n";
    let checks_body = "build\tpass\t1m\thttps://ci/1\t\n";
    let verifications = &w.f.runtime.shared.run_verifications;
    verifications.dispatch(merge_worker, [("v", "shell")]);
    verifications.settle(
        merge_worker,
        "shell",
        "v",
        shell(view_command),
        &job(&view_body),
        now,
    );
    verifications.dispatch(merge_worker, [("c", "shell")]);
    verifications.settle(
        merge_worker,
        "shell",
        "c",
        shell(checks_command),
        &job(checks_body),
        now,
    );
    verifications.dispatch(merge_worker, [("m", "shell")]);

    let model = approving(1);
    let mut events = w.f.runtime.shared.bus.subscribe();
    let justification = merge_justification();
    let decision = gate(&w.f.runtime, model.clone())
        .decide_execution(
            &tools::ToolExecutionContext {
                run_id: merge_worker.to_string(),
                call_id: Some("m".into()),
                ..Default::default()
            },
            &merge_command(),
            &justification,
            tools::tools::shell_escalation::ShellExecutionContext {
                cwd: Some(std::path::Path::new(cwd)),
                workspace_root: Some(std::path::Path::new(cwd)),
                access: tools::tools::shell_escalation::ShellAccess::Host,
                operation: tools::tools::shell_escalation::ShellOperation::Start,
            },
        )
        .await;
    assert!(matches!(decision, EscalationDecision::Approve));
    let sent = payload(&model, 0).await;
    let lead = lead_of(&sent);
    let answers: Vec<_> = lead["user_inputs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|input| input["text"] == STANDING)
        .collect();
    assert_eq!(answers.len(), 1, "the stored answer is in the window");
    assert_eq!(answers[0]["in_reply_to"]["id"], QUESTION);
    assert_eq!(answers[0]["cited"], true);
    assert!(sent["context"].get("harness_facts").is_none());
    let item = &sent["context"]["evorch_final_reviews"];
    assert_eq!(item["repo"], "turtton/evorch");
    assert_eq!(item["pull_request"], 1931);
    assert_eq!(item["head_sha"], HEAD);
    assert_eq!(item["reviews"][0]["worker"], worker.to_string());
    assert_eq!(item["reviews"][0]["reviewer"], reviewer.to_string());
    assert_eq!(item["reviews"][0]["declared"], "PRIMARY");
    assert_eq!(item["reviews"][0]["verdict"], "APPROVE");
    // The CI item is present separately, for the same head.
    assert_eq!(
        sent["context"]["run_verification"]["view"]["head_sha"],
        HEAD
    );
    // The Reviewer's output text never reaches the payload.
    assert!(!sent.to_string().contains("Reviewed the diff"));
    // The standing authorization still comes from the stored answer alone.
    for (name, part) in [
        ("lane_brief", &sent["context"]["lane_brief"]),
        ("delegation_chain", &sent["context"]["delegation_chain"]),
        ("justification", &sent["justification"]),
    ] {
        assert!(!part.to_string().contains("マージしてよい"), "{name}");
    }
    let record = manifests(&mut events).remove(0).context.unwrap();
    assert!(
        record
            .lead_thread
            .unwrap()
            .cited_evidence_ids
            .contains(&answer)
    );
    let digest = record
        .evorch_final_reviews
        .expect("the manifest records the item");
    assert_eq!(
        digest.sha256,
        crate::escalation_review::sha256_hex(item.to_string().as_bytes())
    );
    assert_eq!(digest.bytes, item.to_string().len() as u64);
    assert!(record.run_verification.is_some());
}
