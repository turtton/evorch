//! Production composition -> Unix management request -> HostRecipeSource -> public coordinator.
//! The producer gate holds capture reversible; cancellation proves the healthy
//! loop resumes. public_restart_cache covers the subsequent cold activation.
use super::{
    Publication, binding, command, compose_planned,
    composed::ComposedCore,
    support::{Conn, serve},
    target,
};
use crate::restart::{RestartPhase, tests::restart_model};
use std::sync::{Arc, OnceLock, atomic::Ordering};
use workbench_protocol::{envelope::ReplyResult, namespaces::lifecycle::restart::*};

fn sample() -> String {
    [
        "local", "-", "resume", "-", "recipe", "-", "sample", "-", "1154",
    ]
    .concat()
}

#[derive(Default)]
struct Model(restart_model::Model, OnceLock<storage::StorageConfig>);

fn seed_legacy_provider_input(config: &storage::StorageConfig, run: &str) {
    let conn = rusqlite::Connection::open(&config.db_path).expect("legacy DB writer");
    let legacy = serde_json::json!({"role":"assistant","content":[{
        "type":"tool_use", "id":"legacy-inventory", "name":"list_agents",
        "input":{"fixture":sample()}
    }]});
    let rows = conn
        .execute(
            "UPDATE resume_intents SET payload=json_insert(payload,
             '$.provider_input.request.messages[#]', json(?1))
         WHERE run_id=?2 AND json_type(payload, '$.provider_input.request.messages')='array'",
            rusqlite::params![legacy.to_string(), run],
        )
        .expect("legacy provider input seeded");
    assert_eq!(
        rows, 1,
        "first round must checkpoint before the second model call"
    );
    let row = storage::Database::open(config)
        .unwrap()
        .resume_intent(run)
        .unwrap()
        .unwrap();
    assert!(
        !storage::resume_intent::validate_replay(&row).unwrap(),
        "legacy input is dirty before the next live write"
    );
}
#[async_trait::async_trait]
impl runtime::AgentModel for Model {
    fn selected_model(&self, role: runtime::Role, task: Option<&str>) -> String {
        runtime::AgentModel::selected_model(&self.0, role, task)
    }
    fn requires_admission(&self) -> bool {
        false
    }
    fn checkpoint_provider_input(&self, run: &str) -> Option<runtime::quiesce::ProviderInput> {
        runtime::AgentModel::checkpoint_provider_input(&self.0, run)
    }
    async fn admit(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
    ) -> Result<(), runtime::RuntimeError> {
        Ok(())
    }
    async fn complete(
        &self,
        invocation: &runtime::AgentInvocationContext,
        role: runtime::Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        let mut response =
            runtime::AgentModel::complete(&self.0, invocation, role, messages, tools).await?;
        if role == runtime::Role::Orchestrator && self.0.0.load(Ordering::SeqCst) == 1 {
            response.message.content = vec![providers::ContentBlock::ToolUse {
                id: "harmless-inventory".into(),
                name: "list_agents".into(),
                input: serde_json::json!({}),
            }];
            response.finish_reason = providers::FinishReason::ToolUse;
        } else if role == runtime::Role::Orchestrator && self.0.0.load(Ordering::SeqCst) == 2 {
            // The safe first tool round is durable. Seed the old exact input while
            // this response is still in flight; storage rechecks it on the next ACK.
            seed_legacy_provider_input(self.1.get().unwrap(), &invocation.run_id);
        }
        Ok(response)
    }
}

async fn chat(
    core: &ComposedCore,
    thread: &str,
    submission: &str,
    role: workbench_host::commands::ComposerRole,
) -> runtime::RunId {
    use workbench_host::commands::{ChatInput, HostCommand, HostEvent};
    let mut events = core.host.runtime.event_bus().subscribe();
    let replies = core.host.host.lock().unwrap().submit_local(
        HostCommand::SendChat(ChatInput {
            submission_id: submission.into(),
            project_root: Some(core.dir.path().canonicalize().unwrap()),
            composer_role: role,
            attachments: vec![],
            thread_id: thread.into(),
            text: "ordinary follow-up".into(),
            skills: vec![],
            model_preference: runtime::ModelPreferenceUpdate::Keep,
            fork_seed: None,
            thread_review: None,
        }),
        &workbench_host::provenance::local_desktop(),
    );
    let run: runtime::RunId = replies
        .iter()
        .find_map(|reply| match reply {
            HostEvent::ChatAccepted { run_id, .. } => run_id.parse().ok(),
            _ => None,
        })
        .expect("chat was not accepted");
    wait_for_turn(&mut events, run).await;
    run
}

