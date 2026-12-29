use super::*;
use crate::{AgentInvocationContext, AgentModel, AgentRuntime, Role, RunConfig, RuntimeError};
use event_bus::{AgentRunPhase, EventBus, EventKind, LifecycleEvent};
use providers::{
    ChatRequest, ChatResponse, ContentBlock, FinishReason, Message, ToolSpec,
    sdk_boundary::{BoundaryFact, BoundaryFactKind},
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{Notify, Semaphore};

/// The old and the new build a restart fact names.
type RestartBuilds = (Option<String>, Option<String>);

struct WaitModel {
    targets: Mutex<Option<(RunId, Option<RunId>)>>,
    requested_wait: AtomicBool,
    child_release: Semaphore,
    child_entered: Notify,
    parent_resumed: Notify,
    inputs: Mutex<BTreeMap<String, Vec<ProviderInput>>>,
    /// The continuation boundary each request of a run carried, in request order.
    boundaries: Mutex<BTreeMap<String, Vec<Option<Vec<BoundaryFactKind>>>>>,
    /// The old and the new build the restart fact of each request named, in request order.
    restart_builds: Mutex<BTreeMap<String, Vec<Option<RestartBuilds>>>>,
    /// Fails the root's next request after its first, once, as a refused attempt would.
    fail_next: AtomicBool,
}
#[async_trait::async_trait]
impl AgentModel for WaitModel {
    fn validate_checkpoint_compatibility(
        &self,
        invocation: &AgentInvocationContext,
        _: Role,
        pins: &[crate::RoutePinRecord],
        input: Option<&ProviderInput>,
    ) -> Result<(), RuntimeError> {
        assert!(pins.is_empty());
        assert!(
            input.is_none_or(|i| i.request.model == "test" && i.affinity_key == invocation.run_id)
        );
        Ok(())
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }
    fn checkpoint_provider_input(&self, key: &str) -> Option<ProviderInput> {
        self.inputs.lock().unwrap().get(key)?.last().cloned()
    }
    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        _: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        let input = ProviderInput {
            profile: "test".into(),
            protocol: model::ApiProtocol::OpenAiCompletions,
            edit_tool: config::EditToolConfig::Edit,
            affinity_key: invocation.run_id.clone(),
            replay: None,
            request: ChatRequest {
                sdk_boundary: None,
                model: "test".into(),
                messages: messages.to_vec(),
                tools: tools.to_vec(),
                tool_choice: None,
                temperature: None,
                max_tokens: None,
                reasoning_effort: None,
                service_tier: None,
                output_schema: None,
                observation: None,
                responses_replay: None,
                access_program: None,
            },
        };
        self.inputs
            .lock()
            .unwrap()
            .entry(invocation.run_id.clone())
            .or_default()
            .push(input);
        self.boundaries
            .lock()
            .unwrap()
            .entry(invocation.run_id.clone())
            .or_default()
            .push(
                invocation
                    .sdk_boundary
                    .as_ref()
                    .map(|boundary| boundary.kinds()),
            );
        self.restart_builds
            .lock()
            .unwrap()
            .entry(invocation.run_id.clone())
            .or_default()
            .push(invocation.sdk_boundary.as_ref().and_then(|boundary| {
                boundary.facts().iter().find_map(|fact| match fact {
                    BoundaryFact::Planned(fact) | BoundaryFact::Cold(fact) => {
                        Some((fact.old_build.clone(), fact.new_build.clone()))
                    }
                    _ => None,
                })
            }));
        let (root, child) = self.targets.lock().unwrap().unwrap();
        let first = invocation.run_id == root.to_string()
            && !self.requested_wait.swap(true, Ordering::SeqCst);
        if invocation.run_id == root.to_string() && !first {
            self.parent_resumed.notify_one();
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err(RuntimeError::Model {
                    reason: "injected failure".into(),
                });
            }
        }
        if child.is_some_and(|child| invocation.run_id == child.to_string()) {
            self.child_entered.notify_one();
            self.child_release.acquire().await.unwrap().forget();
        }
        Ok(ChatResponse {
            message: Message {
                role: providers::Role::Assistant,
                content: if first {
                    child
                        .map_or_else(
                            || vec![("wait-question", json!({}))],
                            |child| {
                                vec![
                                    (
                                        "wait-all",
                                        json!({"run_ids":[child.to_string()],"mode":"all"}),
                                    ),
                                    ("wait-legacy", json!({"run_id":child.to_string()})),
                                ]
                            },
                        )
                        .into_iter()
                        .map(|(id, input)| ContentBlock::ToolUse {
                            id: id.into(),
                            name: "wait".into(),
                            input,
                        })
                        .collect()
                } else {
                    vec![ContentBlock::Text {
                        text: "done".into(),
                    }]
                },
            },
            usage: Default::default(),
            usage_reported: true,
            finish_reason: if first {
                FinishReason::ToolUse
            } else {
                FinishReason::Stop
            },
        })
    }
}

