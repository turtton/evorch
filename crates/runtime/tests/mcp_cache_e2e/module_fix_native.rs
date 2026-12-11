//! The module-fix category on the native Claude subscription path, which does not go through the
//! SDK: the host-side sequence of `claude_agent_sdk_restart::planned_handoff_of`, then the
//! restart without a handoff. A catalog change is one tools-only boundary: the next request is the
//! only one that is not served from the cache, and the one after it reuses the whole of it.
use super::*;
use crate::module_fix_delegate_fixture::{
    self as fixture, Effective, assert_delegate_transition, dispatch_count, production_prompts,
    swap_model::DelegateSwapModel,
};
use config::Config;
use event_bus::ProviderEvent;
use runtime::quiesce::{HostRestartGate, HostRestartPhase, RecoveryRecipe, ResumePolicy};
use std::{collections::BTreeMap, sync::Arc};
use storage::recovery::restart::RestartMutation;
use tools::{Permissions, Tool, ToolError, ToolResult};

const RESTART: &str = "native-claude-restart";
const THREAD: &str = "native-claude-thread";
const LOCAL_READ: &str = "read";
const FAMILY: Effective = Effective::Claude;

struct Read(bool);

#[async_trait::async_trait]
impl Tool for Read {
    fn name(&self) -> &'static str {
        LOCAL_READ
    }
    fn description(&self) -> &'static str {
        "Read the handoff fixture"
    }
    fn schema(&self) -> Value {
        let mut schema = json!({"type":"object","properties":{}});
        if self.0 {
            schema["properties"]["offset"] = json!({"type":"integer"});
        }
        schema
    }
    fn permissions(&self) -> Permissions {
        tools::Read.permissions()
    }
    async fn execute(&self, _: Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success("native read fixture"))
    }
}

/// What the successor changes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    /// Only the schema of `read`, with the identity wrapper on both builds: the control that
    /// shows the harness itself carries a catalog change as the production path does.
    ReadSchema,
    /// The Worker branch of `delegate`, which the stopped build is shown in its previous form.
    ModuleFixDelegate,
}

fn predecessor_presets() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/module-fix/predecessor-presets")
}

fn configured(provider: &Provider) -> Config {
    let mut config = configuration(provider);
    let worker = config.routing.routes["worker"].clone();
    config.routing.routes.insert("orchestrator".into(), worker);
    config
}

/// One process of one build over the shared project, config and mock.
fn start(project: &Project, config: &Config, change: Change, successor: bool) -> Harness {
    let (swap, prompts) = match (change, successor) {
        (Change::ModuleFixDelegate, false) => (
            Some(
                Arc::new(|tools: &[providers::ToolSpec]| fixture::old_effective(tools, FAMILY))
                    as _,
            ),
            production_prompts(Some(&predecessor_presets())),
        ),
        _ => (None, production_prompts(None)),
    };
    wrapped_harness(
        project,
        config,
        |executor| {
            let new_read = successor && change == Change::ReadSchema;
            executor.register(Arc::new(Read(new_read))).unwrap();
        },
        |model| DelegateSwapModel::wrap(model, swap),
        prompts,
    )
}

fn role_of(change: Change) -> Role {
    match change {
        Change::ReadSchema => Role::Worker,
        Change::ModuleFixDelegate => Role::Orchestrator,
    }
}

fn chat(project: &Project) -> RunConfig {
    RunConfig {
        conversation: true,
        project_root: Some(project.root().canonicalize().unwrap()),
        ..authority()
    }
}

/// The System of a request as the model reads it (the mock has already taken the billing block off). Only the
/// fixed identity block of the transport may be left out, by name; any other block is an error.
fn system_of(request: &Value) -> String {
    let mut blocks: Vec<String> = request["system"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| block["text"].as_str().expect("a text block").to_owned())
        .collect();
    const IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
    assert_eq!(
        blocks.remove(0),
        IDENTITY,
        "the transport's fixed identity block leads"
    );
    assert_eq!(blocks.len(), 1, "exactly one host System block: {blocks:?}");
    blocks.remove(0)
}

