use super::*;
use crate::restart::clean_stop::{CleanStopOrigin, CleanStopProgress};
use runtime::CurrentRecoveryAuthority;
use storage::recovery::restart::{RestartMetadata, RestartPurpose};

pub(super) fn metadata(host: &BootstrappedHost) -> RestartMetadata {
    let mut metadata = restart_metadata::metadata();
    metadata.purpose = RestartPurpose::CleanStop;
    metadata.storage_version = *storage::supported_schema_versions().unwrap().end();
    metadata.old_builtin_tool_names = host.runtime.restart_builtin_tool_names();
    metadata
}

async fn chat(host: &BootstrappedHost, thread: &str) -> RunId {
    let events = host.runtime.event_bus().subscribe();
    let run = start_chat(host, thread);
    waiting(run, events).await;
    run
}

pub(super) fn start_chat(host: &BootstrappedHost, thread: &str) -> RunId {
    use workbench_protocol::{commands::*, ids::*, namespaces::ConversationCommand};
    let message = SendChat {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new(thread).unwrap(),
        submission_id: SubmissionId::new(format!("submission-{thread}")).unwrap(),
        composer_role: ComposerRole::Worker,
        text: "park".into(),
        skills: vec![],
        attachments: vec![],
        model_preference: None,
        fork_seed: None,
    };
    {
        let mut host = host.host.lock().unwrap();
        host.reserve_new_chat_thread(&message).unwrap();
        host.handle_command(
            Command::Conversation(ConversationCommand::SendChat(message)),
            workbench_host::provenance::local_desktop(),
        )
        .unwrap()
        .run_id
        .unwrap()
        .as_str()
        .parse()
        .unwrap()
    }
}

#[tokio::test]
async fn clean_stop_retires_parked_chat_without_terminal_intent() {
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let run = chat(&host, "parked").await;
    let storage = host.storage_config().clone();
    let id = run.to_string();
    let previous = storage::Database::open_read_only(&storage.db_path)
        .unwrap()
        .resume_intent(&id)
        .unwrap()
        .unwrap();
    let meta = metadata(&host);
    let operation = core
        .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
        .unwrap();
    let result = operation.finished().await;
    assert!(
        matches!(result, CleanStopProgress::Sealed { .. }),
        "{result:?}"
    );
    let db = storage::Database::open_read_only(&storage.db_path).unwrap();
    let now = db.resume_intent(&id).unwrap().unwrap();
    let before_payload: serde_json::Value = serde_json::from_str(&previous.payload).unwrap();
    let after_payload: serde_json::Value = serde_json::from_str(&now.payload).unwrap();
    assert_eq!(after_payload["active"], true);
    assert!(after_payload["stop_reason"].is_null());
    assert_eq!(now.incarnation, previous.incarnation);
    assert_eq!(
        after_payload["provider_input"],
        before_payload["provider_input"]
    );
    assert_eq!(
        host.runtime.inspect_agent(run).unwrap().phase,
        event_bus::AgentRunPhase::Waiting
    );
    assert!(
        db.restart_tool_snapshot("restart", &id, &now.incarnation)
            .unwrap()
            .is_some(),
        "exclusion: {:?}",
        rusqlite::Connection::open(&storage.db_path)
            .unwrap()
            .query_row(
                "SELECT reason FROM restart_excluded_members WHERE run_id=?1",
                [&id],
                |r| r.get::<_, String>(0)
            )
    );
}