async fn wait_for_turn(events: &mut event_bus::EventReceiver, run: runtime::RunId) {
    use event_bus::{AgentRunPhase, EventKind, LifecycleEvent};
    loop {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            events.recv().await.unwrap().kind
            && run_id == run.to_string()
        {
            if to == AgentRunPhase::Waiting {
                return;
            }
            assert!(
                !matches!(
                    to,
                    AgentRunPhase::Error | AgentRunPhase::Stopped | AgentRunPhase::Done
                ),
                "chat became terminal before Waiting"
            );
        }
    }
}

fn intent(core: &ComposedCore, run: runtime::RunId) -> runtime::quiesce::ResumeIntent {
    storage::Database::open(core.host.storage_config())
        .ok()
        .and_then(|db| db.resume_intent(&run.to_string()).ok().flatten())
        .and_then(|row| serde_json::from_str(&row.payload).ok())
        .expect("durable run intent is missing")
}

#[tokio::test]
async fn revoked_goal_does_not_block_public_restart_or_healthy_resume() {
    public_restart_with_revoked_root(true).await;
}

#[tokio::test]
async fn revoked_root_does_not_block_public_restart_with_a_healthy_descendant() {
    public_restart_with_revoked_root(false).await;
}

async fn public_restart_with_revoked_root(with_goal: bool) {
    const CHILD: &str = "EVORCH_1154_RECIPE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // Known-value registration happens only before this fresh child's entry.
        // Do not inherit credentials, or print its request, database, or output.
        let name = std::thread::current()
            .name()
            .expect("named test")
            .to_owned();
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .env_clear()
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD, "1")
            .env("EVORCH_MASKED_TEST_CHILD", "1")
            .env("GH_TOKEN", sample())
            .kill_on_drop(true);
        for key in [
            "PATH",
            "LD_LIBRARY_PATH",
            "EVORCH_PROCESS_GUARD_BUNDLE",
            "TMPDIR",
        ] {
            if let Some(value) = std::env::var_os(key) {
                child.env(key, value);
            }
        }
        let output = child.output().await.expect("isolated recipe child");
        if !output.status.success()
            && String::from_utf8_lossy(&output.stderr)
                .contains("public restart rejected the revoked goal run")
        {
            eprintln!("public restart rejected the revoked goal run");
        }
        assert!(
            output.status.success(),
            "public restart recipe scenario failed"
        );
        return;
    }
    let probe = storage::resume_intent::ResumeIntentRecord {
        run_id: "probe".into(), incarnation: "probe".into(),
        payload: serde_json::json!({"provider_input":{"request":{"messages":[{"role":"assistant","content":sample()}]}}}).to_string(),
    };
    assert!(
        storage::resume_intent::validate_replay(&probe).ok() == Some(false),
        "artificial replay probe was not rejected"
    );
    let model = Arc::new(Model::default());
    let mut core = ComposedCore::with_model(model.clone()).await;
    assert!(model.1.set(core.host.storage_config().clone()).is_ok());
    target(&core).await;
    assert!(
        matches!(compose_planned(&core), Publication::Published),
        "restart composition was not installed"
    );
    core.host.admin.publish_for_test();
    use workbench_host::commands::ComposerRole;
    let revoked = chat(
        &core,
        "revoked",
        "revoked-first",
        ComposerRole::Orchestrator,
    )
    .await;
    let healthy = chat(&core, "healthy", "healthy-first", ComposerRole::Worker).await;
    let first_input = model
        .0
        .1
        .lock()
        .unwrap()
        .get(&healthy.to_string())
        .cloned()
        .expect("healthy input");
    let healthy_incarnation = intent(&core, healthy).incarnation;
    let mut runtime_changes = core.host.runtime.subscribe_restart_state();
    assert!(
        intent(&core, revoked).replay_secret_detected,
        "guard did not revoke the persisted provider input"
    );
    let descendant = if with_goal {
        let goal = core.host.runtime.create_thread_goal(
            "revoked",
            revoked,
            "verify local work".into(),
            vec!["local verification complete".into()],
        );
        assert!(goal.is_ok(), "revoked goal setup failed");
        None
    } else {
        let mut events = core.host.runtime.event_bus().subscribe();
        let child = core
            .host
            .runtime
            .delegate_background_as_child(
                revoked,
                runtime::Role::Worker,
                "healthy descendant",
                runtime::RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .expect("healthy descendant was not registered");
        wait_for_turn(&mut events, child).await;
        Some(child)
    };
    assert!(
        core.host
            .runtime
            .restart_recipe_diagnostic_members()
            .ok()
            .is_some_and(|members| members.iter().any(|member| member.run == revoked)),
        "revoked goal was absent from live graph accounting"
    );
    // Wait for actual snapshot commit completion, never for an elapsed interval.
    loop {
        match core.host.runtime.restart_recipe_inventory() {
            Ok(members) => {
                assert!(
                    members.iter().any(|member| member.run == revoked
                        && member.active
                        && member.goal == with_goal
                        && member.replay_secret_detected),
                    "revoked goal classification lost its live metadata"
                );
                assert!(
                    descendant.is_none_or(|child| members.iter().any(|member| member.run == child
                        && member.parent == Some(revoked)
                        && member.root == revoked
                        && member.active
                        && !member.replay_secret_detected)),
                    "healthy descendant lost its original root in the inventory"
                );
                break;
            }
            Err(runtime::RuntimeError::RestartObservationChanged) => {
                runtime_changes.changed().await.unwrap();
            }
            Err(_) => panic!("live inventory was unavailable"),
        }
    }
    let producer = core.host.restart_producers()[2]
        .try_enter()
        .expect("producer gate");
    let socket = core.dir.sockets().join("recipe-wire");
    let (stop, server) = serve(
        tokio::net::UnixListener::bind(&socket).unwrap(),
        core.backend.clone(),
    );
    let mut conn = Conn::open(&socket, "recipe-restart").await;
    let request = RequestRestart {
        binding: binding(&mut conn, "revoke-and-continue").await,
        confirmed: true,
    };
    let reply = conn
        .call(&command(
            "request",
            RestartCommand::Request(RestartRequest::Planned(request)),
        ))
        .await;
    assert!(
        matches!(reply.result, ReplyResult::Success(_)),
        "public restart rejected the revoked goal run"
    );
    let mut changes = core.driver.restart.subscribe();
    {
        let rendezvous = core.host.runtime.wait_quiesced();
        tokio::pin!(rendezvous);
        loop {
            tokio::select! {
                result = &mut rendezvous => {
                    assert!(result.is_ok(), "public quiesce failed");
                    break;
                }
                changed = changes.changed() => {
                    assert!(changed.is_ok() && !matches!(core.driver.restart.snapshot().phase,
                        RestartPhase::Running | RestartPhase::FailedClosed | RestartPhase::Cancelling),
                        "restart left preparation before rendezvous");
                }
            }
        }
    }
    assert!(
        matches!(
            core.host.runtime.wait(revoked).await,
            Ok(event_bus::AgentRunPhase::Error)
        ),
        "revoked run did not end as Error"
    );
    assert!(
        intent(&core, healthy).incarnation == healthy_incarnation,
        "healthy parked run changed incarnation"
    );
    assert!(
        !intent(&core, revoked).active,
        "revoked run remained active after finalization"
    );
    assert!(
        descendant.is_none_or(|child| {
            let saved = intent(&core, child);
            saved.active && saved.checkpoint.is_some() && !saved.replay_secret_detected
        }),
        "healthy descendant did not checkpoint under the terminal root"
    );
    let attempt = core
        .driver
        .restart
        .snapshot()
        .id
        .expect("accepted restart attempt");
    assert!(
        core.driver.restart.cancel(attempt).is_ok(),
        "reversible capture could not be cancelled"
    );
    drop(producer);
    while core.driver.restart.snapshot().phase != RestartPhase::Running {
        changes.changed().await.unwrap();
    }
    core.host
        .admin
        .wait_operation_inactive("revoke-and-continue")
        .await;
    let mut events = core.host.runtime.event_bus().subscribe();
    let continued = core.host.runtime.continue_goal_with_model_update(
        healthy,
        "Continue the ordinary conversation.".into(),
        runtime::RunConfig::default(),
        runtime::ModelPreferenceUpdate::Keep,
    );
    assert!(
        continued.ok() == Some(healthy),
        "healthy loop did not resume"
    );
    wait_for_turn(&mut events, healthy).await;
    let second_input = model
        .0
        .1
        .lock()
        .unwrap()
        .get(&healthy.to_string())
        .cloned()
        .expect("resumed healthy input");
    assert!(
        second_input
            .request
            .messages
            .starts_with(&first_input.request.messages)
            && second_input.affinity_key == first_input.affinity_key,
        "healthy resume changed its sent prefix or affinity"
    );
    assert!(
        intent(&core, healthy).incarnation == healthy_incarnation,
        "healthy resume minted an incarnation"
    );
    assert!(
        intent(&core, revoked).replay_secret_detected && !intent(&core, revoked).active,
        "cancelled restart revived the revoked run"
    );
    // Negative control: unsupported authority on a healthy run is still refused.
    assert!(
        core.host
            .runtime
            .create_thread_goal(
                "healthy",
                healthy,
                "retain goal authority".into(),
                vec!["verify authority".into()]
            )
            .is_ok(),
        "healthy goal setup failed"
    );
    let request = RequestRestart {
        binding: binding(&mut conn, "healthy-goal-control").await,
        confirmed: true,
    };
    let refused = conn
        .call(&command(
            "healthy-goal-request",
            RestartCommand::Request(RestartRequest::Planned(request)),
        ))
        .await;
    assert!(
        !matches!(refused.result, ReplyResult::Success(_)),
        "healthy goal authority was bypassed"
    );
    if let Some(child) = descendant {
        core.host.runtime.cancel(child).unwrap();
        core.host.runtime.wait(child).await.unwrap();
    }
    stop.send(true).unwrap();
    server.abort();
    assert!(
        core.host.shutdown().await.is_ok(),
        "recipe host shutdown failed"
    );
}

