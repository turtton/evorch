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

async fn running_then_waiting(events: &mut event_bus::EventReceiver, run: RunId) {
    let mut running = false;
    loop {
        if let event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            ..
        }) = events.recv().await.unwrap().kind
            && run_id == run.to_string()
        {
            match to {
                event_bus::AgentRunPhase::Running => running = true,
                event_bus::AgentRunPhase::Waiting if running => return,
                _ => {}
            }
        }
    }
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
        thread_review: None,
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
async fn clean_stop_records_a_reason_for_every_goal_and_unbound_exclusion() {
    for case in ["submit goal", "goal context", "runtime goal", "unbound"] {
        let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
        let core = RestartCoordinator::new(&host);
        let run = chat(&host, "parked").await;
        {
            let mut guard = host.host.lock().unwrap();
            let service = guard.service_mut();
            match case {
                "submit goal" => {
                    service
                        .bindings
                        .goal_projects
                        .insert("parked".into(), "project".into());
                }
                "goal context" => service.bind_goal_context("parked", "project", &run.to_string()),
                "unbound" => service.bindings.chat_runs.clear(),
                _ => {}
            }
            service.publish_lane_bindings();
        }
        if case == "runtime goal" {
            host.runtime
                .create_thread_goal("parked", run, "objective".into(), vec!["criterion".into()])
                .unwrap();
        }
        let meta = metadata(&host);
        let operation = core
            .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
            .unwrap();
        let result = operation.finished().await;
        assert!(
            matches!(result, CleanStopProgress::Sealed { .. }),
            "{case}: {result:?}"
        );
        let reason = rusqlite::Connection::open(&host.storage_config().db_path)
            .unwrap()
            .query_row(
                "SELECT reason FROM restart_excluded_members WHERE run_id=?1",
                [run.to_string()],
                |r| r.get::<_, String>(0),
            )
            .unwrap_or_else(|error| panic!("{case}: no exclusion row: {error}"));
        assert!(!reason.is_empty(), "{case}");
    }
}

#[tokio::test]
async fn clean_stop_seals_after_a_non_audit_secret_rejection() {
    clean_stop_with_secret_rejection(false).await;
}

#[tokio::test]
async fn clean_stop_does_not_seal_after_an_escalation_audit_secret_rejection() {
    clean_stop_with_secret_rejection(true).await;
}

async fn clean_stop_with_secret_rejection(reject_audit: bool) {
    use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, MessageEvent};
    use storage::recovery::restart::RestartPhase;

    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let run = chat(&host, "parked").await.to_string();
    let meta = metadata(&host);
    let path = host.storage_config().db_path.clone();
    let bus = host.runtime.event_bus();
    let secret = ["AK", "IA", &"Q".repeat(16)].concat();
    let rejected = Event::new(MessageEvent::MessageCompleted {
        run_id: run.clone(),
        text: format!("rejected observation {secret}"),
    });
    let audit = Event::new(DiagnosticEvent {
        source: "sandbox".into(),
        severity: DiagnosticSeverity::Warning,
        code: event_bus::event::diagnostic_codes::ESCALATION_REVIEW_MANIFEST.into(),
        detail: format!("rejected audit {secret}"),
        run_id: None,
        thread_id: None,
        call_id: None,
    });
    let marker = Event::new(DiagnosticEvent {
        source: "test".into(),
        severity: DiagnosticSeverity::Warning,
        code: "after-secret-rejection".into(),
        detail: "normal observation".into(),
        run_id: None,
        thread_id: None,
        call_id: None,
    });
    bus.emit(rejected.clone());
    if reject_audit {
        bus.emit(audit.clone());
    }
    bus.emit(marker.clone());

    // Leave all write results to the clean-stop drain.
    let operation = core
        .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta.clone())
        .unwrap();
    let result = operation.finished().await;
    let db = storage::Database::open_read_only(&path).unwrap();
    let row = db
        .restart_headers()
        .unwrap()
        .into_iter()
        .find(|row| row.restart_id == meta.restart_id)
        .unwrap();
    let authority = row.authority.unwrap();
    let events = db.events_all_ordered().unwrap();
    assert!(!events.iter().any(|row| row.event.kind == rejected.kind));
    assert!(!events.iter().any(|row| row.event.kind == audit.kind));
    assert!(events.iter().any(|row| row.event.kind == marker.kind));
    let intent = db.resume_intent(&run).unwrap().unwrap();
    assert!(
        db.restart_tool_snapshot(&meta.restart_id, &run, &intent.incarnation)
            .unwrap()
            .is_some()
    );

    if reject_audit {
        let CleanStopProgress::Unsealed { id, reason } = result else {
            panic!("expected an unsealed stop after an escalation audit refusal");
        };
        assert_eq!(id.as_deref(), Some(meta.restart_id.as_str()));
        assert!(reason.starts_with("secret guard rejected event field Diagnostic.payload:"));
        assert_ne!(row.phase, RestartPhase::Sealed);
        assert!(authority.seal_revision.is_none());
        assert!(authority.seal_digest.is_none());
    } else {
        let CleanStopProgress::Sealed {
            id,
            revision,
            digest,
        } = result
        else {
            // Report only safe facts, not the potentially regressed error text.
            let secret_unsealed = matches!(
                &result,
                CleanStopProgress::Unsealed { reason, .. }
                    if reason.starts_with("secret guard rejected event field MessageCompleted.text:")
            );
            panic!(
                "expected Sealed; Unsealed by message secret guard={secret_unsealed}, \
                 phase={:?}, seal_revision_present={}, seal_digest_present={}",
                row.phase,
                authority.seal_revision.is_some(),
                authority.seal_digest.is_some(),
            );
        };
        assert_eq!(id, meta.restart_id);
        assert_eq!(row.phase, RestartPhase::Sealed);
        assert_eq!(authority.seal_revision, Some(revision));
        assert_eq!(authority.seal_digest.as_deref(), Some(digest.as_str()));
    }
}

#[tokio::test]
async fn clean_stop_does_not_seal_when_non_audit_oversize_precedes_audit_oversize() {
    use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, event::diagnostic_codes};
    use storage::recovery::restart::RestartPhase;

    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let meta = metadata(&host);
    let bus = host.runtime.event_bus();
    let diagnostic = |source: &str, code: &str, size| {
        Event::new(DiagnosticEvent {
            source: source.into(),
            severity: DiagnosticSeverity::Warning,
            code: code.into(),
            detail: "x".repeat(size),
            run_id: None,
            thread_id: None,
            call_id: None,
        })
    };
    bus.emit(diagnostic("test", "oversize-observation", 300 * 1024));
    let audit = diagnostic(
        "sandbox",
        diagnostic_codes::ESCALATION_REVIEW_MANIFEST,
        320 * 1024,
    );
    let expected = storage::StorageError::LimitExceeded {
        limit: storage::LimitKind::EventSize,
        actual: serde_json::to_vec(&audit.kind).unwrap().len() as u64,
        max: host.storage_config().hard_limits.max_event_bytes,
    };
    bus.emit(audit);

    let operation = core
        .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta.clone())
        .unwrap();
    let result = operation.finished().await;
    let CleanStopProgress::Unsealed { id, reason } = result else {
        panic!("expected unsealed clean stop: {result:?}");
    };
    assert_eq!(id.as_deref(), Some(meta.restart_id.as_str()));
    assert_eq!(reason, expected.to_string());
    let db = storage::Database::open_read_only(&host.storage_config().db_path).unwrap();
    let row = db
        .restart_headers()
        .unwrap()
        .into_iter()
        .find(|row| row.restart_id == meta.restart_id)
        .unwrap();
    assert_ne!(row.phase, RestartPhase::Sealed);
    let authority = row.authority.unwrap();
    assert_eq!(authority.seal_revision, None);
    assert_eq!(authority.seal_digest, None);
}

