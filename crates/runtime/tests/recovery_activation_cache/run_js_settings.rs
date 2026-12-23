//! A restart where the `[tools.run_js]` switch or scopes changed (ADR 0039, run_js card).
//!
//! A run that already sent a request keeps the tool list it sent, in this process and after a
//! restart: the switch only decides whether its `run_js` calls run. So the planned and the cold
//! restart of such a Worker are no tool boundary, the successor sends the predecessor's tools
//! and the cache prefix is reused. Everything from the capture to the activation is the
//! production path; the candidate is the one the successor builds, not a copy.
use super::planner_scratch::DirectFactory;
use super::*;
use storage::recovery::restart::RestartMutation;

const RESTART: &str = "run-js-settings";
const THREAD: &str = "run-js-thread";
const RUN_JS: &str = "run_js";
const REFUSED: &str = "run_js is not enabled";

fn tool_names(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            tool.get("name")
                .or_else(|| tool["function"].get("name"))
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

fn offers_run_js(request: &Value) -> bool {
    tool_names(request).iter().any(|name| name == RUN_JS)
}

/// The text of the ToolResult of `call_id` in `request`, whatever the wire.
fn result_text(request: &Value, call_id: &str) -> String {
    let history = request
        .get("messages")
        .or_else(|| request.get("input"))
        .and_then(Value::as_array)
        .unwrap();
    history
        .iter()
        .find_map(|item| {
            if item["role"] == "tool" && item["tool_call_id"] == call_id {
                return item["content"].as_str().map(str::to_owned);
            }
            if item["type"] == "function_call_output" && item["call_id"] == call_id {
                return item["output"].as_str().map(str::to_owned);
            }
            None
        })
        .unwrap_or_else(|| panic!("no result for {call_id}"))
}

fn bodies(h: &Harness) -> Vec<Value> {
    h.mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == h.wire.path())
        .map(|request| super::flat_tools_body(request.body))
        .collect()
}

fn run_config() -> RunConfig {
    RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        category: Some(config::agent_categories::CategoryId::Conversation.to_string()),
        ..Default::default()
    }
}

fn run_js(runtime: &AgentRuntime, enabled: bool, scopes: &[&str]) {
    runtime.set_run_js_settings(config::RunJsConfig {
        enabled,
        scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
        ..config::RunJsConfig::default()
    });
}

fn sandboxed(h: &Harness) -> Sandboxed {
    let root = h._directory.path().join("run-js-project");
    std::fs::create_dir_all(&root).unwrap();
    Sandboxed {
        root,
        factory: Arc::new(DirectFactory),
    }
}

fn process(
    h: &Harness,
    current: &Config,
    storage: &storage::Storage,
    config: &storage::StorageConfig,
    run_js_setting: (bool, &[&str]),
) -> (AgentRuntime, EventReceiver) {
    let (runtime, _, events) = build_process(
        h,
        current,
        storage,
        config,
        Arc::new(tools::Read),
        Vec::new(),
        None,
        contract_prompts(),
        Some(sandboxed(h)),
        true,
    );
    run_js(&runtime, run_js_setting.0, run_js_setting.1);
    (runtime, events)
}

struct Case {
    label: &'static str,
    before: (bool, &'static [&'static str]),
    after: (bool, &'static [&'static str]),
    /// Whether the run's first request carried run_js: then it carries it ever after.
    offered: bool,
}

const CASES: [Case; 3] = [
    Case {
        label: "on to off",
        before: (true, &["worker:conversation"]),
        after: (false, &["worker:conversation"]),
        offered: true,
    },
    Case {
        label: "off to on",
        before: (false, &["worker:conversation"]),
        after: (true, &["worker:conversation"]),
        offered: false,
    },
    Case {
        label: "scope removed",
        before: (true, &["worker:conversation"]),
        after: (true, &["worker:quick"]),
        offered: true,
    },
];

fn script(case: &Case) -> Vec<ScriptedResponse> {
    let mut script = vec![text_response("completed")];
    if case.offered {
        script.extend([
            call("js-1", RUN_JS, json!({"code": "1"})),
            text_response("after the refusal"),
        ]);
    } else {
        script.extend([text_response("followup"), text_response("reuse")]);
    }
    script
}

/// What the requests after the restart must satisfy, whichever way the run got there.
fn assert_unchanged_catalog(case: &Case, wire: Wire, h: &Harness, events: &[Event], run: RunId) {
    let label = format!("{} {}", wire.path(), case.label);
    let requests = bodies(h);
    assert_eq!(requests.len(), 3, "{label}");
    let usage = completed_requests(events, run);
    assert_eq!(usage.len(), requests.len(), "{label}");
    // The tools are the ones the predecessor sent, whatever the setting says now.
    for request in &requests {
        assert_eq!(offers_run_js(request), case.offered, "{label}");
        assert_eq!(request["tools"], requests[0]["tools"], "{label}");
    }
    for index in [1, 2] {
        assert_append_only(wire.protocol(), &requests[index - 1], &requests[index]).unwrap();
        assert_eq!(
            requests[index]["prompt_cache_key"], requests[0]["prompt_cache_key"],
            "{label}"
        );
        assert!(usage[index - 1].0 > 0, "{label}");
        assert!(
            usage[index].1 >= usage[index - 1].0,
            "{label}: request {index} reuses the previous request's prefix {usage:?}"
        );
    }
    if case.offered {
        assert!(
            result_text(&requests[2], "js-1").contains(REFUSED),
            "{label}: the call the setting no longer allows is refused"
        );
    }
}

