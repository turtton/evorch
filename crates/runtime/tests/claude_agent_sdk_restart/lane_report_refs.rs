//! A lane root's `lane_report` changed (typed `artifact_refs` references, or a description that
//! counts sizes in UTF-8 bytes), on the resident Claude Agent SDK backend: the root of a lane the
//! previous build started keeps its SDK session, its System and its saved input across a restart
//! onto this build; only the `lane_report` the model is shown changes, once, and the `read` call
//! the previous build made is not made again.
//!
//! The run is the real root of a lane (`create_lane` and `recover_unstarted_lanes`), not a chat
//! with a lane scope: its recipe and the authority it is restored under are the lane's, and a cold
//! boot checks them against the lane's ledger. Planned handoff and cold boot are both covered.
//! The identity tests of `module_fix_delegate` prove the swapping wrapper itself changes nothing.
use super::{
    delegate_plan_omit::{assert_live_holder, delegate_listed, saved_intent, system_from_wire},
    lane_report_refs_fixture as spec,
    module_fix_delegate_fixture::{self as fixture, Effective, swap_model::DelegateSwapModel},
    *,
};
use runtime::{SystemPromptCatalog, quiesce::ResumeIntent};

const FAMILY: Effective = Effective::Claude;

/// What `lane_report` changed from the stopped build to this one.
#[derive(Clone, Copy)]
enum Change {
    /// String references became typed ones: schema and description.
    Refs,
    /// Only the description, which now counts sizes in UTF-8 bytes.
    Description,
}

impl Change {
    /// `lane_report` as the stopped build showed it to this backend.
    fn predecessor(self) -> providers::ToolSpec {
        match self {
            Self::Refs => spec::predecessor_tool(),
            Self::Description => providers::ToolSpec {
                codex_nullable_closed_v1: true,
                ..spec::previous_unmarked()
            },
        }
    }

    fn old_tools(self, successor: &[providers::ToolSpec]) -> Vec<providers::ToolSpec> {
        match self {
            Self::Refs => spec::old_tools(successor),
            Self::Description => spec::old_description_tools(successor),
        }
    }
}

/// The runtime the stopped build ran: with `swap`, its model is shown the previous build's
/// `lane_report`.
async fn wrapped(swap: Option<Change>, instructions: Arc<SystemPromptCatalog>) -> Rig {
    Rig::start_observing_mcp_wrapped(
        move |inner| {
            DelegateSwapModel::wrap(
                inner,
                swap.map(|change| {
                    Arc::new(move |tools: &[providers::ToolSpec]| change.old_tools(tools)) as _
                }),
            )
        },
        instructions,
    )
    .await
    .with_storage()
}

/// `lane_report` as the successor sends it to the SDK backend: the schema is a closed object with
/// optional properties, which is what the previous build's recorded definition is marked for too.
fn successor() -> providers::ToolSpec {
    providers::ToolSpec {
        codex_nullable_closed_v1: true,
        ..spec::successor_unmarked()
    }
}

/// The saved catalog of the stopped build, mapped to what the successor offers.
#[allow(
    clippy::ptr_arg,
    reason = "the shape of the restart fixture's catalog change"
)]
fn change_catalog(change: Change, tools: &mut Vec<providers::ToolSpec>) {
    let report = tools.iter_mut().find(|t| t.name == "lane_report").unwrap();
    assert_eq!(*report, change.predecessor());
    *report = successor();
}

/// The authority a lane root is restored under: its scope is the lane's, and its model is the
/// Orchestrator route's, as the lane started it.
pub(super) fn lane_config() -> RunConfig {
    RunConfig {
        model_preference: None,
        lane_scope: Some(event_bus::LaneScope::Lane),
        ..run_config()
    }
}

pub(super) struct Lane {
    pub(super) run: RunId,
    pub(super) id: String,
    pub(super) thread: String,
}