#[tokio::test]
async fn clean_stop_fences_the_deferred_retention_gate_before_capture() {
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    host.enable_retention_producers_for_test().unwrap();
    let retention = host.restart_producers().pop().unwrap();
    // Hold the same permit that archive and reclaim need for a tick.
    let tick = retention.try_enter().unwrap();
    let meta = metadata(&host);
    let op = core
        .request_clean_stop(&mut host, CleanStopOrigin::Signal, 2, meta)
        .unwrap();
    assert!(retention.try_enter().is_none());
    let mut phase = op.subscribe();
    assert_eq!(
        *phase
            .wait_for(|p| *p != CleanStopProgress::NaturalWait)
            .await
            .unwrap(),
        CleanStopProgress::Interrupted,
    );
    drop(tick);
    assert!(matches!(
        op.finished().await,
        CleanStopProgress::Sealed { .. }
    ));
}

#[tokio::test]
async fn unprovable_tools_wait_joins_without_observation_or_tool_results() {
    use providers::{ContentBlock, FinishReason};

    // The parked root only supplies a silent event source. Its child pairs a
    // wait on that parent with a tool call that has no result yet, so the
    // batch cannot be proven and no external event will ever arrive.
    #[derive(Default)]
    struct MixedWait {
        inner: Model,
        parent: std::sync::Mutex<Option<String>>,
    }
    #[async_trait::async_trait]
    impl runtime::AgentModel for MixedWait {
        fn requires_admission(&self) -> bool {
            false
        }

        fn selected_model(&self, role: runtime::Role, hint: Option<&str>) -> String {
            self.inner.selected_model(role, hint)
        }

        fn checkpoint_provider_input(&self, run: &str) -> Option<runtime::quiesce::ProviderInput> {
            self.inner.checkpoint_provider_input(run)
        }

        async fn complete(
            &self,
            invocation: &runtime::AgentInvocationContext,
            role: runtime::Role,
            messages: &[providers::Message],
            tools: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, RuntimeError> {
            let mut response = self
                .inner
                .complete(invocation, role, messages, tools)
                .await?;
            let Some(parent) = self.parent.lock().unwrap().clone() else {
                return Ok(response);
            };
            response.message.content = vec![
                ContentBlock::ToolUse {
                    id: "unbounded-wait".into(),
                    name: "wait".into(),
                    input: serde_json::json!({"run_id": parent}),
                },
                ContentBlock::ToolUse {
                    id: "after-wait".into(),
                    name: "read".into(),
                    input: serde_json::json!({"path":"must-not-be-read"}),
                },
            ];
            response.finish_reason = FinishReason::ToolUse;
            Ok(response)
        }
    }

    let model = Arc::new(MixedWait::default());
    let (_dir, mut host) = boot_composition(model.clone(), true).await;
    let core = RestartCoordinator::new(&host);
    let parent = chat(&host, "mixed-wait").await;
    *model.parent.lock().unwrap() = Some(parent.to_string());
    let mut events = host.runtime.event_bus().subscribe();
    let run = host
        .runtime
        .delegate_background_as_child(
            parent,
            runtime::Role::Worker,
            "wait on the parent",
            runtime::RunConfig::default(),
        )
        .unwrap();
    running_then_waiting(&mut events, run).await;
    // The paused clock proves the join does not rely on the 45 s natural cut.
    let _clock = super::ManualClock::pause().await;
    let meta = metadata(&host);
    let operation = core
        .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
        .unwrap();
    operation.observe_signals(1);
    assert!(matches!(
        operation.finished().await,
        CleanStopProgress::Sealed { .. } | CleanStopProgress::Unsealed { .. }
    ));
    assert_eq!(model.inner.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    let db = rusqlite::Connection::open(&host.storage_config().db_path).unwrap();
    assert!(db.query_row(
        "SELECT json_extract(payload,'$.active') = 1 AND json_extract(payload,'$.stop_reason') IS NULL
         FROM resume_intents WHERE run_id=?1",
        [run.to_string()], |row| row.get::<_, bool>(0)
    ).unwrap());
    assert!(
        !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM restart_expected_members WHERE run_id=?1)",
            [run.to_string()],
            |row| row.get::<_, bool>(0)
        )
        .unwrap()
    );
    let snapshot = storage::Database::open_read_only(&host.storage_config().db_path)
        .unwrap()
        .run_context(&run.to_string())
        .unwrap();
    if let Some(snapshot) = snapshot {
        let messages: Vec<providers::Message> =
            serde_json::from_str(&snapshot.messages_json).unwrap();
        assert!(!messages.iter().flat_map(|m| &m.content).any(|b| matches!(b,
            ContentBlock::ToolResult { tool_call_id, .. } if ["unbounded-wait", "after-wait"].contains(&tool_call_id.as_str()))));
    }
}

#[tokio::test]
async fn archived_waiting_seals_with_completed_child_as_nonexecuting_member() {
    use runtime::quiesce::{CORE_RECOVERY_SETTINGS_REFERENCE, RecoveryRecipe, ResumePolicy};

    let model = Arc::new(Model::default());
    let (dir, mut host) = boot_composition(model.clone(), true).await;
    let core = RestartCoordinator::new(&host);
    let root = chat(&host, "archived-parent").await;
    let mut events = host.runtime.event_bus().subscribe();
    let project = dir.path().canonicalize().unwrap();
    let child = host
        .runtime
        .delegate_background_as_child(
            root,
            runtime::Role::Worker,
            "complete before archive",
            runtime::RunConfig {
                project_root: Some(project.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        host.runtime.wait(child).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    // The root is woken by the completed child; seal only after it parks again.
    running_then_waiting(&mut events, root).await;
    host.storage_writer()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "archived-parent".into(),
            project_id: Some("p".into()),
            project_root: Some(project.to_string_lossy().into_owned()),
            root_run_id: Some(root.to_string()),
            archived: Some(true),
            archive_revision: 1,
            ..Default::default()
        }])
        .unwrap();
    let db = storage::Database::open_read_only(&host.storage_config().db_path).unwrap();
    let thread = db
        .archived_waiting_thread("archived-parent", &root.to_string())
        .unwrap()
        .unwrap();
    let recipes = std::collections::BTreeMap::from([(
        root,
        RecoveryRecipe {
            settings_reference: CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy: ResumePolicy::CoreOwnedArchivedWaiting { thread },
            goal_id: None,
            lane: None,
            descriptor: None,
        },
    )]);
    let meta = metadata(&host);
    let calls = model.0.load(std::sync::atomic::Ordering::SeqCst);
    assert!(calls >= 2);
    let op = core
        .request_clean_stop_with_recipes(
            &mut host,
            CleanStopOrigin::Internal,
            0,
            Ok(meta.clone()),
            Box::pin(async { Ok(recipes) }),
        )
        .unwrap();
    let result = op.finished().await;
    assert!(
        matches!(result, CleanStopProgress::Sealed { .. }),
        "{result:?}"
    );
    let tx = db.restart_transaction(&meta.restart_id).unwrap().unwrap();
    assert_eq!(tx.components.len(), 1, "expected {:?}", tx.expected);
    let manifests = db.recovery_manifests().unwrap();
    let graph = manifests
        .iter()
        .filter_map(|m| m.record.as_ref().ok())
        .find(|m| m.manifest_id == tx.components[0].manifest_id)
        .unwrap();
    assert_eq!(graph.members.len(), 2);
    assert!(
        graph
            .members
            .iter()
            .any(|m| m.run_id == root.to_string() && m.resume)
    );
    assert!(
        graph
            .members
            .iter()
            .any(|m| m.run_id == child.to_string() && !m.resume && m.snapshot.is_some())
    );
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), calls);
}