#[tokio::test]
async fn a_planned_restart_keeps_the_tools_a_run_sent_whatever_run_js_says_now() {
    for wire in [Wire::ChatCompletions, Wire::Responses] {
        for case in &CASES {
            planned(wire, case).await;
        }
    }
}

async fn planned(wire: Wire, case: &Case) {
    let label = format!("{} {}", wire.path(), case.label);
    let h = harness_with_wire(
        wire,
        script(case),
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let current = settings(&h);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("run-js-settings.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let (old, mut events) = process(&h, &current, &storage, &config, case.before);
    let run = old
        .delegate_chat(THREAD, Role::Worker, "Keep the task".into(), run_config())
        .unwrap();
    let mut all = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let first = bodies(&h);
    assert_eq!(first.len(), 1, "{label}");
    assert_eq!(offers_run_js(&first[0]), case.offered, "{label}");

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
    old.begin_planned_restart_quiesce(&recipes).unwrap();
    old.wait_quiesced().await.unwrap();
    let fence = old.fence_dispatch_restart().await.unwrap();
    let gate = runtime::quiesce::HostRestartGate::default();
    assert!(gate.transition(1, runtime::quiesce::HostRestartPhase::Sealing));
    let sealed = gate.sealed(&old, 1, fence).await.unwrap();
    // The run's saved input is what the loop sent: it decides what the successor offers.
    let saved = old
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .unwrap()
        .provider_input
        .unwrap();
    assert_eq!(
        saved.request.tools.iter().any(|tool| tool.name == RUN_JS),
        case.offered,
        "{label}: before the setting changes"
    );
    let mut metadata = support::fixture_restart_metadata(RESTART);
    metadata.old_builtin_tool_names = old.restart_builtin_tool_names();
    assert!(
        metadata
            .old_builtin_tool_names
            .iter()
            .any(|name| name == RUN_JS),
        "{label}: the predecessor's executor registers run_js"
    );
    assert_eq!(
        metadata.old_build,
        metadata.planned_target().unwrap().successor_build,
        "{label}: one build"
    );
    let tx = storage
        .handle()
        .mutate_restart(
            RESTART.into(),
            None,
            RestartMutation::Create(Box::new(metadata)),
        )
        .unwrap();
    let mut session = sealed.begin_capture(&old, &tx, recipes).unwrap();
    old.persist_restart_capture_expected(&mut session).unwrap();
    old.persist_restart_tool_snapshots(&mut session).unwrap();
    let committed = old.commit_restart_capture(&mut session).unwrap();
    storage
        .handle()
        .mutate_restart(
            RESTART.into(),
            Some(committed.revision),
            RestartMutation::Arm {
                nonce_hash: "fixture-nonce".into(),
            },
        )
        .unwrap();

    // The successor starts with the changed setting.
    let (restarted, mut events) = process(&h, &current, &storage, &config, case.after);
    assert!(
        restarted
            .restart_builtin_tool_names()
            .iter()
            .any(|name| name == RUN_JS),
        "{label}: the successor's executor registers run_js too"
    );
    let db = storage::Database::open(&config).unwrap();
    let proof = support::inherited_fixture_proof(&db, &storage.handle())
        .unwrap()
        .unwrap();
    restarted.adopt_restart_handoff(proof).unwrap();
    let adopted = db.restart_transaction(RESTART).unwrap().unwrap();
    storage
        .handle()
        .mutate_restart(
            RESTART.into(),
            Some(adopted.revision),
            RestartMutation::Ready { at_ms: 123 },
        )
        .unwrap();
    let ownership = h._directory.path().join("ownership");
    let leases =
        storage::shared_with_wait(&config.db_path, &ownership, std::time::Duration::ZERO).unwrap();
    let startup = leases
        .recovery_startup_complete(&config.db_path, &ownership)
        .unwrap();
    let plan = restarted.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1, "{label}: {plan:?}");
    let mut paused = restarted
        .prepare_component(&plan.components[0], startup, &ownership)
        .unwrap();
    restarted
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let authority = CurrentRecoveryAuthority {
        members: BTreeMap::from([(run, run_config())]),
    };
    restarted.bind_thread_root(THREAD, run).unwrap();
    let models = restarted.pin_recovery_models(&authority);
    restarted
        .prepare_planned_component_tool_evidence(&paused, &authority, &models)
        .unwrap();
    let tx = db.restart_transaction(RESTART).unwrap().unwrap();
    let member = tx
        .expected
        .iter()
        .find(|member| member.run_id == run.to_string())
        .unwrap();
    let (evidence, _) = db
        .restart_tools_evidence(RESTART, &member.run_id, &member.incarnation)
        .unwrap()
        .unwrap();
    assert!(
        !evidence.boundary,
        "{label}: the successor's candidate is the run's own sent list: {evidence:?}"
    );
    let reservation = restarted
        .reserve_automatic_activation(&paused.claim().manifest_id)
        .unwrap();
    let (activated, publication) = restarted
        .activate_component(paused, authority, reservation)
        .unwrap();
    assert_eq!(activated, [run]);
    publication.release();
    all.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    restarted.send_message(run, "Follow up".into()).unwrap();
    all.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    if !case.offered {
        restarted.send_message(run, "Once more".into()).unwrap();
        all.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    }
    restarted.cancel(run).unwrap();
    restarted.wait(run).await.unwrap();
    assert_unchanged_catalog(case, wire, &h, &all, run);
}

#[tokio::test]
async fn a_cold_restart_keeps_the_tools_a_run_sent_whatever_run_js_says_now() {
    for wire in [Wire::ChatCompletions, Wire::Responses] {
        cold(wire, &CASES[0]).await;
    }
}

async fn cold(wire: Wire, case: &Case) {
    use core_instance::{ConfigIdentity, Instance, LaunchGuard};
    let label = format!("{} {} (cold)", wire.path(), case.label);
    let h = harness_with_wire(
        wire,
        script(case),
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let current = settings(&h);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("run-js-cold.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let (old, mut events) = process(&h, &current, &storage, &config, case.before);
    let run = old
        .delegate_chat(THREAD, Role::Worker, "Keep the task".into(), run_config())
        .unwrap();
    let mut all = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
    assert!(offers_run_js(&bodies(&h)[0]), "{label}");

    let dirs = test_socket_dir::SplitDir::new();
    let identity = ConfigIdentity::new(&dirs.path().join("config")).unwrap();
    let sealed = super::cold_chat::seal_chat(
        &old,
        run,
        &identity,
        &storage.handle(),
        core_instance::handoff::running_elf_identity().unwrap(),
    )
    .await;
    assert_eq!(sealed.components.len(), 1, "{label}: {sealed:?}");
    let manifest = sealed.components[0].manifest_id.clone();
    drop(old);
    storage.close();

    let storage = storage::Storage::open(config.clone()).unwrap();
    let (new, mut events) = process(&h, &current, &storage, &config, case.after);
    let db = storage::Database::open_read_only(&config.db_path).unwrap();
    let launch = LaunchGuard::acquire(&identity).unwrap();
    let instance = Arc::new(Instance::acquire(&launch, dirs.sockets()).unwrap());
    let ownership = dirs.path().join("ownership");
    let leases =
        storage::shared_with_wait(&config.db_path, &ownership, std::time::Duration::ZERO).unwrap();
    let startup = leases
        .recovery_startup_complete(&config.db_path, &ownership)
        .unwrap();
    let boot = new
        .prepare_clean_cold_boot(
            instance
                .cold_boot_proof(sealed.metadata.old_epoch + 1)
                .unwrap(),
            startup.try_clone().unwrap(),
            &ownership,
            5,
        )
        .unwrap();
    let [seal] = new
        .inspect_clean_stop_seals(boot.storage_evidence())
        .unwrap()
        .try_into()
        .unwrap();
    let authority = || CurrentRecoveryAuthority {
        members: BTreeMap::from([(run, run_config())]),
    };
    let models = new.pin_recovery_models(&authority());
    let projected = new
        .validate_clean_stop_component(
            boot.storage_evidence(),
            &seal,
            &manifest,
            &authority(),
            &models,
            &BTreeMap::from([(run, THREAD.into())]),
        )
        .unwrap();
    assert!(
        matches!(projected.as_slice(), [tool]
            if !tool.boundary && tool.old_effective_fingerprint == tool.new_effective_fingerprint),
        "{label}: the run's own sent list is the candidate: {projected:?}"
    );
    new.adopt_clean_restart(boot, seal).unwrap();
    let plan = new.recovery_plan().unwrap();
    let [component] = plan.components.as_slice() else {
        panic!("{label}: {plan:?}")
    };
    let mut paused = new
        .prepare_component(component, startup, &ownership)
        .unwrap();
    new.restore_relations_and_continuations(&mut paused)
        .unwrap();
    new.bind_thread_root(THREAD, run).unwrap();
    let reservation = new.reserve_automatic_activation(&manifest).unwrap();
    let (runs, active) = new
        .activate_component(paused, authority(), reservation)
        .unwrap();
    assert_eq!(runs, [run]);
    active.release();
    all.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Follow up".into()).unwrap();
    all.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();
    drop(db);
    assert_unchanged_catalog(case, wire, &h, &all, run);
}