fn process_with_store(
    config: &storage::StorageConfig,
    storage: &storage::Storage,
    model: Arc<WaitModel>,
) -> AgentRuntime {
    let bus = Arc::new(EventBus::new(256));
    AgentRuntime::new(bus.clone(), Arc::new(tools::ToolExecutor::new(bus)), model)
        .with_run_store(RunStore::open(config, storage.handle()).unwrap())
}

fn process(
    config: &storage::StorageConfig,
    storage: &storage::Storage,
    model: Arc<WaitModel>,
) -> AgentRuntime {
    let runtime = process_with_store(config, storage, model);
    runtime.install_planned_recovery_fixture().unwrap();
    runtime
}

fn process_built(
    config: &storage::StorageConfig,
    storage: &storage::Storage,
    model: Arc<WaitModel>,
    (old_build, successor_build): (&str, &str),
) -> AgentRuntime {
    let runtime = process_with_store(config, storage, model);
    runtime
        .install_planned_recovery_fixture_with_metadata(
            old_build,
            successor_build,
            Default::default(),
        )
        .unwrap();
    runtime
}

fn graph_evidence(
    config: &storage::StorageConfig,
) -> (
    Vec<storage::recovery::RecoveryManifestRecord>,
    Vec<storage::recovery::RecoveryClaim>,
) {
    let db = storage::Database::open(config).unwrap();
    (
        db.recovery_manifests()
            .unwrap()
            .into_iter()
            .map(|load| load.record.unwrap())
            .collect(),
        db.recovery_claims().unwrap(),
    )
}

#[derive(Clone, Copy, Debug)]
enum ResumePath {
    Activate,
    HumanAfterAck,
    Unarchive,
    RetainedQuestionSend,
    RetainedStop,
    RetainedShutdown,
    FailedAttemptThenContinue,
    /// The planned restart of a build that differs from the one that stopped the run.
    NamedBuilds,
}

const ARCHIVED: &str = "archived-wait-cache";

fn set_archive_state(
    storage: &storage::Storage,
    project: &std::path::Path,
    run: RunId,
    archived: bool,
    revision: u64,
) {
    storage
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: ARCHIVED.into(),
            project_id: Some("archive-test".into()),
            project_root: Some(project.to_str().unwrap().into()),
            root_run_id: Some(run.to_string()),
            archived: Some(archived),
            archive_revision: revision,
            ..Default::default()
        }])
        .unwrap();
}