#[tokio::test]
async fn clean_stop_status_is_readable_while_an_accepted_manual_write_holds_the_gate() {
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    // Host background tasks use this same writer. Keep the entire rendezvous
    // off the current-thread executor so their synchronous ACK waits cannot
    // prevent the test controller from releasing the paused writer.
    let (_host, op) = tokio::task::spawn_blocking(move || {
        let runtime = host.runtime.clone();
        let writer = host.storage_writer().clone();
        let meta = metadata(&host);
        let (writer_entered, writer_held) = std::sync::mpsc::channel();
        let (finish_writer, release_writer) = std::sync::mpsc::channel();
        writer
            .pause_writer_for_test(writer_entered, release_writer)
            .unwrap();
        writer_held.recv().unwrap();
        let (entered, held) = std::sync::mpsc::channel();
        let operation_in_flight = std::thread::spawn(move || {
            runtime.with_manual_launch_gate_for_test(|| {
                entered.send(()).unwrap();
                writer.barrier().unwrap();
            })
        });
        held.recv().unwrap();
        let op = core
            .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
            .unwrap();
        assert_eq!(core.snapshot().phase, RestartPhase::ShuttingDown);
        assert_eq!(*op.subscribe().borrow(), CleanStopProgress::NaturalWait);
        assert!(host.runtime.check_restart_preparation().is_err());
        finish_writer.send(()).unwrap();
        operation_in_flight.join().unwrap();
        (host, op)
    })
    .await
    .unwrap();
    assert!(matches!(
        op.finished().await,
        CleanStopProgress::Sealed { .. }
    ));
}

#[tokio::test]
async fn cold_validation_distinguishes_transaction_changes_from_component_authority() {
    cold_validation_after_changed_cut(false).await;
}

#[tokio::test]
async fn snapshot_header_only_invalidation_refuses_the_whole_clean_transaction() {
    cold_validation_after_changed_cut(true).await;
}

async fn cold_validation_after_changed_cut(header_only: bool) {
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
    let roots = |run| {
        std::collections::BTreeMap::from([(
            run,
            if run == first { "first" } else { "second" }.into(),
        )])
    };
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
    let storage = host.storage_config().clone();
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
    let runtime = host.runtime.clone();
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
        let models = runtime.pin_recovery_models(&authority);
        runtime.validate_clean_stop_component(
            &boot,
            &seal,
            &manifest_id,
            &authority,
            &models,
            &roots(run),
        )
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
    if header_only {
        // The clean stop retired the host's writer, and the runtime holds the
        // DB lease. A later core's real writer makes the header-only change.
        assert!(!runtime.has_planned_restart_handoff());
        drop((runtime, core, operation));
        drop(host);
        let later = storage::Storage::open(storage.clone()).unwrap();
        let before = db.snapshot_bundle(&first.to_string()).unwrap().unwrap();
        later
            .handle()
            .invalidate_run_context(&first.to_string())
            .unwrap();
        let after = db.snapshot_bundle(&first.to_string()).unwrap().unwrap();
        assert_eq!(before.record.messages_json, after.record.messages_json);
        assert_eq!(before.record.updated_at_ns, after.record.updated_at_ns);
        assert_eq!(before.snapshot_revision, after.snapshot_revision);
        assert_eq!(before.header_revision + 1, after.header_revision);
        // One check covers the whole transaction, so the unchanged component
        // cannot be validated on its own.
        assert!(
            db.validate_clean_stop_current(&boot, &seal)
                .is_err_and(|e| e.to_string().contains("snapshot header changed"))
        );
        let bus = Arc::new(event_bus::EventBus::new(64));
        let successor = runtime::AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            model.clone(),
        )
        .with_run_store(runtime::RunStore::open(&storage, later.handle()).unwrap());
        for run in [first, second] {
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
                        interactive: saved.interactive,
                        keep_alive: saved.keep_alive,
                        conversation: true,
                        ..Default::default()
                    },
                )]),
            };
            let models = successor.pin_recovery_models(&authority);
            assert!(matches!(
                successor.validate_clean_stop_component(
                    &boot, &seal, &format!("{}/{}", meta.capture_id, run), &authority, &models,
                    &roots(run),
                ),
                Err(runtime::ColdComponentRejection::TransactionNeedsAttention { restart_id, reason })
                    if restart_id == seal.id()
                        && reason.to_string().contains("snapshot header changed")
            ));
        }
        assert!(
            later
                .handle()
                .mutate_restart(
                    seal.id().into(),
                    Some(seal.revision()),
                    storage::recovery::restart::RestartMutation::AdoptCleanStop {
                        seal_digest: seal.digest().into(),
                        boot,
                    },
                )
                .is_err_and(|e| e.to_string().contains("snapshot header changed"))
        );
        assert_eq!(model.0.0.load(std::sync::atomic::Ordering::SeqCst), calls);
        return;
    }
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
    assert!(!runtime.has_planned_restart_handoff());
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

/// Reports the quota stop of one profile for the first request of every run after `armed`, and
/// otherwise behaves as the shared fixture model.
struct QuotaHeld {
    inner: Model,
    capacity: runtime::ProviderCapacity,
    armed: std::sync::atomic::AtomicBool,
}
#[async_trait::async_trait]
impl runtime::AgentModel for QuotaHeld {
    fn requires_admission(&self) -> bool {
        false
    }

    fn selected_model(&self, role: runtime::Role, hint: Option<&str>) -> String {
        self.inner.selected_model(role, hint)
    }

    fn checkpoint_provider_input(&self, run: &str) -> Option<runtime::quiesce::ProviderInput> {
        self.inner.checkpoint_provider_input(run)
    }

    fn initial_quota_hold(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
    ) -> Option<runtime::QuotaHold> {
        if !self.armed.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        self.capacity.quota_hold("fixture")
    }

    async fn complete(
        &self,
        invocation: &runtime::AgentInvocationContext,
        role: runtime::Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        self.inner.complete(invocation, role, messages, tools).await
    }
}