/// A lane in the rig's ledger, led by `origin_thread`, whose root the runtime starts the way it
/// recovers an unstarted lane; returns once the root has answered the brief.
pub(super) async fn start_lane(
    rig: &Rig,
    events: &mut event_bus::EventReceiver,
    origin_thread: &str,
) -> Lane {
    let handle = rig.db.as_ref().unwrap().handle();
    let run = rig.runtime.reserve_run_id();
    let (id, thread) = (format!("lane-{run}"), format!("lane-thread-{run}"));
    handle
        .create_lane(storage::lanes::NewLane {
            lane_id: id.clone(),
            thread_id: thread.clone(),
            origin_thread_id: origin_thread.into(),
            origin_run_id: "origin-run".into(),
            creation_key: "lane-report-refs".into(),
            brief: event_bus::lane::LaneBrief {
                objective: "Report with typed references".into(),
                acceptance_criteria: vec!["Answer the brief".into()],
                verification_requirements: Default::default(),
                inputs: vec![],
                deliverables: vec![],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: event_bus::lane::LanePolicy::Attached,
            },
            start_seed: json!({"run_id": run, "project_root": null}).to_string(),
            project_id: None,
            project_root: None,
            title: None,
            at_ns: 1,
        })
        .unwrap();
    assert_eq!(rig.runtime.recover_unstarted_lanes().unwrap(), [run]);
    until_phase(events, run, AgentRunPhase::Waiting).await;
    let ledger = handle.lane(&id).unwrap().unwrap();
    assert_eq!(
        ledger.root_run_id.as_deref(),
        Some(run.to_string().as_str())
    );
    assert!(ledger.generation > 0, "the lane's root has started");
    assert_eq!(rig.mock.requests().len(), 1, "the brief is one request");
    Lane { run, id, thread }
}

fn assert_predecessor(rig: &Rig, intent: &ResumeIntent, change: Change) {
    let saved = &intent.provider_input.as_ref().unwrap().request.tools;
    let report = saved.iter().find(|t| t.name == "lane_report").unwrap();
    assert_eq!(report, &change.predecessor());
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

/// The `lane_report` the model is shown on the wire.
fn report_on_wire(wire: &[Value]) -> Value {
    wire.iter()
        .find(|tool| tool["name"] == "lane_report")
        .expect("the wire carries lane_report")
        .clone()
}

/// `old` is the previous build's catalog and `new` the successor's: the recorded and the expected
/// `lane_report`, the same tools in the same order, and nothing else different.
fn assert_transition(change: Change, old: &[providers::ToolSpec], new: &[providers::ToolSpec]) {
    let find = |tools: &[providers::ToolSpec]| {
        tools
            .iter()
            .find(|tool| tool.name == "lane_report")
            .cloned()
            .expect("a lane root's catalog carries lane_report")
    };
    assert_eq!(
        find(old),
        change.predecessor(),
        "the previous lane_report is the recorded one"
    );
    assert_eq!(find(new), successor(), "the successor's lane_report");
    assert_ne!(find(old), find(new));
    if matches!(change, Change::Description) {
        let new_text = providers::ToolSpec {
            description: find(old).description,
            ..find(new)
        };
        assert_eq!(new_text, find(old), "only the description differs");
    }
    let names =
        |tools: &[providers::ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new), "the same tools in the same order");
    for (before, after) in old.iter().zip(new) {
        if before.name != "lane_report" {
            assert_eq!(before, after, "{} must not change", before.name);
        }
    }
}

