//! `ask_user` gained `refs` and `supersedes`, on the resident Claude Agent SDK backend: a
//! conversation root and the real root of a lane keep their SDK session, System and saved input
//! across a restart onto this build. Only the `ask_user` the model is shown changes, once, and the
//! question the previous build asked is not asked again. Planned handoff and cold boot are both
//! covered.
//!
//! The lane is created under a lead thread, and a delivery host is bound before the old call, so
//! the lane root's question is routed to that lead. The delivery is driven by hand and nothing is
//! delivered.
use super::{
    ask_user_refs_fixture as spec,
    delegate_plan_omit::{assert_live_holder, delegate_listed, saved_intent, system_from_wire},
    lane_report_refs::{lane_config, start_lane},
    module_fix_delegate_fixture::{self as fixture, Effective, swap_model::DelegateSwapModel},
    *,
};
use event_bus::lane::QuestionResponder;
use runtime::lane_delivery::{LaneDeliveryHost, LaneDeliveryTarget};
use runtime::{SystemPromptCatalog, quiesce::ResumeIntent};
use storage::lane_delivery::LaneDeliveryNack;

const FAMILY: Effective = Effective::Claude;
const LEAD: &str = "ask-user-refs-lead";

/// The delivery host of the lane's lead.
struct LeadHost(RunId);

impl LaneDeliveryHost for LeadHost {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        if thread != LEAD {
            return Err(LaneDeliveryNack::UnknownThread);
        }
        Ok(LaneDeliveryTarget {
            root_run_id: self.0,
            generation: 1,
            authority: run_config(),
        })
    }

    fn now_ns(&self) -> i64 {
        1_000
    }
}

fn bind_lead(runtime: &runtime::AgentRuntime) {
    runtime.lane_delivery_test_control(true, None);
    let host = Arc::new(LeadHost(runtime.reserve_run_id()));
    assert!(
        runtime.bind_lane_delivery_host(host).is_none(),
        "a manual drive starts no worker"
    );
}

/// `ask_user` as the successor sends it to the SDK backend.
fn successor() -> providers::ToolSpec {
    providers::ToolSpec {
        codex_nullable_closed_v1: true,
        ..spec::successor_unmarked()
    }
}

#[allow(
    clippy::ptr_arg,
    reason = "the shape of the restart fixture's catalog change"
)]
fn change_catalog(tools: &mut Vec<providers::ToolSpec>) {
    let ask = tools.iter_mut().find(|t| t.name == "ask_user").unwrap();
    assert_eq!(*ask, spec::predecessor_tool());
    *ask = successor();
}

/// The call the previous build makes. `call-tool` cannot carry an array, so it is the one call
/// of a batch.
fn legacy_prompt() -> String {
    let input = json!({"title": "Question of the previous build", "questions": [
        {"heading": "Scope", "body": "Which scope?", "blocking": false}
    ]});
    format!(
        "go [call-many:{}]",
        json!([{"name": "ask_user", "input": input}])
    )
}

/// The runtime the stopped build ran: its model is shown the previous build's `ask_user`.
async fn wrapped(instructions: Arc<SystemPromptCatalog>) -> Rig {
    Rig::start_observing_mcp_wrapped(
        |inner| DelegateSwapModel::wrap(inner, Some(Arc::new(spec::old_tools) as _)),
        instructions,
    )
    .await
    .with_storage()
}

/// The stored questions of `run`, and who the canonical route says answers each one.
fn stored(rig: &Rig, run: RunId) -> (Vec<event_bus::UserQuestion>, Vec<Option<QuestionResponder>>) {
    let db = storage::Database::open(&storage::StorageConfig {
        db_path: rig.dir.path().join("sdk-e2e.db"),
        ..Default::default()
    })
    .unwrap();
    let questions = db.user_questions_for_run(&run.to_string()).unwrap();
    let responders = questions
        .iter()
        .map(|question| {
            db.lane_question_routing(&question.id)
                .unwrap()
                .map(|routing| routing.responder)
        })
        .collect();
    (questions, responders)
}

/// The `ask_user` the model is shown on the wire.
fn ask_on_wire(wire: &[Value]) -> Value {
    wire.iter()
        .find(|tool| tool["name"] == "ask_user")
        .expect("the wire carries ask_user")
        .clone()
}

fn assert_predecessor(rig: &Rig, intent: &ResumeIntent) {
    let saved = &intent.provider_input.as_ref().unwrap().request.tools;
    let ask = saved.iter().find(|t| t.name == "ask_user").unwrap();
    assert_eq!(ask, &spec::predecessor_tool());
    assert!(
        intent
            .route_pins
            .iter()
            .any(|p| p.chain == "orchestrator" && p.profile == PROFILE && p.model == MODEL),
        "{:?}",
        intent.route_pins
    );
    let copy = rig.copy_of(intent.run_id).unwrap();
    let binding = binding_of(&copy);
    assert_eq!(
        binding["catalog_digest"],
        sdk::effective_catalog_digest(saved)
    );
    let lists = mcp_lists(&copy);
    assert!(!lists.is_empty());
    assert!(lists.iter().all(|list| *list == mcp_tools(saved)));
}