async fn assert_recovery_cache(path: ResumePath) {
    let human_after_c3 = matches!(path, ResumePath::HumanAfterAck);
    let question_send = matches!(path, ResumePath::RetainedQuestionSend);
    let archived = matches!(
        path,
        ResumePath::Unarchive
            | ResumePath::RetainedQuestionSend
            | ResumePath::RetainedStop
            | ResumePath::RetainedShutdown
    );
    let dir = test_socket_dir::SplitDir::new();
    let project = dir.path().canonicalize().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("recovery-cache.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let model = Arc::new(WaitModel {
        targets: Mutex::new(None),
        requested_wait: AtomicBool::new(false),
        child_release: Semaphore::new(0),
        child_entered: Notify::new(),
        parent_resumed: Notify::new(),
        inputs: Mutex::default(),
        boundaries: Mutex::default(),
        restart_builds: Mutex::default(),
        fail_next: AtomicBool::new(matches!(path, ResumePath::FailedAttemptThenContinue)),
    });
    let builds = if matches!(path, ResumePath::NamedBuilds) {
        ("build-that-stopped", "build-that-restored")
    } else {
        ("fixture-build", "fixture-build")
    };
    let runtime = process_built(&config, &storage, model.clone(), builds);
    let mut events = runtime.shared.bus.subscribe();
    let current = if archived {
        RunConfig {
            project_root: Some(project.clone()),
            conversation: true,
            interactive: true,
            keep_alive: true,
            ..Default::default()
        }
    } else {
        RunConfig::default()
    };
    let root = if archived {
        runtime
            .delegate_chat(ARCHIVED, Role::Orchestrator, "work".into(), current.clone())
            .unwrap()
    } else {
        let root = runtime.reserve_run_id();
        runtime
            .spawn_reserved(root, None, Role::Orchestrator, "work", current.clone())
            .unwrap();
        root
    };
    let question = question_send.then(|| {
        runtime
            .request_user_question(root, "Unanswered choice".into(), vec![], false)
            .unwrap()
    });
    let child = (!question_send).then(|| {
        runtime
            .delegate_background_as_child(root, Role::Worker, "child", RunConfig::default())
            .unwrap()
    });
    *model.targets.lock().unwrap() = Some((root, child));
    loop {
        let event = events.recv().await.unwrap();
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            ref run_id,
            to: AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped,
            ..
        }) = event.kind
        {
            assert_ne!(*run_id, root.to_string(), "root ended before starting wait");
        }
        if matches!(event.kind, EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to: AgentRunPhase::Waiting, ..
        }) if run_id == root.to_string())
        {
            break;
        }
    }
    if child.is_some() {
        model.child_entered.notified().await;
    }
    // A run the handoff never captured: it ended before the restart and is continued after it.
    let independent = matches!(
        path,
        ResumePath::Activate | ResumePath::FailedAttemptThenContinue
    )
    .then(|| {
        let chat = RunConfig {
            project_root: Some(project.clone()),
            conversation: true,
            interactive: true,
            keep_alive: true,
            ..Default::default()
        };
        let other = runtime
            .delegate_chat(
                "independent-chat",
                Role::Worker,
                "other work".into(),
                chat.clone(),
            )
            .unwrap();
        (other, chat)
    });
    if let Some((other, _)) = &independent {
        loop {
            let event = events.recv().await.unwrap();
            if matches!(event.kind, EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id, to: AgentRunPhase::Waiting, ..
            }) if run_id == other.to_string())
            {
                break;
            }
        }
        runtime.cancel(*other).unwrap();
        let _ = runtime.wait(*other).await;
    }
    let mut changed = runtime.shared.quiesce.subscribe();
    runtime.request_quiesce();
    loop {
        assert!(
            !matches!(runtime.quiesce_state(), QuiesceState::Failed { .. }),
            "{:?}",
            runtime.quiesce_state()
        );
        if runtime.resume_intents().unwrap().iter().any(|i| {
            i.run_id == root
                && i.checkpoint.as_ref().is_some_and(|c| {
                    c.boundary == crate::checkpoint::CheckpointBoundary::ToolsWaiting
                })
        }) {
            break;
        }
        changed.changed().await.unwrap();
    }
    // Cancellation is deliberately after the durable parent ACK: whether the
    // child completes cannot determine the checkpoint boundary by scheduling.
    if let Some(child) = child {
        runtime.cancel(child).unwrap();
        let _ = runtime.wait(child).await;
    }
    runtime.wait_quiesced().await.unwrap();
    let fence = runtime.fence_dispatch_restart().await.unwrap();
    runtime.drain_dispatch_tails(&fence).await.unwrap();
    let archive_identity = archived.then(|| {
        set_archive_state(&storage, &project, root, true, 1);
        storage::Database::open(&config)
            .unwrap()
            .archived_waiting_thread(ARCHIVED, &root.to_string())
            .unwrap()
            .unwrap()
    });
    let records = runtime
        .capture_recovery_records(
            &fence,
            &BTreeMap::from([(
                root,
                RecoveryRecipe {
                    settings_reference: crate::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                    policy: archive_identity
                        .clone()
                        .map_or(ResumePolicy::CoreOwned, |thread| {
                            ResumePolicy::CoreOwnedArchivedWaiting { thread }
                        }),
                    goal_id: None,
                    lane: None,
                    descriptor: None,
                },
            )]),
        )
        .unwrap();
    let captured = records.iter().find(|r| r.run_id == root).unwrap();
    assert_eq!(captured.waits.len(), if question_send { 1 } else { 2 });
    if question_send {
        assert!(captured.waits[0].targets.is_empty());
    }
    runtime.save_recovery_graph("wire-cache", &records).unwrap();
    let prefix = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_bundle(root)
        .unwrap()
        .unwrap();
    let before = model.inputs.lock().unwrap()[&root.to_string()][0].clone();
    drop(changed);
    drop(runtime);
    storage.close();
    // Reopen the writer, not merely another reader of the same open handle.
    let storage = storage::Storage::open(config.clone()).unwrap();
    let runtime = process_built(&config, &storage, model.clone(), builds);
    if let Some(thread) = archive_identity {
        let plan = runtime.recovery_plan().unwrap();
        assert_eq!(plan.components.len(), 1, "{plan:?}");
        let manifest = &plan.components[0].manifest_id;
        let reservation = runtime.reserve_automatic_activation(manifest).unwrap();
        assert!(
            runtime
                .retain_planned_archived_waiting(manifest, &reservation, thread)
                .unwrap()
        );
        drop(reservation);
        assert_eq!(
            runtime.inspect_agent(root).unwrap().phase,
            AgentRunPhase::Waiting
        );
        assert_eq!(model.inputs.lock().unwrap()[&root.to_string()].len(), 1);
        assert_eq!(runtime.retained_waiting_family(ARCHIVED)[0].0, root);
        let incarnation = runtime.run_incarnation(root).unwrap();
        assert!(
            deliver_retained_fixture(
                &runtime,
                root,
                incarnation.clone(),
                2,
                current.clone(),
                None
            )
            .is_err()
        );
        set_archive_state(&storage, &project, root, false, 2);
        match path {
            ResumePath::RetainedStop => {
                // A mark on a retained (archived, Waiting) root is never shown nor accepted.
                runtime.mark_automatic_wake_for_test(root);
                assert_eq!(runtime.automatic_wake_failure(root), None);
                assert!(
                    runtime
                        .list_agents()
                        .iter()
                        .find(|agent| agent.run_id == root)
                        .is_some_and(|agent| agent.automatic_wake_failure.is_none())
                );
                assert_retained_stop(&runtime, &config, &model, root, &incarnation, current);
                return;
            }
            ResumePath::RetainedShutdown => {
                assert_retained_shutdown(&runtime, &config, &model, root, &incarnation, current)
                    .await;
                drop(runtime);
                storage.close();
                let storage = storage::Storage::open(config.clone()).unwrap();
                let cold = process_with_store(&config, &storage, model.clone())
                    .with_learning_origin(crate::learning_jobs::current_origin(
                        crate::learning_jobs::LearningOriginKind::Core,
                        Some("archive-cache-test".into()),
                    ));
                assert!(!cold.has_planned_restart_handoff());
                cold.quarantine_cold_restarts().unwrap();
                cold.quarantine_cold_learning_from_proc().unwrap();
                assert!(cold.recovery_plan().unwrap().components.is_empty());
                assert!(cold.list_agents().is_empty());
                assert_eq!(model.inputs.lock().unwrap()[&root.to_string()].len(), 1);
                return;
            }
            _ => (),
        }
        if question_send {
            assert!(
                deliver_retained_fixture(
                    &runtime,
                    root,
                    incarnation.clone(),
                    2,
                    current.clone(),
                    None
                )
                .unwrap()
                .is_none(),
                "Continue has no child completion to deliver"
            );
        }
        // A retained wake keeps the checkpoint of its wait, which its recovery reads; only the
        // recovery Continue of a run that is not retained drops the one it replaces.
        let stored_checkpoint = || {
            let row = storage::Database::open(&config)
                .unwrap()
                .resume_intent(&root.to_string())
                .unwrap()
                .unwrap();
            ResumeIntent::decode(row).unwrap().checkpoint
        };
        let waiting = stored_checkpoint().expect("the retained wait has a checkpoint");
        assert_eq!(
            waiting.boundary,
            crate::checkpoint::CheckpointBoundary::ToolsWaiting
        );
        deliver_retained_fixture(
            &runtime,
            root,
            incarnation.clone(),
            2,
            current.clone(),
            question_send.then(|| ("new human input".into(), crate::ModelPreferenceUpdate::Keep)),
        )
        .unwrap();
        model.parent_resumed.notified().await;
        assert_eq!(stored_checkpoint(), Some(waiting));
        if let Some(question) = &question {
            assert!(
                runtime
                    .user_question(&question.id)
                    .unwrap()
                    .unwrap()
                    .is_pending()
            );
        }
        assert!(
            deliver_retained_fixture(
                &runtime,
                root,
                incarnation.clone(),
                2,
                current.clone(),
                None
            )
            .is_err()
        );
        assert!(runtime.retained_waiting_family(ARCHIVED).is_empty());
        runtime.cancel(root).unwrap();
        let _ = runtime.wait(root).await;
        drop(runtime);
        storage.close();
    } else {
        let leases = storage::shared_with_wait(
            &config.db_path,
            &dir.path().join("ownership"),
            std::time::Duration::ZERO,
        )
        .unwrap();
        let startup = leases
            .recovery_startup_complete(&config.db_path, &dir.path().join("ownership"))
            .unwrap();
        let plan = runtime.recovery_plan().unwrap();
        assert_eq!(plan.components.len(), 1, "{plan:?}");
        let mut paused = runtime
            .prepare_component(&plan.components[0], startup, &dir.path().join("ownership"))
            .unwrap();
        runtime
            .restore_relations_and_continuations(&mut paused)
            .unwrap();
        let authority = crate::CurrentRecoveryAuthority {
            members: BTreeMap::from([(root, current.clone())]),
        };
        if human_after_c3 {
            let execution = runtime.execution_snapshot(root).unwrap();
            runtime.on_execution(
                crate::runtime::HookPoint::RecoveryActivated,
                &execution,
                || {
                    panic!("c3: FULL activation ACK before publication");
                },
            );
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let reservation = runtime
                        .reserve_automatic_activation(&(paused).claim().manifest_id)
                        .unwrap();
                    runtime.activate_component(paused, authority, reservation)
                }))
                .is_err()
            );
            assert!(runtime.list_agents().is_empty());
            assert_eq!(model.inputs.lock().unwrap()[&root.to_string()].len(), 1);
            drop(runtime);
            storage.close();
            let storage = storage::Storage::open(config.clone()).unwrap();
            let runtime = process(&config, &storage, model.clone());
            let plan = runtime.recovery_plan().unwrap();
            assert!(plan.components.is_empty());
            for reason in [
                RecoveryReason::SupersededManifest,
                RecoveryReason::NoCommittedManifest,
            ] {
                assert!(
                    plan.report.skipped.iter().any(|s| s.reason == reason),
                    "{plan:?}"
                );
            }
            let evidence = graph_evidence(&config);
            runtime
                .continue_goal(root, "human Continue".into(), current)
                .unwrap();
            model.parent_resumed.notified().await;
            assert_eq!(graph_evidence(&config), evidence);
            assert!(
                runtime
                    .list_agents()
                    .iter()
                    .all(|a| Some(a.run_id) != child)
            );
            runtime.cancel(root).unwrap();
            let _ = runtime.wait(root).await;
            drop(runtime);
            storage.close();
        } else {
            ({
                let reservation = runtime
                    .reserve_automatic_activation(&(paused).claim().manifest_id)
                    .unwrap();
                runtime.activate_component(paused, authority, reservation)
            })
            .unwrap()
            .1
            .release();
            let evidence = graph_evidence(&config);
            model.parent_resumed.notified().await;
            assert_eq!(graph_evidence(&config), evidence);
            if let Some((other, chat)) = &independent {
                let mut events = runtime.shared.bus.subscribe();
                runtime
                    .continue_goal(*other, "go on".into(), chat.clone())
                    .unwrap();
                // Neither the capture nor the activation named it: no restart is its fact.
                loop {
                    let event = events.recv().await.unwrap();
                    if matches!(event.kind, EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                        run_id, to: AgentRunPhase::Waiting, ..
                    }) if run_id == other.to_string())
                    {
                        break;
                    }
                }
                assert_eq!(
                    model.boundaries.lock().unwrap()[&other.to_string()],
                    [None, None],
                    "a run on the same successor that no activation named"
                );
            }
            if matches!(path, ResumePath::FailedAttemptThenContinue) {
                // The first request after the restart was refused: the run ended in Error.
                // Continue it in the same core.
                let _ = runtime.wait(root).await;
                runtime
                    .continue_goal(root, "human Continue".into(), current.clone())
                    .unwrap();
                model.parent_resumed.notified().await;
                let boundaries = model.boundaries.lock().unwrap()[&root.to_string()].clone();
                assert_eq!(boundaries.len(), 3, "{boundaries:?}");
                assert_eq!(
                    boundaries[1],
                    Some(vec![BoundaryFactKind::Planned, BoundaryFactKind::Seal])
                );
                let again = boundaries[2].clone().unwrap_or_default();
                assert!(
                    !again.contains(&BoundaryFactKind::Planned)
                        && !again.contains(&BoundaryFactKind::Cold),
                    "the restart was used up by the refused attempt: {again:?}"
                );
                runtime.cancel(root).unwrap();
                let _ = runtime.wait(root).await;
                drop(runtime);
                storage.close();
                return;
            }
            assert!(runtime.list_agents().iter().any(|a| Some(a.run_id) == child
                && matches!(
                    a.phase,
                    AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                )));
            runtime.cancel(root).unwrap();
            let _ = runtime.wait(root).await;
            drop(runtime);
            storage.close();
        }
    }
    let inputs = model.inputs.lock().unwrap().clone();
    if let Some(child) = child {
        assert_eq!(
            inputs[&child.to_string()].len(),
            1,
            "child was not replayed"
        );
    }
    assert_eq!(inputs[&root.to_string()].len(), 2);
    let boundaries = model.boundaries.lock().unwrap().clone();
    // The restored run's first request carries what its own activation established and nothing
    // else. After a planned activation that is the planned restart and the seal of the wait.
    // After the interrupted activation, a human Continue released the wait (no seal) and no
    // activation named the run, so it carries no restart at all. The request before the
    // restart and every later one carry no boundary.
    let expected = if human_after_c3 {
        None
    } else {
        Some(vec![BoundaryFactKind::Planned, BoundaryFactKind::Seal])
    };
    assert_eq!(boundaries[&root.to_string()], [None, expected]);
    // The restart fact of the restored run's first request names the builds of the adopted
    // transaction, which the last component's adoption had already completed. Nothing but
    // the transaction's own record can name them: no tool evidence was consumed.
    let named = matches!(path, ResumePath::NamedBuilds).then(|| {
        (
            Some("build-that-stopped".to_owned()),
            Some("build-that-restored".to_owned()),
        )
    });
    let restart_builds = model.restart_builds.lock().unwrap().clone();
    if matches!(path, ResumePath::NamedBuilds) {
        assert_eq!(restart_builds[&root.to_string()], [None, named]);
    } else {
        assert_eq!(restart_builds[&root.to_string()][0], None);
    }
    let after = &inputs[&root.to_string()][1];
    assert_eq!(after.profile, before.profile);
    assert_eq!(after.protocol, before.protocol);
    assert_eq!(after.affinity_key, before.affinity_key);
    let saved: Vec<Message> = serde_json::from_str(&prefix.record.messages_json).unwrap();
    assert_eq!(&after.request.messages[..saved.len()], saved);
    let outcomes: Vec<_> = after
        .request
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| {
            if let ContentBlock::ToolResult { is_error, .. } = b {
                Some(*is_error)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        outcomes,
        vec![human_after_c3; if question_send { 1 } else { 2 }]
    );
    let submissions: Vec<_> = after
        .request
        .messages
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text {text} if text == if question_send { "new human input" } else { "human Continue" }))
                .then_some(i)
        })
        .collect();
    if human_after_c3 || question_send {
        assert_eq!(submissions.len(), 1);
        let last_result = after
            .request
            .messages
            .iter()
            .rposition(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
            })
            .unwrap();
        assert!(last_result < submissions[0]);
    } else {
        assert!(submissions.is_empty());
    }
    if question_send {
        let results: Vec<_> = after
            .request
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    ..
                } => Some((tool_call_id.as_str(), content)),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, "wait-question");
        assert!(
            serde_json::to_string(results[0].1)
                .unwrap()
                .contains("user_input_ready")
        );
    }
    crate::recovery_cache_test_support::assert_wait_cache(
        &before.request,
        &after.request,
        if question_send {
            &["wait-question"]
        } else {
            &["wait-all", "wait-legacy"]
        },
    )
    .await;
}

