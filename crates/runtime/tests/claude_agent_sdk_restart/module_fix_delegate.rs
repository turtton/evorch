//! The module-fix category on the resident Claude Agent SDK backend: a run started by the
//! previous build keeps its session, its System and its saved input across a restart onto a
//! build whose `delegate` offers another Worker category; only the `delegate` the model is shown
//! changes, once. The identity tests prove the swapping wrapper itself changes nothing.
use super::{
    module_fix_delegate_fixture::{
        self as fixture, Effective, assert_delegate_transition, swap_model::DelegateSwapModel,
    },
    *,
};
use runtime::{SystemPromptCatalog, quiesce::ResumeIntent};

const FAMILY: Effective = Effective::Claude;

fn predecessor_presets() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/module-fix/predecessor-presets")
}

/// The runtime the stopped build ran: with `swap`, its model is shown the previous build's `delegate`.
async fn wrapped(swap: bool, instructions: Arc<SystemPromptCatalog>) -> Rig {
    Rig::start_observing_mcp_wrapped(
        move |inner| {
            DelegateSwapModel::wrap(
                inner,
                swap.then(|| {
                    Arc::new(|tools: &[providers::ToolSpec]| fixture::old_effective(tools, FAMILY))
                        as _
                }),
            )
        },
        instructions,
    )
    .await
    .with_storage()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_identity_wrapped_stopped_build_hands_off_like_the_plain_one() {
    let restarted = planned_handoff_on(wrapped(false, prompts()).await, true, Ack::Seen).await;
    let restarted = resumed_with_new_catalog(restarted).await;
    assert_live_holder(&restarted);
    finish(restarted).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_identity_wrapped_stopped_build_cold_boots_like_the_plain_one() {
    let restarted = cold_boot_on(wrapped(false, prompts()).await, true, true).await;
    let restarted = resumed_with_new_catalog(restarted).await;
    assert_live_holder(&restarted);
    finish(restarted).await;
}

fn assert_live_holder(restarted: &Restarted) {
    let binding = binding_of(&restarted.rig.copy_of(restarted.run).unwrap());
    let holder = std::process::id();
    assert_eq!(restarted.binding_before["holder"], holder);
    assert_eq!(
        binding["holder"], holder,
        "the resumed session is held by the successor fixture"
    );
}

// The pinned SDK owns the billing block and its exact custom-prompt preamble; they are the only
// blocks left out. What remains must be exactly one block, the host's System.
fn system_from_wire(request: &Recorded) -> String {
    let blocks: Vec<&str> = request.body["system"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| block["text"].as_str().expect("text instruction block"))
        .filter(|text| {
            !text.starts_with("x-anthropic-billing-header:")
                && *text != "You are a Claude agent, built on Anthropic's Claude Agent SDK."
        })
        .collect();
    let [system] = blocks.as_slice() else {
        panic!("exactly one host System block, not {blocks:?}")
    };
    (*system).to_owned()
}

/// The saved catalog of the stopped build, mapped to what the successor offers.
#[allow(
    clippy::ptr_arg,
    reason = "the shape of the restart fixture's catalog change"
)]
fn change(tools: &mut Vec<providers::ToolSpec>) {
    let delegate = tools.iter_mut().find(|t| t.name == "delegate").unwrap();
    assert_eq!(*delegate, fixture::recorded(FAMILY));
    *delegate = fixture::expected_successor(FAMILY);
}

/// The `delegate` the model is shown on the wire.
fn delegate_on_wire(wire: &[Value]) -> Value {
    wire.iter()
        .find(|tool| tool["name"] == "delegate")
        .expect("the wire carries delegate")
        .clone()
}

/// A tool spec as the MCP server lists it, and the wire carries it when the CLI does not rewrite
/// its schema.
fn delegate_listed(spec: &providers::ToolSpec) -> Value {
    json!({"name": spec.name, "description": spec.description, "inputSchema": spec.input_schema})
}

fn saved_intent(runtime: &runtime::AgentRuntime, run: RunId) -> ResumeIntent {
    runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|i| i.run_id == run)
        .unwrap()
}