// Given: a parent that has sent and parked, and a child that is held back before its first
//        request because its profile is stopped by its quota rule
// When: the product's clean stop collects the recipes and seals
// Then: it seals with nothing sent for the child and neither run excluded; the child is stored
//       as active with no provider input and no tool snapshot, the parent with both
#[tokio::test]
async fn clean_stop_seals_a_parent_and_a_child_held_by_a_quota_stop() {
    let mut config = config::Config::default();
    config.providers.insert(
        "fixture".into(),
        config::ProviderProfileConfig {
            stop_at_quota_used_percent: Some(90),
            ..Default::default()
        },
    );
    let capacity = runtime::ProviderCapacity::from_config(&config);
    let (version, _) = capacity.applied_stop_profiles();
    assert!(capacity.replace_quota_stops(
        version,
        [("fixture".to_owned(), "quota 92% ≥ 90%".to_owned())].into()
    ));
    let model = Arc::new(QuotaHeld {
        inner: Model::default(),
        capacity: capacity.clone(),
        armed: false.into(),
    });
    let (_dir, mut host) = boot_composition(model.clone(), true).await;
    let core = RestartCoordinator::new(&host);
    let parent = chat(&host, "held-parent").await;
    model.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut waiting = capacity.subscribe_quota_waiting();
    let child = host
        .runtime
        .delegate_background_as_child(
            parent,
            runtime::Role::Worker,
            "held by a quota stop",
            runtime::RunConfig::default(),
        )
        .unwrap();
    while !capacity.is_quota_waiting(&child.to_string()) {
        waiting.changed().await.unwrap();
    }
    let sent = model.inner.0.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(sent, 1, "only the parent has sent");

    let meta = metadata(&host);
    let operation = core
        .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
        .unwrap();
    let result = operation.finished().await;
    assert!(
        matches!(result, CleanStopProgress::Sealed { .. }),
        "{result:?}"
    );
    assert_eq!(
        model.inner.0.load(std::sync::atomic::Ordering::SeqCst),
        sent,
        "the held child sent nothing while it was stopped"
    );
    let db = rusqlite::Connection::open(&host.storage_config().db_path).unwrap();
    for run in [parent, child] {
        assert!(
            !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM restart_excluded_members WHERE run_id=?1)",
                [run.to_string()],
                |row| row.get::<_, bool>(0)
            )
            .unwrap(),
            "{run} was excluded"
        );
        assert!(
            db.query_row(
                "SELECT json_extract(payload,'$.active') = 1 AND json_extract(payload,'$.stop_reason') IS NULL
                 FROM resume_intents WHERE run_id=?1",
                [run.to_string()],
                |row| row.get::<_, bool>(0)
            )
            .unwrap(),
            "{run} is not stored as active"
        );
        assert!(
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM restart_expected_members WHERE run_id=?1)",
                [run.to_string()],
                |row| row.get::<_, bool>(0)
            )
            .unwrap(),
            "{run} is not expected"
        );
    }
    let provider_input = |run: RunId| {
        db.query_row(
            "SELECT json_type(payload,'$.provider_input') FROM resume_intents WHERE run_id=?1",
            [run.to_string()],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!(provider_input(child), "null");
    assert_eq!(provider_input(parent), "object");
    let read = storage::Database::open_read_only(&host.storage_config().db_path).unwrap();
    let snapshot = |run: RunId| {
        let intent = read.resume_intent(&run.to_string()).unwrap().unwrap();
        read.restart_tool_snapshot("restart", &run.to_string(), &intent.incarnation)
            .unwrap()
    };
    assert!(snapshot(parent).is_some());
    assert!(snapshot(child).is_none());
}

/// A resident Claude Agent SDK session that is idle between two steps, made through the product
/// client against the offline stand-in, under the services the host installed (its ledger).
#[path = "../../../../providers/tests/claude_agent_sdk_bridge/mock.rs"]
mod sdk_mock;

struct IdleSdkSession {
    _mock: sdk_mock::Mock,
    _ca: tempfile::TempDir,
}

impl IdleSdkSession {
    const MODEL: &'static str = "claude-sonnet-5-5";

    async fn start(run: &str) -> Self {
        use providers::provider::claude_agent_sdk::{
            ClaudeAgentSdkClient, OFFLINE_ACCOUNT_ID, SdkLaunch, SdkSettings,
        };
        use providers::{
            ChatRequest, ContentBlock, Message, ObservationContext, ProviderAuth, ProviderClient,
            Role,
        };
        let mock = sdk_mock::Mock::start().await;
        let ca_dir = tempfile::tempdir_in("/tmp").unwrap();
        let ca = ca_dir.path().join("ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let settings = SdkSettings {
            profile: "claude".into(),
            account_id: OFFLINE_ACCOUNT_ID.to_owned(),
            models: vec![Self::MODEL.into()],
            bundle_dir: std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE")
                .map(std::path::PathBuf::from)
                .expect("EVORCH_CLAUDE_AGENT_SDK_BUNDLE must name the output of `nix build .#claude-agent-sdk-bridge`; these tests never skip"),
            launch: SdkLaunch::Offline {
                addr: mock.addr,
                ca,
            },
        };
        let text = |role, text: &str| Message {
            role,
            content: vec![ContentBlock::Text { text: text.into() }],
        };
        let request = ChatRequest {
            sdk_boundary: None,
            responses_replay: None,
            model: Self::MODEL.into(),
            messages: vec![
                text(
                    Role::System,
                    "You are a fixture. Answer as briefly as you can.",
                ),
                text(Role::User, "hello"),
            ],
            tools: vec![providers::ToolSpec {
                name: "read".into(),
                description: "A host tool of the fixture".into(),
                description_overridden: false,
                codex_nullable_closed_v1: false,
                input_schema: serde_json::json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
            }],
            temperature: None,
            max_tokens: Some(128),
            reasoning_effort: Some("low".into()),
            service_tier: None,
            access_program: None,
            output_schema: None,
            tool_choice: None,
            observation: Some(ObservationContext {
                run_id: run.into(),
                ..Default::default()
            }),
        };
        ClaudeAgentSdkClient::new(settings, None)
            .send(&ProviderAuth::new(OFFLINE_ACCOUNT_ID), &request)
            .await
            .unwrap();
        Self {
            _mock: mock,
            _ca: ca_dir,
        }
    }
}

fn sdk_holder(run: &str) -> u64 {
    let copy = providers::provider::claude_agent_sdk::run_copy_dir(run).unwrap();
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(copy.join("binding.json")).unwrap()).unwrap();
    record["holder"].as_u64().unwrap()
}

// Given: a core that holds an idle Claude Agent SDK session besides an ordinary parked chat
// When: a clean stop is requested
// Then: the stop seals, which it does not do while the idle session's processes are still
//       registered (the reap waits for them); no session or marker is left, every child is
//       accounted for, and the session's record says that no core holds it
#[tokio::test]
async fn clean_stop_retires_an_idle_sdk_session_and_releases_its_record() {
    use providers::provider::claude_agent_sdk::{live_sessions, unconfirmed_children};
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let _parked = chat(&host, "parked").await;
    let _session = IdleSdkSession::start("sdk-wiring").await;
    assert_eq!(live_sessions(), 1);
    assert_eq!(sdk_holder("sdk-wiring"), u64::from(std::process::id()));
    let meta = metadata(&host);
    let operation = core
        .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
        .unwrap();
    let result = operation.finished().await;
    assert!(
        matches!(result, CleanStopProgress::Sealed { .. }),
        "{result:?}"
    );
    assert_eq!(live_sessions(), 0);
    assert_eq!(unconfirmed_children(), 0);
    assert_eq!(sdk_holder("sdk-wiring"), 0);
}