#[tokio::test]
async fn cold_validation_distinguishes_transaction_changes_from_component_authority() {
    use storage::recovery::restart::clean_stop::{ColdBoot, ColdBootIdentity};
    let model = Arc::new(ColdModel::default());
    // Fixed completion still comes from ColdModel. A configured core (unlike
    // the health-only core) installs the production built-in registry.
    let (_dir, mut host) = boot_configured_composition(
        model.clone(),
        true,
        Some(
            r#"
[providers.fixture]
type = "openai-compatible"
base_url = "http://127.0.0.1:1/v1"
api_key_env = "UNUSED_FIXED_MODEL_KEY"
models = ["restart-fixture"]
default_model = "restart-fixture"
"#,
        ),
    )
    .await;
    let core = RestartCoordinator::new(&host);
    let mut runs = Vec::new();
    for thread in ["first", "second"] {
        let events = host.runtime.event_bus().subscribe();
        let run = start_chat(&host, thread);
        if thread == "first" {
            *model.2.lock().unwrap() = Some(run.to_string());
        }
        model.1.notify_one();
        waiting(run, events).await;
        runs.push(run);
    }
    let [first, second]: [RunId; 2] = runs.try_into().unwrap();
    let sent =
        runtime::AgentModel::checkpoint_provider_input(&*model, &second.to_string()).unwrap();
    assert!(
        sent.request
            .tools
            .iter()
            .any(|tool| tool.name == "plan_read"),
        "{:?}",
        sent.request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>()
    );
    let meta = metadata(&host);
    let operation = core
        .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta.clone())
        .unwrap();
    let result = operation.finished().await;
    assert!(
        matches!(result, CleanStopProgress::Sealed { .. }),
        "{result:?}"
    );
    let storage = host.storage_config();
    let db = storage::Database::open_read_only(&storage.db_path).unwrap();
    let boot = ColdBoot::fixture(ColdBootIdentity {
        db_identity: db.retention_identity().unwrap(),
        config_identity: meta.config_identity,
        epoch: 2,
        build: meta.old_build,
        handoff_version: meta.handoff_version,
        snapshot_version: meta.snapshot_version,
        storage_version: meta.storage_version,
    });
    let [seal] = host
        .runtime
        .inspect_clean_stop_seals(&boot)
        .unwrap()
        .try_into()
        .unwrap();
    let verify = |run: RunId, mismatch: bool| {
        let manifest_id = format!("{}/{}", meta.capture_id, run);
        let saved: runtime::restore::RunRestoreDescriptor = serde_json::from_str(
            &db.run_context(&run.to_string())
                .unwrap()
                .unwrap()
                .config_json,
        )
        .unwrap();
        let authority = CurrentRecoveryAuthority {
            members: std::collections::BTreeMap::from([(
                run,
                runtime::RunConfig {
                    category: saved.category,
                    model_preference: saved.model_preference,
                    load_skills: saved.load_skills,
                    project_root: saved.project_root,
                    interactive: !mismatch && saved.interactive,
                    keep_alive: saved.keep_alive,
                    conversation: true,
                    ..Default::default()
                },
            )]),
        };
        let models = host.runtime.pin_recovery_models(&authority);
        host.runtime
            .validate_clean_stop_component(&boot, &seal, &manifest_id, &authority, &models)
    };
    assert!(matches!(
        verify(first, true),
        Err(runtime::ColdComponentRejection::ComponentNeedsAttention(_))
    ));
    assert!(matches!(verify(first, false),
        Err(runtime::ColdComponentRejection::ComponentNeedsAttention(error))
            if error.to_string().contains("same-build cold effective tool mismatch")));
    let valid = verify(second, false).unwrap();
    assert!(matches!(valid.as_slice(), [tool] if !tool.boundary));
    let calls = model.0.0.load(std::sync::atomic::Ordering::SeqCst);
    let db_write = rusqlite::Connection::open(&storage.db_path).unwrap();
    db_write.execute(
        "UPDATE resume_intents SET payload=json_set(payload, '$.active', json('false'), '$.stop_reason', 'operator_stopped'), revision=revision+1
         WHERE run_id=?1", [first.to_string()],
    ).unwrap();
    for run in [first, second] {
        assert!(
            matches!(verify(run, false), Err(runtime::ColdComponentRejection::TransactionNeedsAttention { restart_id, .. }) if restart_id == seal.id())
        );
    }
    assert_eq!(model.0.0.load(std::sync::atomic::Ordering::SeqCst), calls);
    assert_eq!(model.0.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(!host.runtime.has_planned_restart_handoff());
}

