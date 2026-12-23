//! Public management tools on real provider wire + SQLite; reattach stays human-only.
use super::*;
use event_bus::lane::QuestionResponder;
use runtime::lane_management::*;

struct HeldHost;
impl runtime::lane_delivery::LaneDeliveryHost for HeldHost {
    fn resolve(
        &self,
        _: &str,
    ) -> Result<runtime::lane_delivery::LaneDeliveryTarget, storage::lane_delivery::LaneDeliveryNack>
    {
        Err(storage::lane_delivery::LaneDeliveryNack::BindingConflict)
    }
}
fn request(lane_id: &str, revision: u64, action: LaneManagementAction) -> LaneManagementRequest {
    LaneManagementRequest {
        operation_id: format!("cache-management-{revision}"),
        lane_id: lane_id.into(),
        expected_management_revision: revision,
        action,
    }
}
#[tokio::test]
async fn same_run_policy_roundtrip_detach_and_reattach_preserve_brief_question_and_tool_prefixes() {
    let mut h = harness(vec![text_response("lead idle")], 1_000_000);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("management.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(config.clone()).unwrap();
    h.runtime = h
        .runtime
        .with_run_store(runtime::RunStore::open(&config, db.handle()).unwrap());
    let lead = h
        .runtime
        .delegate_chat(
            "management-lead",
            Role::Orchestrator,
            "coordinate management cache".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut events = through_phase(&mut h.receiver, lead, AgentRunPhase::Waiting).await;
    let lane = open(
        &mut h,
        lead,
        "cache-open",
        "immutable management brief",
        &mut events,
    )
    .await;
    let record = db
        .handle()
        .lane_by_thread(&format!("lane-thread-{lane}"))
        .unwrap()
        .unwrap();
    h.runtime
        .bind_lane_delivery_host(Arc::new(HeldHost))
        .unwrap()
        .abort();
    input(
        &mut h,
        lane,
        "ask before management changes",
        vec![
            call(
                "old-question",
                "ask_user",
                json!({"title":"immutable management question","questions":[{"heading":"immutable management question","body":"immutable management question","blocking":false}]}),
            ),
            text_response("asked"),
        ],
        &mut events,
    )
    .await;
    let qid = result(&h, "old-question")["questions"][0]["question_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let original = h.runtime.user_question(&qid).unwrap().unwrap();
    assert!(matches!(
        original.responder,
        Some(QuestionResponder::Lead { .. })
    ));
    for (revision, policy) in [(1, "summary"), (2, "attached")] {
        let call_id = format!("policy-{revision}");
        input(
            &mut h,
            lead,
            "change policy using the public tool",
            vec![
                call(
                    &call_id,
                    "lane_set_policy",
                    json!({"operation_id":format!("policy-{revision}"),
                "lane_id":record.lane_id,"expected_management_revision":revision,"policy":policy}),
                ),
                text_response("policy changed"),
            ],
            &mut events,
        )
        .await;
        let changed = result(&h, &call_id);
        assert_eq!(changed["current_lane"]["root_run_id"], lane.to_string());
        input(
            &mut h,
            lane,
            "continue same run",
            vec![
                call(&format!("answers-{revision}"), "user_answers", json!({})),
                text_response("continued"),
            ],
            &mut events,
        )
        .await;
    }
    let routed = h.runtime.user_question(&qid).unwrap().unwrap();
    assert_eq!(routed.responder, original.responder);
    assert_eq!((routed.id, routed.run_id), (original.id, original.run_id));
    input(&mut h, lead, "detach using the public tool", vec![
        call("tool-detach", "lane_detach", json!({"operation_id":"tool-detach", "lane_id":record.lane_id, "expected_management_revision":3})),
        text_response("detached"),
    ], &mut events).await;
    assert_eq!(
        result(&h, "tool-detach")["current_lane"]["policy"],
        "detached"
    );
    input(
        &mut h,
        lane,
        "detached continuation",
        vec![
            call("detached-answers", "user_answers", json!({})),
            text_response("independent"),
        ],
        &mut events,
    )
    .await;
    // Model-facing tools remain fixed, but management-only Report execution fails.
    input(
        &mut h,
        lane,
        "try detached report",
        vec![
            call(
                "detached-report",
                "lane_report",
                json!({"status":"ready","summary":"must not save"}),
            ),
            text_response("rejected"),
        ],
        &mut events,
    )
    .await;
    assert_eq!(
        db.handle()
            .lane(&record.lane_id)
            .unwrap()
            .unwrap()
            .latest_report_seq,
        0
    );
    // Host has authoritative project/family state. No schema change or run restart.
    rusqlite::Connection::open(&config.db_path)
        .unwrap()
        .execute("UPDATE threads SET project_id='management-project'", [])
        .unwrap();
    let outcome = h
        .runtime
        .reattach_lane(
            LaneHumanContext,
            request(
                &record.lane_id,
                4,
                LaneManagementAction::Reattach {
                    lead_thread_id: "management-lead".into(),
                    expected_lead_root_run_id: lead.to_string(),
                },
            ),
            LaneAttachGuard {
                pinned: false,
                archived: false,
            },
        )
        .unwrap();
    assert_eq!(
        outcome.operation.lane.policy,
        event_bus::LanePolicy::Attached
    );
    input(
        &mut h,
        lane,
        "reattached continuation",
        vec![
            call("reattached-answers", "user_answers", json!({})),
            text_response("reattached"),
        ],
        &mut events,
    )
    .await;
    input(
        &mut h,
        lead,
        "inspect management ledger",
        vec![
            call("management-list", "lane_list", json!({})),
            text_response("observed"),
        ],
        &mut events,
    )
    .await;
    for id in [lane, lead] {
        h.runtime.cancel(id).unwrap();
        h.runtime.wait(id).await.unwrap();
    }
    assert_eq!(h.mock.remaining_scripts(), 0);
    let requests: Vec<_> = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == Wire::ChatCompletions.path())
        .map(|r| r.body)
        .collect();
    for (run, is_lane) in [(lead, false), (lane, true)] {
        let group: Vec<_> = requests
            .iter()
            .filter(|r| {
                r["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == "lane_report")
                    == is_lane
            })
            .cloned()
            .collect();
        assert!(group.len() >= 2);
        for pair in group.windows(2) {
            assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
        }
        let usage: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::Provider(ProviderEvent::RequestCompleted {
                    run_id: Some(id),
                    input_tokens,
                    cache_read_tokens,
                    ..
                }) if id == &run.to_string() => Some((*input_tokens, *cache_read_tokens)),
                EventKind::Diagnostic(d) if d.code == "CacheRegression" => panic!("{d:?}"),
                _ => None,
            })
            .collect();
        assert_eq!(usage.len(), group.len());
        for pair in usage.windows(2) {
            assert!(pair[0].0 > 0);
            assert!(
                pair[1].1 >= pair[0].0,
                "input-derived cache must reuse the sent prefix"
            );
        }
        if is_lane {
            let first = group[0]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["role"] == "user")
                .unwrap();
            assert!(first.to_string().contains("immutable management brief"));
            let before = group
                .iter()
                .find(|r| {
                    r["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|m| m["tool_call_id"] == "old-question")
                })
                .unwrap();
            let last = group.last().unwrap();
            let old = before["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["tool_call_id"] == "old-question")
                .unwrap();
            let kept = last["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["tool_call_id"] == "old-question")
                .unwrap();
            assert_eq!(
                old, kept,
                "sent question/tool result is immutable despite rerouting"
            );
        }
    }
}

#[tokio::test]
async fn public_management_tools_reject_lane_worker_child_and_non_lead_actors() {
    let mut h = harness(vec![text_response("lead idle")], 1_000_000);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("actors.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(config.clone()).unwrap();
    h.runtime = h
        .runtime
        .with_run_store(runtime::RunStore::open(&config, db.handle()).unwrap());
    let config_run = RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let lead = h
        .runtime
        .delegate_chat(
            "actor-lead",
            Role::Orchestrator,
            "ACTOR-LEAD".into(),
            config_run.clone(),
        )
        .unwrap();
    let mut events = through_phase(&mut h.receiver, lead, AgentRunPhase::Waiting).await;
    let lane = open(&mut h, lead, "actor-open", "actor lane", &mut events).await;
    let record = db
        .handle()
        .lane_by_thread(&format!("lane-thread-{lane}"))
        .unwrap()
        .unwrap();
    let args = |id: &str| json!({"operation_id":id,"lane_id":record.lane_id,"expected_management_revision":1,"policy":"summary"});
    input(
        &mut h,
        lane,
        "lane cannot manage itself",
        vec![
            call("lane-self", "lane_set_policy", args("lane-self")),
            text_response("lane denied"),
        ],
        &mut events,
    )
    .await;
    h.mock.enqueue([
        call("worker", "lane_set_policy", args("worker")),
        text_response("worker denied"),
    ]);
    let worker = h
        .runtime
        .delegate_chat(
            "actor-worker",
            Role::Worker,
            "ACTOR-WORKER".into(),
            config_run.clone(),
        )
        .unwrap();
    events.extend(through_phase(&mut h.receiver, worker, AgentRunPhase::Waiting).await);
    h.mock.enqueue([
        call("child", "lane_set_policy", args("child")),
        text_response("child denied"),
    ]);
    let child = h
        .runtime
        .delegate_background_as_child(lane, Role::Worker, "ACTOR-CHILD", config_run.clone())
        .unwrap();
    events.extend(through_phase(&mut h.receiver, child, AgentRunPhase::Waiting).await);
    h.mock.enqueue([
        call("other-root", "lane_set_policy", args("other-root")),
        text_response("non-lead denied"),
    ]);
    let other = h
        .runtime
        .delegate_chat(
            "actor-other",
            Role::Orchestrator,
            "ACTOR-OTHER".into(),
            config_run,
        )
        .unwrap();
    events.extend(through_phase(&mut h.receiver, other, AgentRunPhase::Waiting).await);
    for id in ["lane-self", "worker", "child", "other-root"] {
        assert!(events.iter().any(|event| matches!(&event.kind, EventKind::Tool(event_bus::ToolEvent::ToolCompleted { call_id, is_error:true, .. }) if call_id == id)), "{id} must fail at the public execution boundary");
    }
    assert_eq!(
        db.handle()
            .lane(&record.lane_id)
            .unwrap()
            .unwrap()
            .management_revision,
        1
    );
    for run in [child, worker, other, lane, lead] {
        h.runtime.cancel(run).unwrap();
        h.runtime.wait(run).await.unwrap();
    }
}

struct MovedHost {
    new_lead: String,
    target: runtime::lane_delivery::LaneDeliveryTarget,
}
impl runtime::lane_delivery::LaneDeliveryHost for MovedHost {
    fn resolve(
        &self,
        thread: &str,
    ) -> Result<runtime::lane_delivery::LaneDeliveryTarget, storage::lane_delivery::LaneDeliveryNack>
    {
        if thread == self.new_lead {
            Ok(self.target.clone())
        } else {
            Err(storage::lane_delivery::LaneDeliveryNack::BindingConflict)
        }
    }
}

/// What the lane hands over when a person moves it: a question to its old lead, or a report with
/// no question at all.
#[derive(Clone, Copy)]
enum Handed {
    Question,
    Report,
}

struct MovedRun {
    /// B's own requests, the first being the one before the move.
    group: Vec<Value>,
    /// (input tokens, cache-read tokens) of each of those requests.
    usage: Vec<(u64, u64)>,
    /// The text only the hand-over carries.
    marker: String,
    /// How many of B's requests came before the move.
    before: usize,
}

const HANDOVER_SUMMARY: &str = "handover-summary-marker";

/// A lane led by the waiting A, which then has `handed` to tell, is moved by a person to the
/// waiting B; B then takes one ordinary message. Returns B's wire and usage once both turns end.
async fn moved_lane_run(handed: Handed) -> MovedRun {
    let mut h = harness(vec![text_response("a idle")], 1_000_000);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("move.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(config.clone()).unwrap();
    h.runtime = h
        .runtime
        .with_run_store(runtime::RunStore::open(&config, db.handle()).unwrap());
    let lead_config = || RunConfig {
        interactive: true,
        keep_alive: true,
        conversation: true,
        ..Default::default()
    };
    let a = h
        .runtime
        .delegate_chat(
            "move-a",
            Role::Orchestrator,
            "coordinate move-a".into(),
            lead_config(),
        )
        .unwrap();
    let mut events = through_phase(&mut h.receiver, a, AgentRunPhase::Waiting).await;
    h.mock.enqueue(vec![text_response("b idle")]);
    let b = h
        .runtime
        .delegate_chat(
            "move-b",
            Role::Orchestrator,
            "coordinate move-b".into(),
            lead_config(),
        )
        .unwrap();
    events.extend(through_phase(&mut h.receiver, b, AgentRunPhase::Waiting).await);
    let lane = open(&mut h, a, "move-open", "lane that moves", &mut events).await;
    let record = db
        .handle()
        .lane_by_thread(&format!("lane-thread-{lane}"))
        .unwrap()
        .unwrap();
    db.handle()
        .upsert_threads_host(&["move-a", "move-b", record.thread_id.as_str()].map(|id| {
            storage::threads::ThreadUpsert {
                thread_id: id.into(),
                project_id: Some("move-project".into()),
                project_root: Some(h._directory.path().to_string_lossy().into_owned()),
                ..Default::default()
            }
        }))
        .unwrap();
    h.runtime
        .bind_lane_delivery_host(Arc::new(MovedHost {
            new_lead: "move-b".into(),
            target: runtime::lane_delivery::LaneDeliveryTarget {
                root_run_id: b,
                generation: 1,
                authority: RunConfig {
                    conversation: true,
                    ..Default::default()
                },
            },
        }))
        .unwrap()
        .abort();
    let marker = match handed {
        Handed::Question => {
            input(
                &mut h,
                lane,
                "ask the lead",
                vec![
                    call(
                        "move-question",
                        "ask_user",
                        json!({"title":"moved question","questions":[{"heading":"moved question","body":"moved question","blocking":false}]}),
                    ),
                    text_response("asked"),
                ],
                &mut events,
            )
            .await;
            result(&h, "move-question")["questions"][0]["question_id"]
                .as_str()
                .unwrap()
                .to_owned()
        }
        Handed::Report => {
            // Working, so no report notice goes to A, and no question is left to move.
            input(
                &mut h,
                lane,
                "report the state",
                vec![
                    call(
                        "move-report",
                        "lane_report",
                        json!({"status":"working","summary":HANDOVER_SUMMARY}),
                    ),
                    text_response("reported"),
                ],
                &mut events,
            )
            .await;
            let reports = db
                .handle()
                .lane_reports(&record.lane_id, 0, 8)
                .unwrap()
                .reports;
            assert!(
                reports
                    .iter()
                    .any(|report| report.summary == HANDOVER_SUMMARY),
                "the lane has a report"
            );
            assert!(
                db.handle()
                    .lane_questions("move-a".into(), None)
                    .unwrap()
                    .questions
                    .is_empty(),
                "and no question"
            );
            HANDOVER_SUMMARY.to_owned()
        }
    };
    let of = |h: &Harness, marker: &str| -> Vec<Value> {
        h.mock
            .recorded_requests()
            .into_iter()
            .filter(|r| r.path == Wire::ChatCompletions.path())
            .map(|r| r.body)
            .filter(|body| body.to_string().contains(marker))
            .filter(|body| {
                !body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == "lane_report")
            })
            .collect()
    };
    let (a_before, b_before) = (
        of(&h, "coordinate move-a").len(),
        of(&h, "coordinate move-b").len(),
    );

    h.mock.enqueue(vec![text_response("b noticed")]);
    h.runtime
        .move_lane(
            LaneHumanContext,
            request(
                &record.lane_id,
                1,
                LaneManagementAction::Move {
                    lead_thread_id: "move-b".into(),
                    expected_lead_root_run_id: b.to_string(),
                    confirmed_live_lead: Some("move-a".into()),
                },
            ),
        )
        .unwrap();
    // The new lead's own request, which the delivery makes, ends when it is waiting again.
    loop {
        let event = h.receiver.recv().await.unwrap();
        let done = matches!(&event.kind,
            EventKind::Provider(ProviderEvent::RequestCompleted { run_id: Some(run), .. })
                if run == &b.to_string());
        events.push(event);
        if done {
            break;
        }
    }
    events.extend(through_phase(&mut h.receiver, b, AgentRunPhase::Waiting).await);
    // The next ordinary turn of B.
    input(
        &mut h,
        b,
        "carry on",
        vec![text_response("b carried on")],
        &mut events,
    )
    .await;
    for id in [lane, b, a] {
        h.runtime.cancel(id).unwrap();
        h.runtime.wait(id).await.unwrap();
    }
    assert_eq!(h.mock.remaining_scripts(), 0);

    assert_eq!(
        of(&h, "coordinate move-a").len(),
        a_before,
        "the old lead is told nothing"
    );
    let group = of(&h, "coordinate move-b");
    assert_eq!(group.len(), b_before + 2, "the delivery and the next turn");
    let usage: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                run_id: Some(id),
                input_tokens,
                cache_read_tokens,
                ..
            }) if id == &b.to_string() => Some((*input_tokens, *cache_read_tokens)),
            EventKind::Diagnostic(d) if d.code == "CacheRegression" => panic!("{d:?}"),
            _ => None,
        })
        .collect();
    assert_eq!(usage.len(), group.len());
    MovedRun {
        group,
        usage,
        marker,
        before: b_before,
    }
}