#[tokio::test]
async fn tools_waiting_cache_survives_file_close_reopen_and_component_activation() {
    assert_recovery_cache(ResumePath::Activate).await;
}

// Given: the same planned handoff onto a build named differently from the one that stopped the
//        run (its last component's adoption completes the restart transaction)
// When: the restored run's wait ends and its first request is made
// Then: the restart fact the request carries names the old and the new build of that
//       transaction, with no catalog evidence behind it
#[tokio::test]
async fn a_planned_restart_names_its_builds_after_the_last_component_is_adopted() {
    assert_recovery_cache(ResumePath::NamedBuilds).await;
}

#[tokio::test]
async fn tools_waiting_cache_survives_c3_file_reopen_and_explicit_continue_without_replay() {
    assert_recovery_cache(ResumePath::HumanAfterAck).await;
}

#[tokio::test]
async fn archived_waiting_releases_original_child_waits_only_once_after_unarchive() {
    assert_recovery_cache(ResumePath::Unarchive).await;
}

#[tokio::test]
async fn retained_send_interrupts_targetless_wait_and_appends_input_after_the_result() {
    assert_recovery_cache(ResumePath::RetainedQuestionSend).await;
}

#[tokio::test]
async fn retained_stop_busy_does_not_cancel_capture_and_failed_retirement_is_retryable() {
    assert_recovery_cache(ResumePath::RetainedStop).await;
}