#[tokio::test]
async fn explicit_stop_linearizes_against_clean_capture() {
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let stopped = chat(&host, "stopped-first").await;
    let captured = chat(&host, "captured-first").await;
    let attempt = host.runtime.begin_clean_stop().unwrap();
    host.runtime.stop(stopped, StopScope::Subtree).unwrap();
    assert_eq!(
        host.runtime.wait(stopped).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    let db = storage::Database::open_read_only(&host.storage_config().db_path).unwrap();
    let row = db.resume_intent(&stopped.to_string()).unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&row.payload).unwrap()["stop_reason"],
        "operator_stopped"
    );
    host.runtime
        .interrupt_clean_stop(
            &attempt,
            tokio::time::Instant::now() + std::time::Duration::from_secs(75),
        )
        .unwrap();
    let _capture = host.runtime.reserve_clean_stop_capture(&attempt).unwrap();
    assert!(matches!(
        host.runtime.stop(captured, StopScope::SelfOnly),
        Err(RuntimeError::RestartBusy)
    ));
    // Use the actual internal owner for teardown; no direct terminal shutdown of
    // the captured run is allowed. The previous forced capture isn't reusable.
    let meta = metadata(&host);
    let outcome = core
        .request_clean_stop(&mut host, CleanStopOrigin::Signal, 2, meta)
        .unwrap()
        .finished()
        .await;
    assert!(matches!(
        outcome,
        CleanStopProgress::Unsealed { id: None, .. }
    ));
    let row = db.resume_intent(&captured.to_string()).unwrap().unwrap();
    assert!(
        serde_json::from_str::<serde_json::Value>(&row.payload).unwrap()["stop_reason"].is_null()
    );
}

#[tokio::test]
async fn clean_stop_takes_over_reversible_planned_preparation_without_reopening() {
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let run = chat(&host, "takeover").await;
    let planned = core.request().unwrap();
    core.wait_sealed(planned).await.unwrap();
    let id = planned.public_id().as_str().to_string();
    let mut old = restart_metadata::metadata();
    old.restart_id = id.clone();
    old.capture_id = "planned-capture".into();
    old.storage_version = *storage::supported_schema_versions().unwrap().end();
    host.storage_writer()
        .mutate_restart(
            id.clone(),
            None,
            storage::recovery::restart::RestartMutation::Create(Box::new(old.clone())),
        )
        .unwrap();
    let meta = metadata(&host);
    let stop = core
        .request_clean_stop(&mut host, CleanStopOrigin::Signal, 1, meta.clone())
        .unwrap();
    let duplicate = core
        .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
        .unwrap();
    let result = stop.finished().await;
    assert!(
        matches!(result, CleanStopProgress::Sealed { .. }),
        "{result:?}"
    );
    assert_eq!(duplicate.finished().await, result);
    let db = storage::Database::open_read_only(&host.storage_config().db_path).unwrap();
    let abandoned = db.restart_transaction(&id).unwrap().unwrap();
    assert_eq!(abandoned.metadata, old);
    assert_eq!(
        abandoned.phase,
        storage::recovery::restart::RestartPhase::Aborted
    );
    assert!(
        host.runtime
            .send_message(run, "after takeover".into())
            .is_err()
    );
    assert_eq!(core.0.gate.phase(), HostRestartPhase::ShuttingDown);
    assert!(!core.0.state.lock().unwrap().capture_started);
}

#[derive(Default)]
struct ColdModel(Model, tokio::sync::Notify, std::sync::Mutex<Option<String>>);

#[async_trait::async_trait]
impl runtime::AgentModel for ColdModel {
    fn selected_model(&self, role: runtime::Role, category: Option<&str>) -> String {
        self.0.selected_model(role, category)
    }

    fn requires_admission(&self) -> bool {
        true
    }

    async fn admit(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
    ) -> Result<(), RuntimeError> {
        self.1.notified().await;
        Ok(())
    }

    fn checkpoint_provider_input(&self, run: &str) -> Option<runtime::quiesce::ProviderInput> {
        self.0.checkpoint_provider_input(run)
    }

    fn validate_checkpoint_compatibility(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        pins: &[runtime::RoutePinRecord],
        input: Option<&runtime::quiesce::ProviderInput>,
    ) -> Result<(), RuntimeError> {
        if pins.is_empty() && input.is_some_and(|i| i.request.model == "restart-fixture") {
            Ok(())
        } else {
            Err(RuntimeError::RestartBusy)
        }
    }

    async fn complete(
        &self,
        invocation: &runtime::AgentInvocationContext,
        role: runtime::Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        let omit_plan = self.2.lock().unwrap().as_deref() == Some(&invocation.run_id);
        let visible = tools
            .iter()
            .filter(|tool| {
                tool.name != "apply_patch"
                    && !(omit_plan && matches!(tool.name.as_str(), "plan_read" | "plan_update"))
            })
            .cloned()
            .collect::<Vec<_>>();
        self.0.complete(invocation, role, messages, &visible).await
    }
}