fn expected(catalog: &runtime::SystemPromptCatalog, config: &Config) -> String {
    fixture::expected_system(
        catalog,
        Role::Orchestrator,
        CLAUDE_MODEL,
        Some((
            config.compaction.threshold,
            config.compaction.cooldown_turns,
        )),
        FAMILY,
    )
}

fn usage_of(events: &[Event]) -> Vec<(u64, u64)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                ..
            }) => Some((*input_tokens, *cache_read_tokens)),
            _ => None,
        })
        .collect()
}

fn tool_of<'a>(request: &'a Value, name: &str) -> &'a Value {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == name)
        .unwrap_or_else(|| panic!("{name} is in the request"))
}

fn wire_delegate(spec: &providers::ToolSpec) -> Value {
    json!({"name": "_mcp__evorch__delegate", "description": spec.description,
        "input_schema": spec.input_schema})
}

/// `before` as the successor sends it when only the schema of `read` changed.
fn with_new_read_schema(provider: &Provider, before: &Value) -> Value {
    let mut amended = before.clone();
    let name = provider.tool_name(LOCAL_READ);
    let schema = &mut amended["tools"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|t| t["name"] == name)
        .unwrap()["input_schema"];
    assert_eq!(*schema, Read(false).schema());
    *schema = Read(true).schema();
    amended
}

/// `before` as the successor sends it when only `delegate` changed to `successor`.
fn with_delegate(before: &Value, successor: &providers::ToolSpec) -> Value {
    let mut amended = before.clone();
    let delegate = amended["tools"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|t| t["name"] == "_mcp__evorch__delegate")
        .unwrap();
    *delegate = wire_delegate(successor);
    amended
}

/// The boundary request is the only one not served from the cache, and the next one reuses it all.
fn assert_boundary_usage(usage: &[(u64, u64)], boundary: usize) {
    assert_eq!(usage[0].1, 0);
    for index in 1..boundary {
        assert_eq!(usage[index].1, usage[index - 1].0, "{usage:?}");
    }
    assert!(
        usage[boundary].1 < usage[boundary - 1].0,
        "the old catalog prefix no longer matches: {usage:?}"
    );
    assert_eq!(
        usage[boundary + 1].1,
        usage[boundary].0,
        "the new prefix is reused: {usage:?}"
    );
}