// Given: the same core, whose stop cannot be prepared (no restart metadata)
// When: the stop runs
// Then: it does not seal, the idle session is still retired so that the reap finishes, and its
//       record is not released: nothing was captured that could resume it
#[tokio::test]
async fn an_unprepared_clean_stop_retires_an_idle_sdk_session_without_releasing_its_record() {
    use providers::provider::claude_agent_sdk::{live_sessions, unconfirmed_children};
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let _session = IdleSdkSession::start("sdk-unprepared").await;
    let operation = core
        .request_product_stop(
            &mut host,
            CleanStopOrigin::Internal,
            0,
            Err("restart metadata is unavailable".into()),
        )
        .unwrap();
    let result = operation.finished().await;
    assert!(
        matches!(result, CleanStopProgress::Unsealed { .. }),
        "{result:?}"
    );
    assert_eq!(live_sessions(), 0, "the marker was released");
    assert_eq!(unconfirmed_children(), 0);
    assert_eq!(
        sdk_holder("sdk-unprepared"),
        u64::from(std::process::id()),
        "nothing was captured, so the record is not released"
    );
}

/// Marks the child process of the cold-collector fixture below and names its home.
const COLD_FIXTURE_HOME: &str = "EVORCH_TEST_COLD_COLLECTOR_HOME";
/// The provider and routes the clean-stopped checkpoint was written under
/// (`restart_model`: profile and model are both `restart-fixture`), so the cold
/// recovery can route its automatic attempt instead of quarantining the graph.
const COLD_FIXTURE_CONFIG: &str = r#"
[providers.restart-fixture]
type = "openai-compatible"
base_url = "http://127.0.0.1:1/v1"
api_key_env = "UNUSED_FIXED_MODEL_KEY"
models = ["restart-fixture"]
default_model = "restart-fixture"
[[routing.routes.orchestrator]]
profile = "restart-fixture"
[[routing.routes.worker]]
profile = "restart-fixture"
[compaction]
context_window_tokens = 1000000
"#;

/// The child process of a cold start test, `Some(home)` inside it. In the parent the
/// calling test is run again as that child, and `None` is returned once it passed.
///
/// The startup project's model catalog lives in `$XDG_CACHE_HOME/evorch` and cannot
/// be injected, so the child's environment and catalog are private to the fixture;
/// nothing of the host's catalog is read.
async fn cold_fixture_child() -> Option<std::path::PathBuf> {
    let Some(home) = std::env::var_os(COLD_FIXTURE_HOME).map(std::path::PathBuf::from) else {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let cache = home.path().join("cache/evorch");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::copy(
            test_support::model_catalog_dir().join("models-dev.json"),
            cache.join("models-dev.json"),
        )
        .unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(COLD_FIXTURE_HOME, home.path())
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join("config"))
            .env("XDG_CACHE_HOME", home.path().join("cache"))
            .env("UNUSED_FIXED_MODEL_KEY", "fixture-key")
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/nonexistent/evorch-test-bus",
            )
            .env("NO_PROXY", "127.0.0.1")
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        // A filter that matched nothing also exits 0; require the one test to have run.
        assert!(
            output.status.success() && stdout.contains("test result: ok. 1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return None;
    };
    assert_eq!(
        std::env::var_os("XDG_CACHE_HOME").map(std::path::PathBuf::from),
        Some(home.join("cache"))
    );
    assert!(home.join("cache/evorch/models-dev.json").is_file());
    Some(home)
}

/// A real conversation, a real clean stop, then the product's own cold start that
/// reaches the automatic reservation: the live collector must hold what the cold
/// recovery adopted, and must still be observable after that first attempt.
#[tokio::test]
async fn a_product_cold_start_after_a_real_clean_stop_leaves_the_collector_in_step_with_storage() {
    use crate::lifecycle::shutdown_watchdog::test_clock::TestClock;
    use crate::recovery_service::CoreGraphRecovery;
    use storage::recovery::RecoveryClaimState;
    use storage::recovery::restart::RestartDisposition;

    let Some(home) = cold_fixture_child().await else {
        return;
    };

    let (dir, mut host) =
        boot_configured_composition(Arc::new(Model::default()), true, Some(COLD_FIXTURE_CONFIG))
            .await;
    let root = dir.path().canonicalize().unwrap();
    let core = RestartCoordinator::new(&host);
    chat(&host, "parked").await;
    let storage = host.storage_config().clone();
    let mut meta = metadata(&host);
    meta.config_identity = core_instance::ConfigIdentity::new(&root)
        .unwrap()
        .identity()
        .into();
    let operation = core
        .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
        .unwrap();
    assert!(matches!(
        operation.finished().await,
        CleanStopProgress::Sealed { .. }
    ));
    host.shutdown().await.unwrap();
    drop((operation, core, host));

    // This child runs only this test, so it can install the product's saved log
    // process-wide: the storage writer thread has its own lines to capture.
    let saved_log = home.join("startup-timing.log");
    let layer = crate::logging::file_layer(std::fs::File::create(&saved_log).unwrap());
    tracing::subscriber::set_global_default(tracing_subscriber::Layer::with_subscriber(
        layer,
        tracing_subscriber::registry(),
    ))
    .unwrap();

    let sockets = test_socket_dir::SplitDir::new();
    let config = core_instance::ConfigIdentity::new(&root).unwrap();
    let launch = core_instance::LaunchGuard::acquire(&config).unwrap();
    let instance = Arc::new(core_instance::Instance::acquire(&launch, sockets.sockets()).unwrap());
    drop(launch);
    let mut cold = BootstrappedHost::open_cold_product(
        BootstrapOptions {
            config_dir: root.clone(),
            project_root: root.clone(),
            ownership_root: root.join("o"),
        },
        &instance.identity,
    )
    .await
    .unwrap();
    let collector = cold.graph_collector().clone();
    // Judged last: it is only a statement about the moment before the seal is adopted.
    let before_adoption = collector.snapshot().map(|snapshot| snapshot.count);
    let hook = CoreGraphRecovery::for_cold_product(instance, TestClock::default().observer());
    cold.activate_cold_product(&hook).await.unwrap();

    let epoch = collector.epoch().expect("the collector is bound");
    let (graphs, headers) = storage::Database::read_owned_graphs(&storage, |db| {
        Ok((db.owned_graph_snapshots()?, db.recovery_graph_headers()?))
    })
    .unwrap();
    let adopted: Vec<_> = graphs
        .iter()
        .filter(|g| g.adopted_epoch == Some(epoch.0))
        .collect();
    assert_eq!(
        adopted.len(),
        1,
        "the seal was adopted under the collector's epoch"
    );
    // Activation only follows `reserve_automatic_activation`, so this graph went
    // through the reservation that used to close the observation for good.
    let graph = adopted[0];
    assert_eq!(
        graph.cas.component.disposition,
        RestartDisposition::Activated,
        "{:?}",
        graph.cas.component.reason
    );
    assert!(
        matches!(
            graph.cas.claim.as_ref().map(|claim| &claim.state),
            Some(RecoveryClaimState::Activated)
        ),
        "{:?}",
        graph.cas.claim
    );
    let stored = workbench_host::bootstrap::recovery_disposal::collect_undisposed(
        &graphs,
        &headers,
        Some(epoch),
    )
    .unwrap();
    assert_eq!(stored.count.0, 0, "an activated graph is disposed of");

    let snapshot = collector
        .snapshot()
        .unwrap_or_else(|error| panic!("observation after the automatic reservation: {error:?}"));
    assert_eq!(snapshot.count, stored.count);
    assert!(snapshot.references.is_empty());
    collector
        .admit(epoch, snapshot.snapshot_revision, &mut || Ok(()), |_| {
            Arc::new(|| false)
        })
        .unwrap_or_else(|error| panic!("restart admission after cold activation: {error:?}"));
    assert!(
        before_adoption.is_err(),
        "nothing is observed before the seal is adopted"
    );
    cold.shutdown().await.unwrap();
    drop(cold);
    assert_saved_startup_timing(&saved_log, &storage, graph);
}

