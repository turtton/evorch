use super::*;
use evorch_core::restart::{PreparationStage, RestartCoordinator, RestartId};
use runtime::quiesce::{RecoveryRecipe, ResumePolicy};
use std::collections::BTreeMap;

const ENV: &str = "EVORCH_TEST_CACHE_SKIPPED_HANDOFF";
const CALL: &str = "unstarted-write";

pub(super) fn selected() -> bool {
    std::env::var_os(ENV).is_some_and(|v| v == "1")
}

pub(super) fn configure(command: &mut OsCommand) -> &mut OsCommand {
    command.env(ENV, "1")
}

pub(super) fn scripts(root: &Path) -> (Vec<ScriptedResponse>, force::Release, force::Release) {
    let (gate, _) = mock_openai::ResponseGate::new();
    let (first, release) = force::gated_text("successor", "successor saw the skipped result");
    let read = ScriptedResponse::tool_call(
        "before",
        "mock-model",
        0,
        "original-read",
        "read",
        [json!({"path":root.join("read.txt")}).to_string()],
    );
    let skip = ScriptedResponse::tool_call(
        "held",
        "mock-model",
        0,
        CALL,
        "write",
        [json!({"path":root.join("not-written"),"content":"unexpected dispatch"}).to_string()],
    )
    .with_gate(gate.clone());
    (vec![read, skip, first], force::Release(gate), release)
}

pub(super) async fn prepare(
    root: &Path,
    host: &workbench_host::bootstrap::BootstrappedHost,
    core: &RestartCoordinator,
    mut provider: event_bus::EventReceiver,
) -> (runtime::RunId, Vec<(u64, u64)>, RestartId) {
    let run = host
        .runtime
        .delegate_chat(
            "cache-thread",
            runtime::Role::Orchestrator,
            "Keep sent results, skip the undispatched work".into(),
            runtime::RunConfig {
                project_root: Some(root.to_path_buf()),
                memory: workbench_host::lane::memory_boundary(
                    &host.runtime,
                    Some(&host.composition.storage),
                    Some(root),
                ),
                interactive: true,
                conversation: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    host.composition
        .storage_writer
        .upsert_thread_runtime(&storage::threads::ThreadUpsert {
            thread_id: "cache-thread".into(),
            project_root: Some(root.to_string_lossy().into_owned()),
            root_run_id: Some(run.to_string()),
            chat_role: Some(runtime::Role::Orchestrator.name().into()),
            ..Default::default()
        })
        .unwrap();
    let mut started = 0;
    let mut usage = Vec::new();
    while started < 2 {
        match provider.recv().await.unwrap().kind {
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestStarted { .. }) => {
                started += 1
            }
            event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                ..
            }) => usage.push((input_tokens, cache_read_tokens)),
            _ => {}
        }
    }
    let recipes = BTreeMap::from([(
        run,
        RecoveryRecipe {
            settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy: ResumePolicy::CoreOwned,
            goal_id: None,
            team: None,
            lane: None,
            descriptor: None,
        },
    )]);
    let id = core
        .request_planned_with_policy(recipes, force::policy())
        .unwrap();
    force::elapse_natural_wait(core).await;
    let mut changes = core.subscribe();
    while core.current_preparation_stage() != PreparationStage::ForcedSafePoints {
        changes.changed().await.unwrap();
    }
    println!("CACHE-FORCED true");
    core.wait_sealed(id).await.unwrap();
    while usage.len() < 2 {
        if let event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
            input_tokens,
            cache_read_tokens,
            ..
        }) = provider.recv().await.unwrap().kind
        {
            usage.push((input_tokens, cache_read_tokens));
        }
    }
    let intent = host
        .runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .unwrap();
    assert!(intent.tool_intent.is_empty());
    let record = storage::Database::open(&host.composition.storage)
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .unwrap();
    let descriptor: Value = serde_json::from_str(&record.config_json).unwrap();
    assert_eq!(
        descriptor["lifecycle_receipts"],
        json!([{"call_id": CALL, "reason": "restart"}])
    );
    assert!(!root.join("not-written").exists());
    (run, usage, id)
}

pub(super) fn assert_preserved(requests: &[Value], before: &Value, root: &Path) {
    let [first, last_sent, adopted, next] = requests else {
        panic!("unexpected requests: {}", requests.len());
    };
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
    }
    assert!(first.get("prompt_cache_key").is_none());
    assert!(natural_graph::results(last_sent, CALL).is_empty());
    let receipt = natural_graph::results(adopted, CALL);
    assert_eq!(receipt.len(), 1);
    let contents = receipt[0]["content"].as_str().unwrap();
    assert!(contents.contains("Interrupted by restart before dispatch"));
    assert!(contents.contains("earlier calls may already have had side effects"));
    assert_eq!(natural_graph::results(next, CALL), receipt);
    let prior_result = natural_graph::results(last_sent, "original-read");
    assert_eq!(prior_result.len(), 1);
    for request in [adopted, next] {
        assert_eq!(
            natural_graph::results(request, "original-read"),
            prior_result
        );
        assert!(!request.to_string().contains("ToolExecutionOutcomeUnknown"));
    }
    assert!(!root.join("not-written").exists());
    let usage: Vec<(u64, u64)> = serde_json::from_value(before["usage"].clone()).unwrap();
    let new = natural_graph::usage_after(root, before, before["run"].as_str().unwrap());
    assert_eq!(usage.len(), 2);
    assert_eq!(new.len(), 2);
    assert!(usage[1].0 > 0);
    assert_eq!(new[0].1, usage[1].0);
    assert_eq!(new[1].1, new[0].0);
}