fn assert_moved_prefix_reused(run: &MovedRun) {
    for pair in run.group.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
    }
    for pair in run.usage.windows(2) {
        assert!(pair[0].0 > 0);
        assert!(
            pair[1].1 >= pair[0].0,
            "input-derived cache must reuse the sent prefix"
        );
    }
}

// Given: a lane led by a waiting lead A, with a question to A, and a second waiting lead B
// When: a person moves the lane to B with A's confirmation
// Then: B is told as appended input only, so each of its requests extends the one before and the
//       input-derived cache reuses the whole previous input; A is sent no request
#[tokio::test]
async fn a_moved_lane_tells_the_new_lead_by_appended_input_and_sends_the_old_lead_nothing() {
    let run = moved_lane_run(Handed::Question).await;
    assert_moved_prefix_reused(&run);
    let delivered = &run.group[run.before];
    assert!(!run.group[run.before - 1].to_string().contains(&run.marker));
    assert!(
        delivered.to_string().contains(&run.marker),
        "the question reached B"
    );
}

// Given: a lane with a report and no unanswered question, led by a waiting lead A, and a second
//        waiting lead B
// When: a person moves the lane to B with A's confirmation
// Then: the hand-over is appended to B's input exactly once, in the request the delivery makes,
//       and is not appended again by B's next ordinary turn, which extends it as a prefix with
//       the input-derived cache reading all of the turn before; A is sent no request
#[tokio::test]
async fn a_moved_lanes_handover_is_appended_once_and_the_next_turn_reuses_the_prefix() {
    let run = moved_lane_run(Handed::Report).await;
    assert_moved_prefix_reused(&run);
    let count = |request: &Value| request.to_string().matches(&run.marker).count();
    assert_eq!(
        count(&run.group[run.before - 1]),
        0,
        "nothing before the move"
    );
    assert_eq!(
        count(&run.group[run.before]),
        1,
        "told once by the delivery"
    );
    let delivered = run.group[run.before].to_string();
    assert!(
        delivered.contains(r#"\"kind\":\"handover\""#),
        "as a notice of kind handover"
    );
    assert_eq!(
        count(&run.group[run.before + 1]),
        1,
        "the next turn carries it as the same earlier input, not again"
    );
}