fn deliver_retained_fixture(
    runtime: &AgentRuntime,
    root: RunId,
    incarnation: String,
    revision: u64,
    current: RunConfig,
    input: Option<(String, crate::ModelPreferenceUpdate)>,
) -> Result<Option<RunId>, RuntimeError> {
    runtime.deliver_retained_archived_waiting_prepared(
        root,
        incarnation,
        revision,
        || Ok((current, input)),
        std::convert::identity,
    )
}

#[tokio::test]
async fn retained_shutdown_without_boundary_waits_for_registration_after_writer_ack() {
    assert_recovery_cache(ResumePath::RetainedShutdown).await;
}

fn assert_retained_stop(
    runtime: &AgentRuntime,
    config: &storage::StorageConfig,
    model: &WaitModel,
    root: RunId,
    incarnation: &str,
    current: RunConfig,
) {
    let gate = runtime.stop_restore_gate(root);
    let guard = gate.lock().unwrap();
    let attempt = runtime.begin_restart_quiesce().unwrap();
    runtime.begin_restart_sealing(&attempt).unwrap();
    assert!(matches!(
        runtime.stop(root, crate::StopScope::Subtree),
        Err(RuntimeError::RestartBusy)
    ));
    assert_eq!(
        runtime.restart_attempt_state(&attempt),
        RestartAttemptState::Active
    );
    assert!(!runtime.operator_stopped(root));
    assert!(runtime.is_retained_waiting(root));
    drop(guard);
    runtime.cancel_restart_quiesce(&attempt).unwrap();

    let conn = rusqlite::Connection::open(&config.db_path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER deny_retire BEFORE UPDATE ON resume_intents
         WHEN json_extract(NEW.payload, '$.active') = 0
         BEGIN SELECT RAISE(ABORT, 'test refused retirement'); END;",
    )
    .unwrap();
    assert!(runtime.stop(root, crate::StopScope::SelfOnly).is_err());
    assert!(runtime.is_retained_waiting(root));
    assert!(runtime.operator_stopped(root));
    conn.execute_batch("DROP TRIGGER deny_retire").unwrap();
    runtime.stop(root, crate::StopScope::SelfOnly).unwrap();
    assert!(!runtime.is_retained_waiting(root));
    assert_eq!(
        runtime.inspect_agent(root).unwrap().phase,
        AgentRunPhase::Stopped
    );
    assert!(matches!(
        runtime.deliver_retained_archived_waiting_prepared(
            root,
            incarnation.into(),
            2,
            || -> Result<(RunConfig, _), RuntimeError> {
                drop(current);
                panic!("Stop won; preparation must not adopt the Send")
            },
            std::convert::identity,
        ),
        Err(RuntimeError::RestartBusy)
    ));
    assert_eq!(model.inputs.lock().unwrap()[&root.to_string()].len(), 1);
    let intent = storage::Database::open(config)
        .unwrap()
        .resume_intent(&root.to_string())
        .unwrap()
        .unwrap();
    let intent = ResumeIntent::decode(intent).unwrap();
    assert!(!intent.active);
    assert_eq!(intent.stop_reason, Some(StopReason::OperatorStopped));
}