async fn planned(change: Change) {
    let delegate = change == Change::ModuleFixDelegate;
    let project = Project::without_server();
    let provider = Provider::new(true).await;
    let config = configured(&provider);
    let mut script = vec![
        call_with(LOCAL_READ, json!({})),
        answer(),
        answer(),
        answer(),
    ];
    if delegate {
        script.extend([answer(), answer()]);
    }
    provider.enqueue(script);
    let mut old = start(&project, &config, change, false);
    let chat = chat(&project);
    let role = role_of(change);
    let run = old
        .runtime
        .delegate_chat(THREAD, role, GOAL.into(), chat.clone())
        .unwrap();
    let mut events = through(&mut old.receiver, run, AgentRunPhase::Waiting).await;
    let recipes = BTreeMap::from([(
        run,
        RecoveryRecipe {
            settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy: ResumePolicy::CoreOwned,
            goal_id: None,
            lane: None,
            descriptor: None,
        },
    )]);
    old.runtime.begin_planned_restart_quiesce(&recipes).unwrap();
    old.runtime.wait_quiesced().await.unwrap();
    let fence = old.runtime.fence_dispatch_restart().await.unwrap();
    let gate = HostRestartGate::default();
    assert!(gate.transition(1, HostRestartPhase::Sealing));
    let sealed = gate.sealed(&old.runtime, 1, fence).await.unwrap();
    let old_input = old
        .runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|i| i.run_id == run)
        .unwrap()
        .provider_input
        .unwrap();
    let handle = project.storage.handle();
    let mut metadata = support::fixture_restart_metadata(RESTART);
    metadata.old_builtin_tool_names = old_input
        .request
        .tools
        .iter()
        .map(|t| t.name.clone())
        .collect();
    metadata.planned_target_mut().unwrap().successor_build =
        "native-successor-fixture-build".into();
    let tx = handle
        .mutate_restart(
            RESTART.into(),
            None,
            RestartMutation::Create(Box::new(metadata)),
        )
        .unwrap();
    let mut capture = sealed.begin_capture(&old.runtime, &tx, recipes).unwrap();
    old.runtime
        .persist_restart_capture_expected(&mut capture)
        .unwrap();
    old.runtime
        .persist_restart_tool_snapshot(
            &mut capture,
            run,
            &old_input.request.tools,
            "fixture-permissions",
        )
        .unwrap();
    let committed = old.runtime.commit_restart_capture(&mut capture).unwrap();
    handle
        .mutate_restart(
            RESTART.into(),
            Some(committed.revision),
            RestartMutation::Arm {
                nonce_hash: "fixture-nonce".into(),
            },
        )
        .unwrap();
    let (tail, lag) = old.receiver.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    events.extend(tail);
    drop(old);

    let mut new = start(&project, &config, change, true);
    let db = storage::Database::open(&project.storage_config).unwrap();
    let proof = support::inherited_fixture_proof(&db, &handle)
        .unwrap()
        .unwrap();
    new.runtime.adopt_restart_handoff(proof).unwrap();
    let tx = db.restart_transaction(RESTART).unwrap().unwrap();
    let incarnation = &tx
        .expected
        .iter()
        .find(|m| m.run_id == run.to_string())
        .unwrap()
        .incarnation;
    let mut candidate = old_input.clone();
    let tools = &mut candidate.request.tools;
    match change {
        Change::ReadSchema => {
            tools
                .iter_mut()
                .find(|t| t.name == LOCAL_READ)
                .unwrap()
                .input_schema = Read(true).schema();
        }
        Change::ModuleFixDelegate => {
            let spec = tools.iter_mut().find(|t| t.name == "delegate").unwrap();
            assert_eq!(*spec, fixture::recorded(FAMILY));
            *spec = fixture::expected_successor(FAMILY);
            assert_delegate_transition(&old_input.request.tools, &candidate.request.tools, FAMILY);
        }
    }
    let catalog = new
        .runtime
        .restart_builtin_tool_catalog(&candidate.request.tools);
    let evidence = new
        .runtime
        .prepare_restart_tool_evidence(
            run,
            incarnation,
            &candidate,
            &catalog,
            "fixture-permissions",
        )
        .unwrap();
    assert!(evidence.boundary);
    assert_ne!(evidence.old_build, evidence.new_build);
    assert_ne!(
        evidence.old_catalog_fingerprint,
        evidence.new_catalog_fingerprint
    );
    assert!(
        new.runtime
            .consume_restart_tool_boundary(evidence.clone(), candidate.clone())
            .is_err()
    );
    let tx = db.restart_transaction(RESTART).unwrap().unwrap();
    handle
        .mutate_restart(
            RESTART.into(),
            Some(tx.revision),
            RestartMutation::Ready { at_ms: 123 },
        )
        .unwrap();
    let boundary = new
        .runtime
        .consume_restart_tool_boundary(evidence.clone(), candidate.clone())
        .unwrap()
        .unwrap();
    assert_eq!(boundary.apply(&old_input).unwrap(), candidate);
    assert!(
        new.runtime
            .consume_restart_tool_boundary(evidence, candidate)
            .unwrap()
            .is_none()
    );

    let ownership = project.sockets().join("native-owner");
    let db_path = &project.storage_config.db_path;
    let leases = storage::shared_with_wait(db_path, &ownership, std::time::Duration::ZERO).unwrap();
    let startup = leases
        .recovery_startup_complete(db_path, &ownership)
        .unwrap();
    let plan = new.runtime.recovery_plan().unwrap();
    let [component] = plan.components.as_slice() else {
        panic!("{plan:?}")
    };
    let mut paused = new
        .runtime
        .prepare_component(component, startup, &ownership)
        .unwrap();
    new.runtime
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    new.runtime.bind_thread_root(THREAD, run).unwrap();
    let authority = runtime::CurrentRecoveryAuthority {
        members: BTreeMap::from([(run, chat.clone())]),
    };
    let reservation = new
        .runtime
        .reserve_automatic_activation(&paused.claim().manifest_id)
        .unwrap();
    let (activated, publication) = new
        .runtime
        .activate_component(paused, authority, reservation)
        .unwrap();
    assert_eq!(activated, [run]);
    publication.release();
    events.extend(through(&mut new.receiver, run, AgentRunPhase::Waiting).await);
    assert_eq!(provider.requests().len(), 2);
    for text in ["handoff boundary", "ordinary turn after boundary"] {
        new.runtime.send_message(run, text.into()).unwrap();
        events.extend(through(&mut new.receiver, run, AgentRunPhase::Waiting).await);
    }
    let fresh = delegate.then(|| {
        new.runtime
            .delegate_chat("native-fresh-thread", role, GOAL.into(), chat.clone())
            .unwrap()
    });
    if let Some(fresh) = fresh {
        events.extend(through(&mut new.receiver, fresh, AgentRunPhase::Waiting).await);
        new.runtime
            .send_message(fresh, "fresh follow-up".into())
            .unwrap();
        events.extend(through(&mut new.receiver, fresh, AgentRunPhase::Waiting).await);
        new.runtime.cancel(fresh).unwrap();
        new.runtime.wait(fresh).await.unwrap();
    }
    new.runtime.cancel(run).unwrap();
    new.runtime.wait(run).await.unwrap();
    let (tail, lag) = new.receiver.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    events.extend(tail);

    let requests = provider.requests();
    let (resumed, fresh_requests) = requests.split_at(4);
    let [first, before, after, next] = resumed else {
        panic!("expected four HTTP requests before the fresh run")
    };
    let amended = match change {
        Change::ReadSchema => with_new_read_schema(&provider, before),
        Change::ModuleFixDelegate => {
            let successor = fixture::expected_successor(FAMILY);
            let (old_delegate, new_delegate) = (
                tool_of(before, "_mcp__evorch__delegate"),
                tool_of(after, "_mcp__evorch__delegate"),
            );
            assert_eq!(*old_delegate, wire_delegate(&fixture::recorded(FAMILY)));
            assert_eq!(*new_delegate, wire_delegate(&successor));
            with_delegate(before, &successor)
        }
    };
    assert_append_only(provider.protocol(), first, before).unwrap();
    assert_append_only(provider.protocol(), &amended, after).unwrap();
    assert_append_only(provider.protocol(), after, next).unwrap();
    let user_id: Value =
        serde_json::from_str(before["metadata"]["user_id"].as_str().unwrap()).unwrap();
    assert!(!user_id["device_id"].as_str().unwrap().is_empty());
    for request in [first, after, next] {
        assert_eq!(request["metadata"], before["metadata"]);
    }
    let usage = usage_of(&events);
    assert_eq!(usage.len(), requests.len());
    assert_boundary_usage(&usage, 2);
    assert_eq!(
        dispatch_count(&events, &run.to_string(), LOCAL_READ, "call-0"),
        1,
        "the call the stopped build made is not run again"
    );
    if delegate {
        let (old_system, new_system) = (
            expected(&production_prompts(Some(&predecessor_presets())), &config),
            expected(&production_prompts(None), &config),
        );
        assert_ne!(old_system, new_system);
        for request in resumed {
            assert_eq!(system_of(request), old_system);
        }
        for request in fresh_requests {
            assert_eq!(system_of(request), new_system);
            assert_eq!(request["tools"], after["tools"]);
        }
        assert_append_only(provider.protocol(), &fresh_requests[0], &fresh_requests[1]).unwrap();
        assert!(usage[5].1 >= usage[4].0, "the new run reuses its prefix");
    }
    provider.assert_drained();
}