fn assert_predecessor(rig: &Rig, intent: &ResumeIntent) {
    let saved = &intent.provider_input.as_ref().unwrap().request.tools;
    let delegate = saved.iter().find(|t| t.name == "delegate").unwrap();
    assert_eq!(delegate, &fixture::recorded(FAMILY));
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

async fn delegate_and_presets(cold: bool) {
    let old_dir = predecessor_presets();
    let (old, new) = (
        fixture::production_prompts(Some(&old_dir)),
        fixture::production_prompts(None),
    );
    let role = Role::Orchestrator;
    let chat_config = || RunConfig {
        model_preference: None,
        ..run_config()
    };
    // The SDK rig sets no compaction, so the host adds no compaction guidance.
    let expected_system = |catalog: &SystemPromptCatalog| {
        fixture::expected_system(catalog, role, MODEL, None, FAMILY)
    };
    let (old_system, new_system) = (expected_system(&old), expected_system(&new));
    assert_ne!(old_system, new_system);
    let rig = wrapped(true, old).await;
    let captured_pins = std::cell::RefCell::new(Vec::new());
    let next_process = |rig: &Rig| {
        let process = rig.next_process_with_prompts(false, new.clone());
        let [intent]: [ResumeIntent; 1] = process
            .runtime
            .resume_intents()
            .unwrap()
            .try_into()
            .expect("one stored intent");
        assert_predecessor(rig, &intent);
        *captured_pins.borrow_mut() = intent.route_pins;
        process
    };
    let mut restarted = if cold {
        let (run, original, session) =
            chat_with_history_as(&rig, &mut rig.bus.subscribe(), role, chat_config()).await;
        let opts = Cold {
            run_config: Some(chat_config()),
            consume_evidence: true,
            next_process: Some(&next_process),
            change: Some(&change),
            ..Default::default()
        };
        let mut restarted = cold_boot_of(rig, run, original, session, opts, || {}).await;
        until_phase(&mut restarted.events, run, AgentRunPhase::Waiting).await;
        restarted
    } else {
        planned_handoff_of(
            rig,
            Handoff {
                role,
                run_config: chat_config(),
                prompt: format!(r#"go [call-tool:{READ}:{{"path":"a.txt"}}]"#),
                changed: true,
                executed: 1,
                next_process: &next_process,
                change: &change,
                lane: None,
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
    let (run, process) = (restarted.run, &restarted.process);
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
    // The saved input at three moments, independent of the wire: before the boundary, at it, and
    // at the next normal turn.
    assert_host_history_and_settings(
        run,
        [before_input, after_input, next_input],
        ["Mock reply to message 5", "Mock reply to message 7"],
    );
    assert_delegate_transition(
        &before_input.request.tools,
        &after_input.request.tools,
        FAMILY,
    );
    assert_eq!(next_input.request.tools, after_input.request.tools);

    let all = restarted.rig.mock.requests();
    assert_eq!(all.len(), 5);
    for request in &all {
        assert_eq!(system_from_wire(request), old_system);
    }
    let (before, after, next) = (&all[2], &all[3], &all[4]);
    let (old_list, new_list) = (
        mcp_tools(&restarted.old_tools),
        mcp_tools(&restarted.new_tools),
    );
    let changed_tools = |tools: &[Value]| -> Vec<Value> {
        let mut tools = tools.to_vec();
        tools.retain(|tool| tool["name"] != "delegate");
        tools
    };
    assert_eq!(
        delegate_on_wire(&wire_tools(before)),
        delegate_listed(&fixture::recorded(FAMILY))
    );
    assert_eq!(
        delegate_on_wire(&wire_tools(after)),
        delegate_listed(&fixture::expected_successor(FAMILY))
    );
    assert_eq!(
        delegate_on_wire(&wire_tools(next)),
        delegate_listed(&fixture::expected_successor(FAMILY))
    );
    assert_eq!(
        changed_tools(&wire_tools(before)),
        changed_tools(&wire_tools(after)),
        "only delegate differs"
    );
    for (previous, following) in [(before, after), (after, next)] {
        assert!(host_messages(following).starts_with(&host_messages(previous)));
        assert_eq!(pairing(previous), pairing(following));
    }
    assert_eq!(pairing(before).len(), 1);
    assert!(reuses_previous_input(after, next));
    assert_eq!(restarted.rig.executed.count(), 1);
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

    // A run the successor starts has the new preset and the new `delegate` from its first request.
    let fresh = process
        .runtime
        .delegate_chat(
            "fresh-probe-thread",
            role,
            "new chat probe".into(),
            chat_config(),
        )
        .unwrap();
    until_phase(&mut restarted.events, fresh, AgentRunPhase::Waiting).await;
    let fresh_first = saved_intent(&process.runtime, fresh);
    turn(process, &mut restarted.events, fresh, "new chat follow-up").await;
    let fresh_second = saved_intent(&process.runtime, fresh);
    let (first_input, second_input) = (
        fresh_first.provider_input.as_ref().unwrap(),
        fresh_second.provider_input.as_ref().unwrap(),
    );
    // The saved input of the new run at its two moments, independent of the wire: the logical
    // affinity is the run's, the settings and the ordered catalog are unchanged, and the history
    // only grows by the reply and the new message.
    assert_eq!(first_input.affinity_key, fresh.to_string());
    assert_eq!(second_input.affinity_key, first_input.affinity_key);
    let settings = |input: &runtime::quiesce::ProviderInput| {
        let mut kept = input.clone();
        kept.request.messages.clear();
        kept.request.tools.clear();
        kept
    };
    assert_eq!(settings(second_input), settings(first_input));
    let names = |tools: &[providers::ToolSpec]| -> Vec<String> {
        tools.iter().map(|tool| tool.name.clone()).collect()
    };
    assert_eq!(second_input.request.tools, first_input.request.tools);
    assert_eq!(
        names(&first_input.request.tools),
        names(&restarted.new_tools),
        "the same ordered catalog as the successor offers the resumed run"
    );
    let delegate = first_input
        .request
        .tools
        .iter()
        .find(|tool| tool.name == "delegate")
        .unwrap();
    assert_eq!(delegate, &fixture::expected_successor(FAMILY));
    let messages = |input: &runtime::quiesce::ProviderInput| {
        serde_json::to_value(&input.request.messages)
            .unwrap()
            .as_array()
            .cloned()
            .unwrap()
    };
    let (first_history, second_history) = (messages(first_input), messages(second_input));
    assert_eq!(
        second_history[..first_history.len()],
        first_history[..],
        "the new run's history is only appended to"
    );
    let added = &second_history[first_history.len()..];
    assert_eq!(added.len(), 2, "{added:#?}");
    assert_eq!(added[0]["role"], "assistant");
    assert_eq!(
        added[1],
        json!({"role": "user", "content": [{"type": "text", "text": "new chat follow-up"}]})
    );
    let all = restarted.rig.mock.requests();
    assert_eq!(all.len(), 7);
    assert!(
        host_messages(&all[6]).starts_with(&host_messages(&all[5])),
        "the new run's host history is a prefix on the wire"
    );
    assert_eq!(pairing(&all[5]), pairing(&all[6]));
    for request in &all[5..] {
        assert_eq!(system_from_wire(request), new_system);
        assert_eq!(
            delegate_on_wire(&wire_tools(request)),
            delegate_listed(&fixture::expected_successor(FAMILY))
        );
    }
    assert!(reuses_previous_input(&all[5], &all[6]));
    process.runtime.cancel(fresh).unwrap();
    process.runtime.wait(fresh).await.unwrap();
    finish(restarted).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_planned_handoff_onto_the_module_fix_delegate_resumes_the_same_sdk_session() {
    delegate_and_presets(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cold_boot_onto_the_module_fix_delegate_resumes_the_same_sdk_session() {
    delegate_and_presets(true).await;
}