/// Every timed site of that cold start is in the saved log, the claim and the
/// activation under their own spans. The activated graph then refuses a second
/// claim and a second activation, which are saved as `refused`.
fn assert_saved_startup_timing(
    saved_log: &std::path::Path,
    storage: &storage::StorageConfig,
    adopted: &storage::recovery::owned_graphs::OwnedGraphSnapshot,
) {
    use storage::recovery::{
        RecoveryActivationRequest, RecoveryClaimRequest, graph_control::ActivationControl,
    };

    let manifest_id = &adopted.cas.manifest.manifest_id;
    let writer = storage::Storage::open(storage.clone()).unwrap();
    let claim = writer
        .handle()
        .claim_recovery_manifest(RecoveryClaimRequest {
            claim_id: "second-claim".into(),
            manifest_id: manifest_id.clone(),
            incarnations: vec![],
        });
    assert!(claim.is_err());
    let activation = writer
        .handle()
        .activate_recovery_claim(RecoveryActivationRequest {
            reservation: ActivationControl::Automatic,
            claim_id: adopted.cas.claim.as_ref().unwrap().claim_id.clone(),
            intents: vec![],
            snapshots: vec![],
        });
    assert!(activation.is_err());
    writer.close();

    let saved = std::fs::read_to_string(saved_log).unwrap();
    let lines = |site: &str| -> Vec<&str> {
        let field = format!("site=\"{site}\"");
        saved
            .lines()
            .filter(|line| line.contains("startup_timing: ") && line.contains(&field))
            .collect()
    };
    for site in [
        "startup.recovery_plan",
        "lanes.recovery_plan",
        "cold_classify.validate_clean_stop",
        "cold_component.validate_before",
        "cold_component.compare",
        "cold_component.validate_after",
        "cold_restart.validate_clean_stop",
        "validate_pending_cut",
    ] {
        assert!(!lines(site).is_empty(), "{site} is not saved: {saved}");
    }
    let group = format!("recovery_group{{group=1 total=1 manifest_id=\"{manifest_id}\" runs=1}}");
    for site in [
        "status.recovery_component",
        "admission.recovery_component",
        "activation.recovery_component",
        "recovery_group",
    ] {
        assert!(
            lines(site).iter().any(|line| line.contains(&group)),
            "{site} is not saved under its group: {saved}"
        );
    }
    assert_eq!(lines("startup.recovery_plan").len(), 1, "{saved}");
    for site in ["admission.recovery_plan", "activation.recovery_plan"] {
        assert!(
            lines(site).is_empty(),
            "{site} still plans the whole graph: {saved}"
        );
    }
    for kind in ["claim", "activate"] {
        let span = format!("guard_publication{{kind=\"{kind}\" manifest_id=\"{manifest_id}\"}}");
        for outcome in ["ok", "refused"] {
            let outcome = format!("outcome=\"{outcome}\"");
            assert!(
                lines("guard_publication")
                    .iter()
                    .any(|line| line.contains(&span) && line.contains(&outcome)),
                "{kind} {outcome} is not saved: {saved}"
            );
        }
    }
}