async fn assert_retained_shutdown(
    runtime: &AgentRuntime,
    config: &storage::StorageConfig,
    model: &WaitModel,
    root: RunId,
    incarnation: &str,
    current: RunConfig,
) {
    use crate::runtime::HookPoint;
    let execution = runtime.execution_snapshot(root).unwrap();
    let (committed, await_commit) = tokio::sync::oneshot::channel();
    let (release, await_release) = std::sync::mpsc::channel();
    runtime.on_execution(HookPoint::RootGoalUpdated, &execution, move || {
        committed.send(()).unwrap();
        await_release.recv().unwrap();
    });
    let (blocked, await_stop) = tokio::sync::oneshot::channel();
    runtime.on_execution(HookPoint::StopGateBlocked, &execution, || {
        blocked.send(()).unwrap()
    });
    let wake = {
        let runtime = runtime.clone();
        let incarnation = incarnation.to_owned();
        tokio::task::spawn_blocking(move || {
            deliver_retained_fixture(&runtime, root, incarnation, 2, current, None)
        })
    };
    await_commit.await.unwrap();
    let db = storage::Database::open(config).unwrap();
    let committed = db.resume_intent(&root.to_string()).unwrap().unwrap();
    assert_ne!(committed.incarnation, incarnation);
    let stop = {
        let runtime = runtime.clone();
        tokio::task::spawn_blocking(move || {
            runtime.stop_for_shutdown(root, crate::StopScope::Subtree)
        })
    };
    await_stop.await.unwrap();
    release.send(()).unwrap();
    assert!(
        wake.await.unwrap().is_err(),
        "shutdown closes normal registration"
    );
    stop.await.unwrap().unwrap();
    assert_eq!(runtime.wait(root).await.unwrap(), AgentRunPhase::Stopped);
    assert_eq!(
        db.resume_intent(&root.to_string()).unwrap(),
        Some(committed)
    );
    assert_eq!(model.inputs.lock().unwrap()[&root.to_string()].len(), 1);
}

#[tokio::test]
async fn a_restart_boundary_is_not_declared_again_when_a_refused_run_is_continued() {
    assert_recovery_cache(ResumePath::FailedAttemptThenContinue).await;
}