async fn lane_report_change(cold: bool, kind: Change) {
    let instructions = fixture::production_prompts(None);
    let role = Role::Orchestrator;
    // The SDK rig sets no compaction, so the host adds no compaction guidance.
    let system = fixture::expected_system_noted(
        &instructions,
        role,
        MODEL,
        None,
        FAMILY,
        fixture::LANE_ROOT_NOTE,
    );
    let change = move |tools: &mut Vec<providers::ToolSpec>| change_catalog(kind, tools);
    let rig = wrapped(Some(kind), instructions.clone()).await;
    let mut events = rig.bus.subscribe();
    let lane = start_lane(&rig, &mut events, "origin-thread").await;
    let (run, thread) = (lane.run, lane.thread.as_str());
    let prompt = format!(r#"go [call-tool:{READ}:{{"path":"a.txt"}}]"#);
    let captured_pins = std::cell::RefCell::new(Vec::new());
    let next_process = |rig: &Rig| {
        let process = rig.next_process_with_prompts(false, instructions.clone());
        let [intent]: [ResumeIntent; 1] = process
            .runtime
            .resume_intents()
            .unwrap()
            .try_into()
            .expect("one stored intent");
        assert_predecessor(rig, &intent, kind);
        *captured_pins.borrow_mut() = intent.route_pins;
        process
    };
    let mut restarted = if cold {
        turn_of(&rig, &mut events, run, &prompt).await;
        turn_of(&rig, &mut events, run, "second question").await;
        let original = rig.mock.requests().last().unwrap().clone();
        assert_eq!(rig.mock.requests().len(), 4);
        assert_eq!(rig.executed.count(), 1);
        let session =
            binding_of(&rig.copy_of(run).expect("the run has a copy"))["session_id"].clone();
        let opts = Cold {
            run_config: Some(lane_config()),
            consume_evidence: true,
            next_process: Some(&next_process),
            change: Some(&change),
            lane_thread: Some(thread),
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
                run_config: lane_config(),
                prompt,
                changed: true,
                executed: 1,
                next_process: &next_process,
                change: &change,
                lane: Some(LaneRoot {
                    run,
                    thread,
                    lane_scope: true,
                }),
            },
            Ack::Seen,
        )
        .await
    };
    // The ledger is the one the restored root answers to.
    let ledger = restarted
        .rig
        .db
        .as_ref()
        .unwrap()
        .handle()
        .lane(&lane.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        ledger.root_run_id.as_deref(),
        Some(run.to_string().as_str())
    );
    assert!(restarted.boundary_applied);
    let evidence = restarted.catalog_evidence.as_ref().unwrap();
    assert_ne!(
        evidence.old_catalog_fingerprint,
        evidence.new_catalog_fingerprint
    );
    let process = &restarted.process;
    let copy = restarted.rig.copy_of(run).unwrap();
    turn(process, &mut restarted.events, run, "after the restart").await;
    let after = saved_intent(&process.runtime, run);
    turn(process, &mut restarted.events, run, "the next normal turn").await;
    let next = saved_intent(&process.runtime, run);
    for intent in [&after, &next] {
        assert_eq!(intent.route_pins, *captured_pins.borrow());
        assert_eq!(
            intent.provider_input.as_ref().unwrap().request.tools,
            restarted.new_tools
        );
    }
    let before_input = restarted.old_input.as_ref().unwrap();
    let after_input = after.provider_input.as_ref().unwrap();
    let next_input = next.provider_input.as_ref().unwrap();

    let all = restarted.rig.mock.requests();
    // The brief, the call and its result, the second question, then the two turns after the restart.
    assert_eq!(all.len(), 6);
    let reply = |request: &Recorded| format!("Mock reply to message {}", request.message_count);
    // The saved input at three moments, independent of the wire: before the boundary, at it, and
    // at the next normal turn.
    assert_host_history_and_settings(
        run,
        [before_input, after_input, next_input],
        [&reply(&all[3]), &reply(&all[4])],
    );
    assert_transition(
        kind,
        &before_input.request.tools,
        &after_input.request.tools,
    );
    assert_eq!(next_input.request.tools, after_input.request.tools);

    for request in &all {
        assert_eq!(system_from_wire(request), system);
    }
    let (before, after, next) = (&all[3], &all[4], &all[5]);
    let (old_list, new_list) = (
        mcp_tools(&restarted.old_tools),
        mcp_tools(&restarted.new_tools),
    );
    let changed_tools = |tools: &[Value]| -> Vec<Value> {
        let mut tools = tools.to_vec();
        tools.retain(|tool| tool["name"] != "lane_report");
        tools
    };
    assert_eq!(
        report_on_wire(&wire_tools(before)),
        delegate_listed(&kind.predecessor())
    );
    assert_eq!(
        report_on_wire(&wire_tools(after)),
        delegate_listed(&successor())
    );
    assert_eq!(
        report_on_wire(&wire_tools(next)),
        delegate_listed(&successor())
    );
    assert_eq!(
        changed_tools(&wire_tools(before)),
        changed_tools(&wire_tools(after)),
        "only lane_report differs"
    );
    for (previous, following) in [(before, after), (after, next)] {
        assert!(host_messages(following).starts_with(&host_messages(previous)));
        assert_eq!(pairing(previous), pairing(following));
    }
    assert_eq!(pairing(before).len(), 1);
    assert!(reuses_previous_input(after, next));
    assert_eq!(
        restarted.rig.executed.count(),
        1,
        "the call the previous build made is not made again"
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

#[tokio::test(flavor = "multi_thread")]
async fn a_planned_handoff_of_a_lane_root_onto_typed_report_refs_resumes_the_same_sdk_session() {
    lane_report_change(false, Change::Refs).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cold_boot_of_a_lane_root_onto_typed_report_refs_resumes_the_same_sdk_session() {
    lane_report_change(true, Change::Refs).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_planned_handoff_of_a_lane_root_onto_byte_counted_report_limits_resumes_the_same_sdk_session()
 {
    lane_report_change(false, Change::Description).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cold_boot_of_a_lane_root_onto_byte_counted_report_limits_resumes_the_same_sdk_session() {
    lane_report_change(true, Change::Description).await;
}