async fn non_handoff() {
    let project = Project::without_server();
    let provider = Provider::new(true).await;
    let config = configured(&provider);
    provider.enqueue(vec![
        call_with(LOCAL_READ, json!({})),
        answer(),
        answer(),
        answer(),
        answer(),
        answer(),
    ]);
    let role = Role::Orchestrator;
    let mut old = start(&project, &config, Change::ModuleFixDelegate, false);
    let chat = chat(&project);
    let run = old
        .runtime
        .delegate_chat(THREAD, role, GOAL.into(), chat.clone())
        .unwrap();
    let mut events = through(&mut old.receiver, run, AgentRunPhase::Waiting).await;
    old.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    events.extend(through(&mut old.receiver, run, AgentRunPhase::Stopped).await);
    old.runtime.wait(run).await.unwrap();
    let (tail, lag) = old.receiver.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    events.extend(tail);
    drop(old);

    let mut new = start(&project, &config, Change::ModuleFixDelegate, true);
    new.runtime.resume_chat(run, chat.clone()).unwrap();
    events.extend(through(&mut new.receiver, run, AgentRunPhase::Waiting).await);
    for text in ["after the restart", "ordinary turn after the restart"] {
        new.runtime.send_message(run, text.into()).unwrap();
        events.extend(through(&mut new.receiver, run, AgentRunPhase::Waiting).await);
    }
    let fresh = new
        .runtime
        .delegate_chat("native-fresh-thread", role, GOAL.into(), chat)
        .unwrap();
    events.extend(through(&mut new.receiver, fresh, AgentRunPhase::Waiting).await);
    new.runtime
        .send_message(fresh, "fresh follow-up".into())
        .unwrap();
    events.extend(through(&mut new.receiver, fresh, AgentRunPhase::Waiting).await);
    for run in [run, fresh] {
        new.runtime.cancel(run).unwrap();
        new.runtime.wait(run).await.unwrap();
    }
    let (tail, lag) = new.receiver.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    events.extend(tail);

    let requests = provider.requests();
    let (resumed, fresh_requests) = requests.split_at(4);
    let [first, before, after, next] = resumed else {
        panic!("expected four HTTP requests before the fresh run")
    };
    let successor = fixture::expected_successor(FAMILY);
    assert_eq!(
        *tool_of(before, "_mcp__evorch__delegate"),
        wire_delegate(&fixture::recorded(FAMILY))
    );
    assert_eq!(
        *tool_of(after, "_mcp__evorch__delegate"),
        wire_delegate(&successor)
    );
    assert_append_only(provider.protocol(), first, before).unwrap();
    assert_append_only(
        provider.protocol(),
        &with_delegate(before, &successor),
        after,
    )
    .unwrap();
    assert_append_only(provider.protocol(), after, next).unwrap();
    for request in [first, after, next] {
        assert_eq!(request["metadata"], before["metadata"]);
    }
    let usage = usage_of(&events);
    assert_eq!(usage.len(), requests.len());
    assert_boundary_usage(&usage, 2);
    assert_eq!(
        dispatch_count(&events, &run.to_string(), LOCAL_READ, "call-0"),
        1
    );
    let (old_system, new_system) = (
        expected(&production_prompts(Some(&predecessor_presets())), &config),
        expected(&production_prompts(None), &config),
    );
    assert_ne!(old_system, new_system);
    for request in resumed {
        assert_eq!(system_of(request), old_system);
    }
    for request in fresh_requests {
        assert_eq!(system_of(request), new_system);
        assert_eq!(request["tools"], after["tools"]);
    }
    assert_append_only(provider.protocol(), &fresh_requests[0], &fresh_requests[1]).unwrap();
    assert!(usage[5].1 >= usage[4].0, "the new run reuses its prefix");
    provider.assert_drained();
}

#[tokio::test]
async fn a_native_planned_handoff_onto_another_read_schema_reuses_the_new_prefix() {
    planned(Change::ReadSchema).await;
}

#[tokio::test]
async fn a_native_planned_handoff_onto_the_module_fix_delegate_reuses_the_new_prefix() {
    planned(Change::ModuleFixDelegate).await;
}

#[tokio::test]
async fn a_native_restart_onto_the_module_fix_delegate_keeps_the_preset_and_reuses_the_new_prefix()
{
    non_handoff().await;
}