async fn ask_user_change(cold: bool, lane: bool) {
    let instructions = fixture::production_prompts(None);
    let role = Role::Orchestrator;
    // The SDK rig sets no compaction, so the host adds no compaction guidance.
    let system = if lane {
        fixture::expected_system_noted(
            &instructions,
            role,
            MODEL,
            None,
            FAMILY,
            fixture::LANE_ROOT_NOTE,
        )
    } else {
        fixture::expected_system(&instructions, role, MODEL, None, FAMILY)
    };
    let config = if lane {
        lane_config()
    } else {
        RunConfig {
            model_preference: None,
            ..run_config()
        }
    };
    let rig = wrapped(instructions.clone()).await;
    let mut events = rig.bus.subscribe();
    let mut old_audit = rig.bus.subscribe();
    // The root has answered one turn: the call is made by its next message.
    let (run, thread) = if lane {
        bind_lead(&rig.runtime);
        let started = start_lane(&rig, &mut events, LEAD).await;
        (started.run, started.thread)
    } else {
        let run = rig
            .runtime
            .delegate_chat(THREAD, role, "opening question".into(), config.clone())
            .unwrap();
        until_phase(&mut events, run, AgentRunPhase::Waiting).await;
        (run, THREAD.to_owned())
    };
    assert_eq!(rig.mock.requests().len(), 1);
    let responder = lane.then(|| QuestionResponder::Lead {
        thread_id: LEAD.into(),
    });
    let captured = std::cell::RefCell::new(None);
    let next_process = |rig: &Rig| {
        let process = rig.next_process_with_prompts(false, instructions.clone());
        let [intent]: [ResumeIntent; 1] = process
            .runtime
            .resume_intents()
            .unwrap()
            .try_into()
            .expect("one stored intent");
        assert_predecessor(rig, &intent);
        // The previous build's one group, before the successor sends anything.
        let (questions, responders) = stored(rig, run);
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert!(questions[0].is_pending());
        assert_eq!(responders, std::slice::from_ref(&responder));
        *captured.borrow_mut() = Some((intent.route_pins, questions));
        if lane {
            bind_lead(&process.runtime);
        }
        process
    };
    let mut restarted = if cold {
        turn_of(&rig, &mut events, run, &legacy_prompt()).await;
        turn_of(&rig, &mut events, run, "second question").await;
        let original = rig.mock.requests().last().unwrap().clone();
        assert_eq!(rig.mock.requests().len(), 4);
        let session =
            binding_of(&rig.copy_of(run).expect("the run has a copy"))["session_id"].clone();
        let opts = Cold {
            run_config: Some(config.clone()),
            consume_evidence: true,
            next_process: Some(&next_process),
            change: Some(&change_catalog),
            lane_thread: lane.then_some(thread.as_str()),
            ..Default::default()
        };
        let mut restarted = cold_boot_of(rig, run, original, session, opts, || {}).await;
        until_phase(&mut restarted.events, run, AgentRunPhase::Waiting).await;
        restarted
    } else {
        drop(events);
        planned_handoff_of(
            rig,
            Handoff {
                role,
                run_config: config.clone(),
                prompt: legacy_prompt(),
                changed: true,
                executed: 0,
                next_process: &next_process,
                change: &change_catalog,
                lane: Some(LaneRoot {
                    run,
                    thread: &thread,
                    lane_scope: lane,
                }),
            },
            Ack::Seen,
        )
        .await
    };
    assert!(restarted.boundary_applied);
    let evidence = restarted.catalog_evidence.as_ref().unwrap();
    assert_ne!(
        evidence.old_catalog_fingerprint,
        evidence.new_catalog_fingerprint
    );
    let (route_pins, asked) = captured.borrow().clone().unwrap();
    let process = &restarted.process;
    let copy = restarted.rig.copy_of(run).unwrap();
    turn(process, &mut restarted.events, run, "after the restart").await;
    let after = saved_intent(&process.runtime, run);
    turn(process, &mut restarted.events, run, "the next normal turn").await;
    let next = saved_intent(&process.runtime, run);
    for intent in [&after, &next] {
        assert_eq!(intent.route_pins, route_pins);
        assert_eq!(
            intent.provider_input.as_ref().unwrap().request.tools,
            restarted.new_tools
        );
    }
    let before_input = restarted.old_input.as_ref().unwrap();
    let after_input = after.provider_input.as_ref().unwrap();
    let next_input = next.provider_input.as_ref().unwrap();

    let all = restarted.rig.mock.requests();
    // The opening turn, the call and its result, the second question, then the two turns after
    // the restart.
    assert_eq!(all.len(), 6);
    let reply = |request: &Recorded| format!("Mock reply to message {}", request.message_count);
    // The saved input at three moments, independent of the wire: before the boundary, at it, and
    // at the next normal turn.
    assert_host_history_and_settings(
        run,
        [before_input, after_input, next_input],
        [&reply(&all[3]), &reply(&all[4])],
    );
    let (old_tools, new_tools) = (&before_input.request.tools, &after_input.request.tools);
    assert_eq!(
        old_tools,
        &spec::old_tools(new_tools),
        "only ask_user differs"
    );
    assert!(new_tools.contains(&successor()));
    assert_eq!(next_input.request.tools, *new_tools);

    for request in &all {
        assert_eq!(system_from_wire(request), system);
    }
    let (before, after, next) = (&all[3], &all[4], &all[5]);
    let other_tools = |tools: &[Value]| -> Vec<Value> {
        let mut tools = tools.to_vec();
        tools.retain(|tool| tool["name"] != "ask_user");
        tools
    };
    assert_eq!(
        ask_on_wire(&wire_tools(before)),
        delegate_listed(&spec::predecessor_tool())
    );
    for request in [after, next] {
        assert_eq!(
            ask_on_wire(&wire_tools(request)),
            delegate_listed(&successor())
        );
    }
    assert_eq!(
        other_tools(&wire_tools(before)),
        other_tools(&wire_tools(after)),
        "only ask_user differs"
    );
    for (previous, following) in [(before, after), (after, next)] {
        assert!(host_messages(following).starts_with(&host_messages(previous)));
        assert_eq!(pairing(previous), pairing(following));
    }
    assert!(reuses_previous_input(after, next));

    // One call, one stored group: the previous build dispatched it, this one did not.
    let calls = pairing(before);
    let [(call_id, result)] = calls.as_slice() else {
        panic!("one call: {calls:?}")
    };
    assert!(result.contains(&asked[0].group_id), "{result}");
    let (questions, responders) = stored(&restarted.rig, run);
    assert_eq!(questions, asked, "the previous build's rows");
    assert_eq!(responders, std::slice::from_ref(&responder));
    let (old_events, old_lag) = old_audit.drain_pending_snapshot_counting_lag();
    let (new_events, new_lag) = restarted.audit.drain_pending_snapshot_counting_lag();
    assert_eq!((old_lag, new_lag), (0, 0), "the audits missed events");
    let dispatched = |events: &[event_bus::Event]| {
        fixture::dispatch_count(events, &run.to_string(), "ask_user", call_id)
    };
    assert_eq!(dispatched(&old_events), 1);
    assert_eq!(dispatched(&new_events), 0);

    let (old_list, new_list) = (
        mcp_tools(&restarted.old_tools),
        mcp_tools(&restarted.new_tools),
    );
    let lists = mcp_lists(&copy);
    let changed = lists.iter().position(|list| *list == new_list).unwrap();
    assert!(changed > 0);
    assert!(lists[..changed].iter().all(|list| *list == old_list));
    assert!(lists[changed..].iter().all(|list| *list == new_list));
    let binding = binding_of(&copy);
    assert_eq!(binding["session_id"], restarted.session_before);
    assert_live_holder(&restarted);
    assert_eq!(
        binding["system_digest"],
        restarted.binding_before["system_digest"]
    );
    assert_eq!(
        binding["catalog_digest"],
        sdk::effective_catalog_digest(&restarted.new_tools)
    );
    assert_ne!(
        binding["catalog_digest"],
        restarted.binding_before["catalog_digest"]
    );
    assert_eq!(binding["transition"]["reasons"], json!([restarted.reason]));
    finish(restarted).await;
}