#[tokio::test]
async fn revoked_goal_is_finished_at_quiesce_and_cancel_resumes_the_healthy_run() {
    quiesce_with_revoked_root(true).await;
}

#[tokio::test]
async fn revoked_root_is_finished_at_quiesce_with_a_healthy_descendant_checkpointed() {
    quiesce_with_revoked_root(false).await;
}

async fn quiesce_with_revoked_root(with_goal: bool) {
    const CHILD: &str = "EVORCH_1154_RECIPE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // Known-value registration happens only before this fresh child's entry.
        // Do not inherit credentials, or print its request, database, or output.
        let name = std::thread::current()
            .name()
            .expect("named test")
            .to_owned();
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .env_clear()
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD, "1")
            .env("EVORCH_MASKED_TEST_CHILD", "1")
            .env("GH_TOKEN", sample())
            .kill_on_drop(true);
        for key in [
            "PATH",
            "LD_LIBRARY_PATH",
            "EVORCH_PROCESS_GUARD_BUNDLE",
            "TMPDIR",
        ] {
            if let Some(value) = std::env::var_os(key) {
                child.env(key, value);
            }
        }
        let output = child.output().await.expect("isolated recipe child");
        if !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains("quiesce failed")
        {
            eprintln!("quiesce failed");
        }
        assert!(
            output.status.success(),
            "public restart recipe scenario failed"
        );
        return;
    }
    let probe = storage::resume_intent::ResumeIntentRecord {
        run_id: "probe".into(), incarnation: "probe".into(),
        payload: serde_json::json!({"provider_input":{"request":{"messages":[{"role":"assistant","content":sample()}]}}}).to_string(),
    };
    assert!(
        storage::resume_intent::validate_replay(&probe).ok() == Some(false),
        "artificial replay probe was not rejected"
    );
    let model = Arc::new(Model::default());
    let mut core = ComposedCore::with_model(model.clone()).await;
    assert!(model.1.set(core.host.storage_config().clone()).is_ok());
    use workbench_host::commands::ComposerRole;
    let revoked = chat(
        &core,
        "revoked",
        "revoked-first",
        ComposerRole::Orchestrator,
    )
    .await;
    let healthy = chat(&core, "healthy", "healthy-first", ComposerRole::Worker).await;
    let first_input = model
        .0
        .1
        .lock()
        .unwrap()
        .get(&healthy.to_string())
        .cloned()
        .expect("healthy input");
    let healthy_incarnation = intent(&core, healthy).incarnation;
    let mut runtime_changes = core.host.runtime.subscribe_restart_state();
    assert!(
        intent(&core, revoked).replay_secret_detected,
        "guard did not revoke the persisted provider input"
    );
    let descendant = if with_goal {
        let goal = core.host.runtime.create_thread_goal(
            "revoked",
            revoked,
            "verify local work".into(),
            vec!["local verification complete".into()],
        );
        assert!(goal.is_ok(), "revoked goal setup failed");
        None
    } else {
        let mut events = core.host.runtime.event_bus().subscribe();
        let child = core
            .host
            .runtime
            .delegate_background_as_child(
                revoked,
                runtime::Role::Worker,
                "healthy descendant",
                runtime::RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .expect("healthy descendant was not registered");
        wait_for_turn(&mut events, child).await;
        Some(child)
    };
    assert!(
        core.host
            .runtime
            .restart_recipe_diagnostic_members()
            .ok()
            .is_some_and(|members| members.iter().any(|member| member.run == revoked)),
        "revoked goal was absent from live graph accounting"
    );
    // Wait for actual snapshot commit completion, never for an elapsed interval.
    loop {
        match core.host.runtime.restart_recipe_inventory() {
            Ok(members) => {
                assert!(
                    members.iter().any(|member| member.run == revoked
                        && member.active
                        && member.goal == with_goal
                        && member.replay_secret_detected),
                    "revoked goal classification lost its live metadata"
                );
                assert!(
                    descendant.is_none_or(|child| members.iter().any(|member| member.run == child
                        && member.parent == Some(revoked)
                        && member.root == revoked
                        && member.active
                        && !member.replay_secret_detected)),
                    "healthy descendant lost its original root in the inventory"
                );
                break;
            }
            Err(runtime::RuntimeError::RestartObservationChanged) => {
                runtime_changes.changed().await.unwrap();
            }
            Err(_) => panic!("live inventory was unavailable"),
        }
    }
    let gate = core.host.host.lock().unwrap().service().restart_gate();
    let quiesce = crate::restart::tests::host_quiesce::HostQuiesce::begin(
        &core.host.runtime,
        &gate,
        core.host.restart_producers(),
        1,
    )
    .expect("quiesce begins with a revoked run");
    assert!(
        core.host.runtime.wait_quiesced().await.is_ok(),
        "quiesce failed"
    );
    assert!(
        matches!(
            core.host.runtime.wait(revoked).await,
            Ok(event_bus::AgentRunPhase::Error)
        ),
        "revoked run did not end as Error"
    );
    assert!(
        intent(&core, healthy).incarnation == healthy_incarnation,
        "healthy parked run changed incarnation"
    );
    assert!(
        !intent(&core, revoked).active,
        "revoked run remained active after finalization"
    );
    assert!(
        descendant.is_none_or(|child| {
            let saved = intent(&core, child);
            saved.active && saved.checkpoint.is_some() && !saved.replay_secret_detected
        }),
        "healthy descendant did not checkpoint under the terminal root"
    );
    assert!(
        quiesce.cancel().is_ok(),
        "reversible quiesce could not be cancelled"
    );
    assert_eq!(gate.phase(), runtime::quiesce::HostRestartPhase::Open);
    let mut events = core.host.runtime.event_bus().subscribe();
    let continued = core.host.runtime.continue_goal_with_model_update(
        healthy,
        "Continue the ordinary conversation.".into(),
        runtime::RunConfig::default(),
        runtime::ModelPreferenceUpdate::Keep,
    );
    assert!(
        continued.ok() == Some(healthy),
        "healthy loop did not resume"
    );
    wait_for_turn(&mut events, healthy).await;
    let second_input = model
        .0
        .1
        .lock()
        .unwrap()
        .get(&healthy.to_string())
        .cloned()
        .expect("resumed healthy input");
    assert!(
        second_input
            .request
            .messages
            .starts_with(&first_input.request.messages)
            && second_input.affinity_key == first_input.affinity_key,
        "healthy resume changed its sent prefix or affinity"
    );
    assert!(
        intent(&core, healthy).incarnation == healthy_incarnation,
        "healthy resume minted an incarnation"
    );
    assert!(
        intent(&core, revoked).replay_secret_detected && !intent(&core, revoked).active,
        "cancelled restart revived the revoked run"
    );
    // The resumed healthy run still accepts goal authority.
    assert!(
        core.host
            .runtime
            .create_thread_goal(
                "healthy",
                healthy,
                "retain goal authority".into(),
                vec!["verify authority".into()]
            )
            .is_ok(),
        "healthy goal setup failed"
    );
    if let Some(child) = descendant {
        core.host.runtime.cancel(child).unwrap();
        core.host.runtime.wait(child).await.unwrap();
    }
    assert!(
        core.host.shutdown().await.is_ok(),
        "recipe host shutdown failed"
    );
}