/// The origins of the learning jobs as stored, to show that no cold start rewrites one.
#[cfg(target_os = "linux")]
fn learning_origins(db_path: &std::path::Path) -> Vec<Vec<String>> {
    rusqlite::Connection::open(db_path)
        .unwrap()
        .prepare(
            "SELECT task_id, quote(origin_kind), quote(origin_instance), quote(origin_pid),
             quote(origin_start_ticks), quote(origin_boot_id), quote(origin_pid_ns),
             quote(config_identity) FROM learning_jobs ORDER BY task_id",
        )
        .unwrap()
        .query_map([], |row| (0..8).map(|i| row.get(i)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// What an older build left behind, written through the storage it shares with the
/// product: three planned restarts that never reached a terminal phase (one with a
/// captured graph) and the interrupted learning jobs two of them hold.
#[cfg(target_os = "linux")]
fn write_old_planned_captures(
    storage: &storage::StorageConfig,
    config_identity: &str,
    project: &std::path::Path,
) {
    use storage::learning_jobs::{
        LearningAttemptChange, LearningAttemptWrite, LearningOrigin, LearningOriginKind,
        NewLearningJob,
    };
    use storage::recovery::restart::{
        PlannedTarget, RestartExpectedMember, RestartMutation, RestartPurpose,
    };
    use storage::recovery::{
        RECOVERY_SCHEMA_VERSION, RecoveryManifestRecord, RecoveryMemberRecord,
    };

    let store = storage::Storage::open(storage.clone()).unwrap();
    let writer = store.handle();
    let db = storage::Database::open(storage).unwrap();

    // The test child is both the predecessor and the cold core, so its own process
    // identity under an earlier instance is definitively dead, as after an exec.
    let origin = |instance: &str, identity: &str| {
        let mut origin =
            runtime::learning_jobs::current_origin(LearningOriginKind::Core, Some(identity.into()));
        origin.instance = instance.into();
        origin
    };
    let dead = origin("predecessor-dead", config_identity);
    let mut unknown = origin("predecessor-unknown", config_identity);
    unknown.boot_id = None;
    let other = origin("predecessor-other-config", "other-config");
    let interrupted = |id: &str, suspension: &str, origin: &LearningOrigin| {
        writer
            .admit_learning_job(
                NewLearningJob {
                    task_id: id.into(),
                    roots: vec![id.into()],
                    goal: false,
                    boundary: false,
                    daily_limit: 20,
                    project: project.display().to_string(),
                    source_run_id: id.into(),
                    origin: origin.clone(),
                    prompt: "private evidence".into(),
                    evidence_json: "{}".into(),
                    progress: Vec::new(),
                },
                std::time::SystemTime::now(),
            )
            .unwrap();
        for change in [
            LearningAttemptChange::Start,
            LearningAttemptChange::Interrupt {
                suspension_id: suspension.into(),
            },
        ] {
            let key = db.learning_job(id).unwrap().unwrap().key();
            assert!(
                writer
                    .write_learning_attempt(
                        LearningAttemptWrite { key, change },
                        std::time::SystemTime::now(),
                    )
                    .unwrap()
            );
        }
    };
    interrupted("old-dead", "suspended-dead", &dead);
    interrupted("old-unknown", "suspended-unknown", &unknown);
    interrupted("unrelated", "suspended-other", &other);

    let create = |id: &str| {
        let mut metadata = restart_metadata::metadata();
        metadata.restart_id = id.into();
        metadata.capture_id = format!("capture-{id}");
        metadata.config_identity = config_identity.into();
        metadata.old_build = "base".into();
        metadata.purpose = RestartPurpose::PlannedExec(PlannedTarget {
            successor_epoch: 2,
            successor_build: "next".into(),
            target_identity: "target".into(),
        });
        metadata.handoff_version = 2;
        metadata.snapshot_version = 5;
        metadata.storage_version = *storage::supported_schema_versions().unwrap().end();
        writer
            .mutate_restart(id.into(), None, RestartMutation::Create(Box::new(metadata)))
            .unwrap()
    };
    let step = |tx: storage::recovery::restart::RestartTransaction, mutation: RestartMutation| {
        writer
            .mutate_restart(tx.metadata.restart_id.clone(), Some(tx.revision), mutation)
            .unwrap()
    };

    // The old graph: an independent run whose intent, expected member, recovery
    // member and record agree, so the manifest commit accepts the evidence.
    let run = RunId::new(9001);
    let intent = runtime::quiesce::ResumeIntent {
        version: 1,
        run_id: run,
        incarnation: "old-9001".into(),
        parent_run_id: None,
        role: "Worker".into(),
        wait: runtime::quiesce::ResumeWait::AdmissionQueued,
        initial_input: Some(runtime::quiesce::DurableInput {
            id: "initial".into(),
            text: "old planned fixture".into(),
            trusted_user: false,
            model_preference_update: runtime::ModelPreferenceUpdate::Keep,
        }),
        inputs: vec![],
        active: true,
        replay_secret_detected: false,
        resume_requested: false,
        stop_reason: None,
        checkpoint: None,
        snapshot: None,
        tool_intent: vec![],
        provider_input: None,
        boundary_pending: false,
        responses_replay: Default::default(),
        compactions: vec![],
        route_pins: vec![],
    };
    writer
        .save_resume_intent(
            storage::resume_intent::ResumeIntentRecord {
                run_id: run.to_string(),
                incarnation: "old-9001".into(),
                payload: serde_json::to_string(&intent).unwrap(),
            },
            None,
        )
        .unwrap();
    let record = runtime::quiesce::RunRecoveryRecord {
        version: 1,
        run_id: run,
        old_incarnation: "old-9001".into(),
        intent_revision: 0,
        parent: None,
        root: run,
        thread: Some("old-planned-thread".into()),
        project: Some(project.into()),
        role: "Worker".into(),
        recipe: runtime::quiesce::RecoveryRecipe {
            settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy: runtime::quiesce::ResumePolicy::CoreOwned,
            goal_id: None,
            lane: None,
            descriptor: None,
        },
        clean_lane: None,
        waits: vec![],
        deliveries: vec![],
        next_message_id: 1,
        completion: None,
        completion_generation: None,
        idle_turn_observed: false,
        auto_wakes: 0,
        user_reset_generation: 0,
        input_ids: vec![],
    };
    let tx = step(
        create("old-planned-graph-tx"),
        RestartMutation::BeginCapture(vec![RestartExpectedMember {
            run_id: run.to_string(),
            incarnation: "old-9001".into(),
            root_run_id: run.to_string(),
            thread_id: Some("old-planned-thread".into()),
            intent_revision: 0,
            snapshot: None,
            clean_snapshot_header_revision: None,
            pending_follow_up_ids: Vec::new(),
            lane_id: None,
        }]),
    );
    let tx = step(
        tx,
        RestartMutation::SaveComponent(RecoveryManifestRecord {
            manifest_id: "old-planned-graph".into(),
            schema_version: RECOVERY_SCHEMA_VERSION,
            committed: false,
            superseded: false,
            edges: vec![],
            members: vec![RecoveryMemberRecord {
                run_id: run.to_string(),
                incarnation: "old-9001".into(),
                intent_revision: 0,
                snapshot: None,
                resume: true,
                record_json: serde_json::to_string(&record).unwrap(),
            }],
        }),
    );
    let inventory = db
        .restart_learning_inventory(dead.clone(), "suspended-dead".into())
        .unwrap();
    step(tx, RestartMutation::LearningInventory(inventory));

    let tx = step(
        create("old-planned-learning-tx"),
        RestartMutation::BeginCapture(vec![]),
    );
    let inventory = db
        .restart_learning_inventory(unknown.clone(), "suspended-unknown".into())
        .unwrap();
    step(tx, RestartMutation::LearningInventory(inventory));

    create("old-planned-preparing-tx");
    drop(db);
    store.close();
}

/// A product cold start after a real clean stop, beside readable planned captures an
/// older build left without a terminal phase. The cold classification quarantines
/// them, and the learning cleanup that requires this runs after it: the seal is still
/// adopted, and the old graph and learning jobs gain no authority.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_product_cold_start_beside_old_planned_captures_adopts_the_seal_and_fences_their_learning()
 {
    use crate::lifecycle::shutdown_watchdog::test_clock::TestClock;
    use crate::recovery_service::CoreGraphRecovery;
    use event_bus::event::diagnostic_codes::RESTART_COLD_NEEDS_ATTENTION;
    use storage::learning_jobs::LearningJobState;
    use storage::recovery::RecoveryClaimState;
    use storage::recovery::restart::{RestartDisposition, RestartPhase};

    let Some(home) = cold_fixture_child().await else {
        return;
    };

    let (dir, mut host) =
        boot_configured_composition(Arc::new(Model::default()), true, Some(COLD_FIXTURE_CONFIG))
            .await;
    let root = dir.path().canonicalize().unwrap();
    let core = RestartCoordinator::new(&host);
    let parked = chat(&host, "parked").await;
    let storage = host.storage_config().clone();
    let config = core_instance::ConfigIdentity::new(&root).unwrap();
    let mut meta = metadata(&host);
    meta.config_identity = config.identity().into();
    let operation = core
        .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
        .unwrap();
    let result = operation.finished().await;
    assert!(
        matches!(result, CleanStopProgress::Sealed { .. }),
        "{result:?}"
    );
    host.shutdown().await.unwrap();
    drop((operation, core, host));

    // Written after the seal: a predecessor start would quarantine them itself.
    write_old_planned_captures(&storage, config.identity(), &root);
    let origins = learning_origins(&storage.db_path);

    // This child runs only this test, so it can install the product's saved log
    // process-wide, which also covers the threads off the async workers.
    let saved_log = home.join("old-planned-captures.log");
    let layer = crate::logging::file_layer(std::fs::File::create(&saved_log).unwrap());
    tracing::subscriber::set_global_default(tracing_subscriber::Layer::with_subscriber(
        layer,
        tracing_subscriber::registry(),
    ))
    .unwrap();

    let sockets = test_socket_dir::SplitDir::new();
    let launch = core_instance::LaunchGuard::acquire(&config).unwrap();
    let instance = Arc::new(core_instance::Instance::acquire(&launch, sockets.sockets()).unwrap());
    drop(launch);
    let mut cold = BootstrappedHost::open_cold_product(
        BootstrapOptions {
            config_dir: root.clone(),
            project_root: root.clone(),
            ownership_root: root.join("o"),
        },
        &instance.identity,
    )
    .await
    .unwrap();
    let collector = cold.graph_collector().clone();
    let mut events = cold.runtime.event_bus().subscribe();
    let hook = CoreGraphRecovery::for_cold_product(instance, TestClock::default().observer());
    cold.activate_cold_product(&hook)
        .await
        .unwrap_or_else(|error| panic!("{error}"));

    // The seal is adopted and its run is resumed.
    let epoch = collector.epoch().expect("the collector is bound");
    let graphs =
        storage::Database::read_owned_graphs(&storage, |db| db.owned_graph_snapshots()).unwrap();
    let adopted: Vec<_> = graphs
        .iter()
        .filter(|graph| graph.adopted_epoch == Some(epoch.0))
        .collect();
    assert_eq!(adopted.len(), 1, "only the seal is adopted");
    let graph = &adopted[0].cas;
    assert!(
        graph
            .manifest
            .members
            .iter()
            .any(|member| member.run_id == parked.to_string())
    );
    assert_eq!(
        graph.component.disposition,
        RestartDisposition::Activated,
        "{:?}",
        graph.component.reason
    );
    assert!(
        matches!(
            graph.claim.as_ref().map(|claim| &claim.state),
            Some(RecoveryClaimState::Activated)
        ),
        "{:?}",
        graph.claim
    );
    cold.runtime.inspect_agent(parked).unwrap();

    // The old captures are terminal, and the old graph is neither claimed nor run.
    let db = storage::Database::open_read_only(&storage.db_path).unwrap();
    let transaction = |id: &str| db.restart_transaction(id).unwrap().unwrap();
    let old = transaction("old-planned-graph-tx");
    assert_eq!(old.phase, RestartPhase::Invalidated);
    assert_eq!(
        transaction("old-planned-learning-tx").phase,
        RestartPhase::Invalidated
    );
    assert_eq!(
        transaction("old-planned-preparing-tx").phase,
        RestartPhase::Aborted
    );
    assert_eq!(old.components.len(), 1);
    assert_eq!(old.components[0].manifest_id, "old-planned-graph");
    assert_eq!(
        old.components[0].disposition,
        RestartDisposition::Quarantined
    );
    assert_eq!(
        old.components[0].reason.as_deref(),
        Some("cold boot has no inherited proof")
    );
    assert!(
        db.recovery_claims()
            .unwrap()
            .iter()
            .all(|claim| claim.manifest_id != "old-planned-graph")
    );
    assert!(cold.runtime.inspect_agent(RunId::new(9001)).is_err());

    // Learning follows the liveness of its origin and its config identity.
    let job = |id: &str| db.learning_job(id).unwrap().unwrap();
    assert_eq!(job("old-dead").state, LearningJobState::Abandoned);
    assert!(db.learning_job_evidence("old-dead").unwrap().is_none());
    for id in ["old-unknown", "unrelated"] {
        assert_eq!(job(id).state, LearningJobState::Interrupted, "{id}");
        assert!(db.learning_job_evidence(id).unwrap().is_some(), "{id}");
    }
    let membership = |id: &str| {
        let members = db.restart_learning_members(id).unwrap();
        assert_eq!(members.len(), 1, "{id}");
        members[0].disposition.clone()
    };
    assert_eq!(membership("old-planned-graph-tx"), "quarantined");
    assert_eq!(membership("old-planned-learning-tx"), "pending");
    assert_eq!(learning_origins(&storage.db_path), origins);

    // The quarantined graph is reported. The diagnostic was emitted before the
    // activation returned, so the pending events already hold it.
    assert!(events.drain_pending_snapshot().iter().any(|event| matches!(
        &event.kind,
        event_bus::EventKind::Diagnostic(diagnostic)
            if diagnostic.code == RESTART_COLD_NEEDS_ATTENTION
    )));
    let log = std::fs::read_to_string(&saved_log).unwrap();
    assert!(
        log.lines().any(|line| {
            line.contains(crate::logging::RESTART_DIAGNOSTIC_TARGET)
                && line.contains("cold startup needs attention")
                && line.contains("did not start 1 quarantined graph(s)")
        }),
        "{log}"
    );
    cold.shutdown().await.unwrap();
}

async fn stop_during_accepted_clean_stop(direct: bool) {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_composition(model.clone(), true).await;
    let core = RestartCoordinator::new(&host);
    let handler = host
        .host
        .lock()
        .unwrap()
        .service()
        .restart_stop_handler()
        .unwrap();
    let target = chat(&host, "target").await;
    let parked = chat(&host, "parked").await;
    let calls = model.0.load(std::sync::atomic::Ordering::SeqCst);
    // The held permit keeps the clean stop between its interrupt and its capture.
    let held = core.0.gate.enter_admin_audit().unwrap();
    let meta = metadata(&host);
    let operation = core
        .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
        .unwrap();
    operation
        .subscribe()
        .wait_for(|progress| matches!(progress, CleanStopProgress::Interrupted))
        .await
        .unwrap();
    assert_eq!(core.snapshot().phase, RestartPhase::ShuttingDown);
    assert_eq!(core.0.gate.phase(), HostRestartPhase::ShuttingDown);
    let result = if direct {
        host.runtime.stop(target, StopScope::SelfOnly)
    } else {
        handler.stop(target, StopScope::SelfOnly)
    };
    result.unwrap();
    assert_eq!(
        host.runtime.wait(target).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    drop(held);
    let sealed = operation.finished().await;
    assert!(
        matches!(sealed, CleanStopProgress::Sealed { .. }),
        "{sealed:?}"
    );
    let db = storage::Database::open_read_only(&host.storage_config().db_path).unwrap();
    let payload = |run: RunId| -> serde_json::Value {
        serde_json::from_str(&db.resume_intent(&run.to_string()).unwrap().unwrap().payload).unwrap()
    };
    assert_eq!(payload(target)["stop_reason"], "operator_stopped");
    assert_eq!(payload(parked)["active"], true);
    assert!(payload(parked)["stop_reason"].is_null());
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), calls);
}

#[tokio::test]
async fn a_host_stop_during_an_accepted_clean_stop_is_delivered_before_capture() {
    stop_during_accepted_clean_stop(false).await;
}

#[tokio::test]
async fn a_direct_stop_during_an_accepted_clean_stop_is_delivered_before_capture() {
    stop_during_accepted_clean_stop(true).await;
}

#[tokio::test]
async fn duplicate_clean_stop_requests_share_one_sealed_result() {
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let run = chat(&host, "duplicate").await;
    let meta = metadata(&host);
    let stop = core
        .request_clean_stop(&mut host, CleanStopOrigin::Signal, 1, meta.clone())
        .unwrap();
    let duplicate = core
        .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta.clone())
        .unwrap();
    let result = stop.finished().await;
    assert!(
        matches!(result, CleanStopProgress::Sealed { .. }),
        "{result:?}"
    );
    assert_eq!(duplicate.finished().await, result);
    assert!(
        host.runtime
            .send_message(run, "after clean stop".into())
            .is_err()
    );
    assert_eq!(core.0.gate.phase(), HostRestartPhase::ShuttingDown);
    let sealed: Vec<_> = storage::Database::open_read_only(&host.storage_config().db_path)
        .unwrap()
        .restart_transactions()
        .unwrap()
        .into_iter()
        .filter(|tx| tx.phase == storage::recovery::restart::RestartPhase::Sealed)
        .map(|tx| tx.metadata.restart_id)
        .collect();
    assert_eq!(sealed, [meta.restart_id]);
}