/// The SDK backend's calls are dispatched by the same agent loop, so a refused ref is named by
/// its position only there too.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_ref_of_an_sdk_call_is_named_by_position_only() {
    const SECRET: &str = "zzsecretzz";
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat_as(Role::Orchestrator, THREAD, "opening question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let input = json!({
        "title": "title",
        "questions": [{"heading": "Scope", "body": "Which scope?"}],
        "refs": [{"kind": "plan_task", "task_id": SECRET, "extra": SECRET}],
    });
    let prompt = format!(
        "go [call-many:{}]",
        json!([{"name": "ask_user", "input": input}])
    );
    turn_of(&rig, &mut events, run, &prompt).await;
    let request = rig.mock.requests().last().unwrap().clone();
    let result = request.tool_results.last().expect("the call has a result");
    assert!(result.is_error);
    assert!(
        result
            .text
            .contains("invalid arguments: ask_user input does not match the schema at refs[0]")
            && !result.text.contains(SECRET),
        "{}",
        result.text
    );
    assert!(stored(&rig, run).0.is_empty());
    rig.runtime.cancel(run).unwrap();
    rig.runtime.wait(run).await.unwrap();
    rig.settle().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_planned_handoff_of_a_conversation_root_onto_typed_question_refs_resumes_the_same_sdk_session()
 {
    ask_user_change(false, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cold_boot_of_a_conversation_root_onto_typed_question_refs_resumes_the_same_sdk_session()
{
    ask_user_change(true, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_planned_handoff_of_a_lane_root_onto_typed_question_refs_resumes_the_same_sdk_session() {
    ask_user_change(false, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cold_boot_of_a_lane_root_onto_typed_question_refs_resumes_the_same_sdk_session() {
    ask_user_change(true, true).await;
}
