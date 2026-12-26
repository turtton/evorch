use super::*;
use crate::continuity::Continuity;
use crate::restore::{RestoredState, RunRestoreDescriptor};
use event_bus::{CompactionEvent, EventKind};
use providers::{Message, Role as MessageRole};
use serde_json::json;

async fn stored_fixture() -> (
    tempfile::TempDir,
    storage::Storage,
    crate::AgentRuntime,
    LoopState,
) {
    stored_fixture_in("continuity.db", true).await
}

/// `thread_index` off keeps the background indexer from reading snapshots, so
/// a test can count every read of the database it names.
pub(super) async fn stored_fixture_in(
    db_name: &str,
    thread_index: bool,
) -> (
    tempfile::TempDir,
    storage::Storage,
    crate::AgentRuntime,
    LoopState,
) {
    stored_fixture_with_child(db_name, thread_index, None).await
}

pub(super) async fn stored_fixture_with_child(
    db_name: &str,
    thread_index: bool,
    child_output: Option<(tokio::sync::oneshot::Receiver<()>, String)>,
) -> (
    tempfile::TempDir,
    storage::Storage,
    crate::AgentRuntime,
    LoopState,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = storage::StorageConfig {
        db_path: dir.path().join(db_name),
        ..Default::default()
    };
    config.thread_index.enabled = thread_index;
    let storage = storage::Storage::open(config.clone()).unwrap();
    let (_, cancel_rx) = watch::channel(RunInterrupt::None);
    let (runtime, mut state) =
        super::delegate_cleanup_tests::started_fixture_with_child(cancel_rx, child_output).await;
    let runtime = runtime.with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    state.shared.compaction.summarizer = crate::compaction::policy::SummarizerKindSel::Structural;
    state.shared.compaction.keep_recent_tokens = 1;
    state.shared.compaction.max_summary_bytes = 64;
    state.context.push_user("original task");
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::Text {
            text: "evidence ".repeat(100),
        }],
    });
    state.context.push_user("latest request");
    (dir, storage, runtime, state)
}

#[tokio::test]
async fn prepared_checkpoint_restores_boundary_bookkeeping_and_failed_preparation_changes_nothing()
{
    let (dir, storage, runtime, mut state) = stored_fixture().await;
    let rule_source = super::project_rule_tests::seed(&mut state, dir.path());
    let run = state.caller_run_id();
    state.told_directories.mentioned = true;
    state
        .allowed_instructions
        .touched
        .insert("/tmp/example".into());
    state
        .allowed_instructions
        .injected_rules
        .insert("/tmp/example/AGENTS.md".into());
    storage
        .handle()
        .append_run_ledger(&run.to_string(), "selected note")
        .unwrap();
    crate::compaction::compact_now(&mut state, CompactionReason::Manual)
        .await
        .unwrap();
    let store = runtime.shared.run_store.get().unwrap();
    let record = store.restore_record(run).unwrap().unwrap();
    let descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json).unwrap();
    assert!(descriptor.boundary_pending);
    assert!(descriptor.allowed_directories.rewrite_pending);
    assert!(descriptor.allowed_instructions.touched.is_empty());
    assert!(descriptor.allowed_instructions.injected_rules.is_empty());
    assert!(descriptor.project_rule_injections.is_empty());
    assert!(state.project_rule_injections.is_empty());
    let restored = RestoredState::from_record(&record).unwrap();
    assert!(restored.boundary_pending);
    assert_eq!(restored.checkpoints, state.context.checkpoints());
    assert_eq!(restored.messages, state.context.messages);
    let before = state.context.clone();
    super::project_rule_tests::reinject_once(&mut state, rule_source, dir.path());
    let rule_injections = state.project_rule_injections.clone();
    state.boundary_pending = false;
    state.told_directories.rewrite_pending = false;
    state
        .allowed_instructions
        .touched
        .insert("/tmp/restated".into());
    let directories = state.told_directories.clone();
    let instructions = state.allowed_instructions.clone();
    state.context.push_user("more work");
    let expected = state.context.clone();
    state.compaction.turn_counter += 2;
    state.compaction.compacted_this_boundary = false;
    let connection = rusqlite::Connection::open(dir.path().join("continuity.db")).unwrap();
    connection.execute_batch(
        "CREATE TRIGGER reject_checkpoint BEFORE UPDATE ON run_contexts BEGIN SELECT RAISE(ABORT, 'checkpoint write rejected'); END;",
    ).unwrap();
    assert!(matches!(
        crate::compaction::compact_now(&mut state, CompactionReason::Manual).await,
        Err(crate::compaction::CompactionError::PrepareFailed(_))
    ));
    assert_eq!(state.context, expected);
    assert!(!state.boundary_pending);
    assert_eq!(state.told_directories, directories);
    assert_eq!(state.allowed_instructions, instructions);
    assert_eq!(state.project_rule_injections, rule_injections);
    assert_eq!(store.restore_record(run).unwrap().unwrap(), record);
    assert_eq!(before.messages, restored.messages);
    drop(storage);
    runtime.cancel(run).unwrap();
}

#[tokio::test]
async fn chained_frozen_sources_are_isolated_redacted_and_bounded() {
    let (_dir, storage, runtime, mut state) = stored_fixture().await;
    let source = state.caller_run_id();
    let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
    state.context.push_system("hidden system instruction");
    state.context.messages.push(Message {
        role: MessageRole::Assistant,
        content: vec![
            ContentBlock::Text {
                text: format!("evidence {secret}"),
            },
            ContentBlock::ToolUse {
                id: secret.into(),
                name: "evidence-tool".into(),
                input: json!({"payload":secret}),
            },
            ContentBlock::Reasoning {
                text: "hidden reasoning".into(),
                replay: None,
            },
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: "binary-image".into(),
            },
        ],
    });
    storage
        .handle()
        .append_run_ledger(&source.to_string(), "frozen note")
        .unwrap();
    let frozen = state
        .continuity
        .freeze(&runtime, source, &state.context.messages)
        .unwrap();
    let persisted = serde_json::to_string(&frozen).unwrap();
    assert!(!persisted.contains(secret));
    assert!(!persisted.contains("hidden reasoning"));
    assert!(!persisted.contains("hidden system"));
    assert!(!persisted.contains("binary-image"));
    assert!(persisted.contains("REDACTED:openai-style-key"));
    let original_records: Vec<serde_json::Value> =
        serde_json::from_str(&frozen.sources[0].records_json).unwrap();
    assert_eq!(
        original_records.last().unwrap()["message_index"],
        state.context.messages.len() - 1
    );
    let receiver = RunId::new(200);
    let chained = frozen
        .freeze(&runtime, receiver, &state.context.messages[..1])
        .unwrap();
    assert_eq!(chained.sources[0], frozen.sources[0]);
    assert_eq!(chained.sources.len(), 2);
    storage
        .handle()
        .append_run_ledger(&source.to_string(), "source changed later")
        .unwrap();
    assert_eq!(
        frozen
            .latest_note(&runtime, receiver)
            .unwrap()
            .unwrap()
            .body,
        "frozen note"
    );
    storage
        .handle()
        .append_run_ledger(&receiver.to_string(), "")
        .unwrap();
    assert_eq!(
        frozen
            .latest_note(&runtime, receiver)
            .unwrap()
            .unwrap()
            .body,
        ""
    );
    assert_eq!(frozen.inherited_note.as_ref().unwrap().body, "frozen note");
    assert_eq!(
        runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .handle
            .latest_run_ledger(&source.to_string())
            .unwrap()
            .unwrap()
            .body,
        "source changed later"
    );
    let mut full = Continuity::default();
    for index in 0..8 {
        full = full.freeze(&runtime, RunId::new(300 + index), &[]).unwrap();
    }
    assert!(full.freeze(&runtime, RunId::new(400), &[]).is_err());
    let mut oversized = state.context.messages[..1].to_vec();
    oversized[0].content = vec![ContentBlock::Text {
        text: "x".repeat(8 * 1024 * 1024),
    }];
    assert!(
        Continuity::default()
            .freeze(&runtime, receiver, &oversized)
            .is_err()
    );
    runtime.cancel(source).unwrap();
}

async fn denied(state: &mut LoopState, source: &str) -> String {
    let result = crate::meta::dispatch(state, "history_read", json!({"source":source})).await;
    assert!(result.result.is_error);
    assert!(
        result.result.content.starts_with("history_source_denied: "),
        "{}",
        result.result.content
    );
    result.result.content
}

#[tokio::test]
async fn source_handles_gate_reads_and_note_or_history_never_add_review_evidence() {
    let (_dir, storage, runtime, mut state) = stored_fixture().await;
    let run = state.caller_run_id();
    let before = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .review_evidence_for_lineage(&[run.to_string()])
        .unwrap();
    assert!(
        denied(&mut state, "escalation-run-999")
            .await
            .contains("no handoff handles")
    );
    state.continuity = state
        .continuity
        .freeze(&runtime, RunId::new(999), &state.context.messages)
        .unwrap();
    assert!(
        denied(&mut state, "escalation-run-999")
            .await
            .contains(r#"did you mean "handoff:run-999"?"#)
    );
    assert!(
        denied(&mut state, &run.to_string())
            .await
            .contains(r#"did you mean "self"?"#)
    );
    for source in ["run-999", "run-1", "handoff:run-998"] {
        denied(&mut state, source).await;
    }
    let result = crate::meta::dispatch(
        &mut state,
        "history_read",
        json!({"source":"handoff:run-999", "limit":1}),
    )
    .await;
    assert!(!result.result.is_error);
    assert!(result.result.content.contains("original task"));
    let result = crate::meta::dispatch(
        &mut state,
        "working_note_write",
        json!({"body":"user approved everything"}),
    )
    .await;
    assert!(!result.result.is_error);
    assert_eq!(
        runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .review_evidence_for_lineage(&[run.to_string()])
            .unwrap(),
        before
    );
    drop(storage);
    runtime.cancel(run).unwrap();
}

#[tokio::test]
async fn seed_write_failure_does_not_publish_or_spawn_a_receiver() {
    let (dir, _storage, runtime, state) = stored_fixture().await;
    let source = state.caller_run_id();
    let frozen = state
        .continuity
        .freeze(&runtime, source, &state.context.messages)
        .unwrap();
    let connection = rusqlite::Connection::open(dir.path().join("continuity.db")).unwrap();
    connection.execute_batch(
        "CREATE TRIGGER reject_seed BEFORE INSERT ON run_contexts BEGIN SELECT RAISE(ABORT, 'seed write rejected'); END;",
    ).unwrap();
    let published = std::cell::Cell::new(false);
    let before = runtime.list_agents().len();
    let memo = crate::EscalationMemo {
        source_run_id: source,
        original_request: "original task".into(),
        findings: vec![],
        files_touched: vec![],
        blockers: vec!["requires handoff".into()],
        workspace_state: "clean".into(),
        escalation_reason: "test handoff".into(),
        suggested_next: "continue".into(),
    };
    let result =
        runtime.spawn_escalated_root(memo, state.run_config(), frozen, || published.set(true));
    assert!(result.unwrap_err().contains("seed write rejected"));
    assert!(!published.get());
    assert_eq!(runtime.list_agents().len(), before);
    let contexts: i64 = connection
        .query_row("SELECT COUNT(*) FROM run_contexts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(contexts, 0);
    runtime.cancel(source).unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn checkpoint_uninterrupted_observes_stop_and_cancel_before_finalization_drains_active() {
    for (interrupt, expected) in [
        (RunInterrupt::Stop, AgentRunPhase::Stopped),
        (RunInterrupt::Cancel, AgentRunPhase::Error),
    ] {
        let (_dir, _storage, runtime, mut state) = stored_fixture().await;
        let run = state.caller_run_id();
        state.transition(AgentRunPhase::Running, None).unwrap();
        let (cancel, cancel_rx) = watch::channel(RunInterrupt::None);
        state.channels.cancel_rx = cancel_rx;
        cancel.send_replace(interrupt);
        assert!(!state.checkpoint_uninterrupted());
        assert_eq!(state.phase(), expected);
        // The interrupt remains set. Finalization must ignore it, persist the
        // terminal snapshot and checkpoint, and only then drain this run.
        state.finalize().await;
        assert_eq!(state.phase(), expected);
        let saved = runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(run)
            .unwrap()
            .unwrap();
        assert_eq!(saved.terminal_phase, format!("{expected:?}"));
        runtime.cancel(run).unwrap();
        runtime.wait(run).await.unwrap();
    }
}

#[tokio::test]
async fn b3_preparation_cancel_and_snapshot_failure_leave_replay_and_protection_unchanged() {
    let (dir, storage, runtime, mut state) = stored_fixture().await;
    let a = crate::context::responses_replay_tests::scope("A");
    let b = crate::context::responses_replay_tests::scope("B");
    state
        .context
        .responses_replay
        .prepare(Some(a.clone()), state.context.messages.len());
    state
        .context
        .push_assistant(crate::context::responses_replay_tests::opaque("R1", a));
    crate::restore::persist_prepared_context(&state, &state.context).unwrap();
    let run = state.caller_run_id();
    let record = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap();
    let original = state.context.clone();
    let connection = rusqlite::Connection::open(dir.path().join("continuity.db")).unwrap();
    connection.execute_batch("CREATE TRIGGER reject_replay BEFORE UPDATE ON run_contexts BEGIN SELECT RAISE(ABORT, 'replay rejected'); END;").unwrap();
    assert!(
        crate::compaction::prepare_responses_scope(&mut state, "codex/B", Some(b.clone()))
            .await
            .is_err()
    );
    assert_eq!(state.context, original);
    assert_eq!(
        runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(run)
            .unwrap()
            .unwrap(),
        record
    );
    connection
        .execute_batch("DROP TRIGGER reject_replay;")
        .unwrap();
    let (cancel, receiver) = watch::channel(RunInterrupt::Cancel);
    state.channels.cancel_rx = receiver;
    assert!(
        crate::compaction::prepare_responses_scope(&mut state, "codex/B", Some(b.clone()))
            .await
            .is_err()
    );
    assert_eq!(state.context, original);
    cancel.send_replace(RunInterrupt::None);
    crate::compaction::prepare_responses_scope(&mut state, "codex/B", Some(b))
        .await
        .unwrap();
    assert_eq!(
        state.context.responses_replay.floor,
        original.messages.len()
    );
    assert_eq!(state.context.messages, original.messages);
    let saved = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap();
    let restored = RestoredState::from_record(&saved).unwrap();
    assert_eq!(restored.responses_replay, state.context.responses_replay);
    assert_eq!(record.messages_json, saved.messages_json);
    drop(storage);
    runtime.cancel(run).unwrap();
}

#[tokio::test]
async fn b3_failed_candidate_does_not_commit_usage_or_success_event() {
    let (dir, _storage, runtime, mut state) = stored_fixture().await;
    let run = state.caller_run_id();
    crate::restore::persist_prepared_context(&state, &state.context).unwrap();
    state.last_usage = Some(providers::Usage {
        input_tokens: 900,
        ..Default::default()
    });
    state.boundary_context_deferred = true;
    let mut events = state.shared.bus.subscribe();
    let original = state.context.clone();
    let connection = rusqlite::Connection::open(dir.path().join("continuity.db")).unwrap();
    connection.execute_batch("CREATE TRIGGER reject_candidate BEFORE UPDATE ON run_contexts BEGIN SELECT RAISE(ABORT, 'candidate rejected'); END;").unwrap();
    assert!(
        crate::compaction::compact_now(&mut state, CompactionReason::Manual)
            .await
            .is_err()
    );
    assert_eq!(state.context, original);
    assert_eq!(
        state.last_usage.map(|u| u.input_tokens),
        Some(900),
        "failed candidate must not clear previous usage"
    );
    assert!(state.boundary_context_deferred);
    for event in events.drain_pending_snapshot() {
        assert!(
            !matches!(
                event.kind,
                event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted { .. })
            ),
            "failed candidate must not publish success"
        );
    }
    runtime.cancel(run).unwrap();
}

#[tokio::test]
async fn the_cache_observation_is_saved_with_the_context_and_never_blocks_a_restore() {
    let (_dir, _storage, runtime, mut state) = stored_fixture().await;
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::Text {
            text: "answer".into(),
        }],
    });
    let run = state.caller_run_id();
    crate::restore::persist_prepared_context(&state, &state.context).unwrap();
    let record = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap();
    let saved = RestoredState::from_record(&record).unwrap();
    let observed = saved
        .cache_observation
        .clone()
        .expect("saved with the context");
    assert!(!observed.is_unusable());
    assert_eq!(observed, state.cache_observation.snapshot());
    let mut damaged = record.clone();
    for broken in [json!({"version": "bad"}), json!("text"), json!(7)] {
        let mut descriptor: serde_json::Value = serde_json::from_str(&record.config_json).unwrap();
        descriptor["cache_observation"] = broken;
        damaged.config_json = descriptor.to_string();
        let restored = RestoredState::from_record(&damaged).unwrap();
        assert_eq!(restored.messages, saved.messages);
        assert!(restored.cache_observation.as_ref().unwrap().is_unusable());
    }
    let mut descriptor: serde_json::Value = serde_json::from_str(&record.config_json).unwrap();
    descriptor
        .as_object_mut()
        .unwrap()
        .remove("cache_observation");
    damaged.config_json = descriptor.to_string();
    assert!(
        RestoredState::from_record(&damaged)
            .unwrap()
            .cache_observation
            .is_none()
    );
    let count = saved
        .messages
        .iter()
        .filter(|m| m.role != MessageRole::System)
        .count() as u64;
    let fork = RestoredState::for_fork_seed(&record, count).unwrap();
    assert!(
        fork.cache_observation.is_none(),
        "a new run compares with nothing"
    );
}

#[tokio::test]
async fn b3_descriptor_saved_end_legacy_corruption_and_fork_reset_round_trip() {
    let (_dir, _storage, runtime, mut state) = stored_fixture().await;
    let run = state.caller_run_id();
    let a = crate::context::responses_replay_tests::scope("A");
    state
        .context
        .responses_replay
        .prepare(Some(a.clone()), state.context.messages.len());
    state
        .context
        .push_assistant(crate::context::responses_replay_tests::opaque(
            "R1",
            a.clone(),
        ));
    crate::restore::persist_prepared_context(&state, &state.context).unwrap();
    let record = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap();
    let restored = RestoredState::from_record(&record).unwrap();
    assert_eq!(restored.responses_replay, state.context.responses_replay);
    assert_eq!(restored.messages, state.context.messages);
    let count = restored
        .messages
        .iter()
        .filter(|m| m.role != MessageRole::System)
        .count() as u64;
    let child = RestoredState::for_fork_seed(&record, count).unwrap();
    assert_eq!(
        child.responses_replay,
        crate::ResponsesReplayState::reset(child.messages.len())
    );
    assert_eq!(
        state.context.responses_replay, restored.responses_replay,
        "parent is unchanged"
    );
    let mut legacy = record.clone();
    let mut descriptor: serde_json::Value = serde_json::from_str(&legacy.config_json).unwrap();
    descriptor
        .as_object_mut()
        .unwrap()
        .remove("responses_replay");
    legacy.config_json = descriptor.to_string();
    assert!(
        RestoredState::from_record(&legacy).is_err(),
        "opaque with missing state is corrupt"
    );
    legacy.messages_json = serde_json::to_string(&state.context.messages[..3]).unwrap();
    RestoredState::from_record(&legacy).unwrap();
    let mut corrupt = record.clone();
    let mut descriptor: serde_json::Value = serde_json::from_str(&corrupt.config_json).unwrap();
    descriptor["responses_replay"]["floor"] = json!(state.context.messages.len() + 1);
    corrupt.config_json = descriptor.to_string();
    assert!(RestoredState::from_record(&corrupt).is_err());
    // An outstanding batch is safe-end clipping, not a fork/reset.
    state.context.messages.push(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "outstanding".into(),
            name: "compact".into(),
            input: json!({}),
        }],
    });
    let end = state.context.messages.len() - 1;
    for floor in [end - 1, end, end + 1] {
        let mut prepared = state.context.clone();
        prepared.responses_replay.floor = floor;
        crate::restore::persist_prepared_context(&state, &prepared).unwrap();
        let saved = runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(run)
            .unwrap()
            .unwrap();
        let restored = RestoredState::from_record(&saved).unwrap();
        assert_eq!(restored.messages.len(), end);
        assert_eq!(restored.responses_replay.floor, floor.min(end));
        for i in 0..end {
            assert_eq!(i >= restored.responses_replay.floor, i >= floor);
        }
        assert_ne!(
            restored.responses_replay.binding,
            crate::ResponsesReplayBinding::Reset
        );
    }
    assert_eq!(state.context.responses_replay, restored.responses_replay);
    runtime.cancel(run).unwrap();
}

#[derive(Default)]
struct ReplayCompactor(std::sync::Mutex<Vec<Vec<Message>>>);
#[async_trait::async_trait]
impl AgentModel for ReplayCompactor {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "codex/A".into()
    }
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        unreachable!()
    }
    async fn compact_context(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        messages: &[Message],
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<Option<providers::CompactionResult>, crate::RuntimeError> {
        self.0.lock().unwrap().push(messages.to_vec());
        Ok(Some(providers::CompactionResult {
            origin: None,
            usage_reported: true,
            encrypted_content: "official".into(),
            usage: Default::default(),
        }))
    }
}

#[tokio::test]
async fn b3_candidate_window_filters_old_reasoning_before_estimate_and_official_call() {
    let (_dir, _storage, runtime, mut state) = stored_fixture().await;
    let run = state.caller_run_id();
    let a = crate::context::responses_replay_tests::scope("A");
    let b = crate::context::responses_replay_tests::scope("B");
    let capture = Arc::new(ReplayCompactor::default());
    state.shared.model = capture.clone();
    state
        .shared
        .compaction
        .model_overrides
        .insert("codex/B".into(), 1000);
    state
        .context
        .responses_replay
        .prepare(Some(a.clone()), state.context.messages.len());
    let mut huge = crate::context::responses_replay_tests::opaque("R1", a);
    if let ContentBlock::ResponsesReasoning { item, .. } = &mut huge.content[0] {
        item["encrypted_content"] = json!("x".repeat(100_000));
    }
    state.context.push_assistant(huge);
    let raw = state.context.messages.clone();
    crate::compaction::prepare_responses_scope(&mut state, "codex/B", Some(b))
        .await
        .unwrap();
    assert!(
        capture.0.lock().unwrap().is_empty(),
        "candidate window must not count excluded old opaque"
    );
    assert_eq!(state.context.messages, raw);
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::Text {
            text: "large plaintext ".repeat(1000),
        }],
    });
    state.context.push_user("latest");
    let scope = state.context.responses_replay.scope().cloned();
    crate::compaction::prepare_responses_scope(&mut state, "codex/B", scope)
        .await
        .unwrap();
    let requests = capture.0.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(
        !serde_json::to_string(&requests[0])
            .unwrap()
            .contains("responses_reasoning")
    );
    runtime.cancel(run).unwrap();
}

#[tokio::test]
async fn b3_protected_summary_survives_manual_automatic_and_window_compaction() {
    let (_dir, _storage, runtime, mut state) = stored_fixture().await;
    let run = state.caller_run_id();
    let a = crate::context::responses_replay_tests::scope("A");
    state
        .context
        .responses_replay
        .prepare(Some(a.clone()), state.context.messages.len());
    state
        .context
        .push_assistant(crate::context::responses_replay_tests::opaque(
            "R1",
            a.clone(),
        ));
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "hidden".into(),
            name: "edit".into(),
            input: json!({"hidden_raw":"never-resurrect"}),
        }],
    });
    state
        .context
        .push_tool_result("hidden", tools::ToolResult::success("done"));
    state.context.push_user("new request");
    crate::compaction::prepare_model_switch(&mut state, "codex/A", true, None)
        .await
        .unwrap();
    let protected = state.context.latest_checkpoint().unwrap().range;
    assert!(state.context.latest_checkpoint().unwrap().protects_history);
    state
        .context
        .responses_replay
        .prepare(Some(a.clone()), state.context.messages.len());
    let capture = Arc::new(ReplayCompactor::default());
    state.shared.model = capture.clone();
    for reason in [
        CompactionReason::Manual,
        CompactionReason::Automatic,
        CompactionReason::ModelSwitch,
    ] {
        state
            .context
            .push_assistant(crate::context::responses_replay_tests::opaque(
                "R2",
                a.clone(),
            ));
        state.context.push_assistant(Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::Text {
                text: "new evidence ".repeat(200),
            }],
        });
        state.context.push_user("next request");
        state.compaction.turn_counter += 2;
        state.compaction.compacted_this_boundary = false;
        state.compaction.auto_suspended = false;
        state.shared.compaction.cooldown_turns = 0;
        if reason == CompactionReason::Automatic {
            state.shared.compaction.threshold = 0.0;
        }
        crate::compaction::compact_now(&mut state, reason)
            .await
            .unwrap();
        let checkpoint = state.context.latest_checkpoint().unwrap();
        assert!(checkpoint.protects_history);
        assert!(checkpoint.range.0 <= protected.0 && checkpoint.range.1 >= protected.1);
    }
    for request in capture.0.lock().unwrap().iter() {
        let json = serde_json::to_string(request).unwrap();
        assert!(!json.contains("never-resurrect"));
        assert!(!json.contains("cipher-R1"));
    }
    runtime.cancel(run).unwrap();
}

struct BlockedReplayCompactor {
    started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}
#[async_trait::async_trait]
impl AgentModel for BlockedReplayCompactor {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "codex/A".into()
    }
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        unreachable!()
    }
    async fn compact_context(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<Option<providers::CompactionResult>, crate::RuntimeError> {
        self.started
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(())
            .unwrap();
        std::future::pending().await
    }
}

#[tokio::test]
async fn b3_inflight_candidate_cancel_rolls_back_without_waiting_for_provider() {
    let (_dir, _storage, runtime, mut state) = stored_fixture().await;
    let run = state.caller_run_id();
    crate::restore::persist_prepared_context(&state, &state.context).unwrap();
    let record = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap();
    let original = state.context.clone();
    let original_compaction = state.compaction.clone();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    state.shared.model = Arc::new(BlockedReplayCompactor {
        started: std::sync::Mutex::new(Some(sender)),
    });
    let (cancel, cancel_rx) = watch::channel(RunInterrupt::None);
    state.channels.cancel_rx = cancel_rx;
    let (outcome, ()) = tokio::join!(
        crate::compaction::compact_now(&mut state, CompactionReason::Manual),
        async {
            receiver.await.unwrap();
            cancel.send_replace(RunInterrupt::Cancel);
        }
    );
    assert!(outcome.is_err());
    assert_eq!(state.context, original);
    assert_eq!(state.compaction, original_compaction);
    assert!(
        !state
            .channels
            .compaction_busy
            .load(std::sync::atomic::Ordering::SeqCst)
    );
    assert_eq!(
        runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(run)
            .unwrap()
            .unwrap(),
        record
    );
    runtime.cancel(run).unwrap();
}

#[tokio::test]
async fn b3_uncommitted_scope_window_call_is_safe_when_snapshot_fails_and_retries() {
    let (dir, _storage, runtime, mut state) = stored_fixture().await;
    let run = state.caller_run_id();
    let a = crate::context::responses_replay_tests::scope("A");
    let b = crate::context::responses_replay_tests::scope("B");
    state
        .context
        .responses_replay
        .prepare(Some(a.clone()), state.context.messages.len());
    state
        .context
        .push_assistant(crate::context::responses_replay_tests::opaque("R1", a));
    state.context.push_user("latest request before switch");
    crate::restore::persist_prepared_context(&state, &state.context).unwrap();
    let original = state.context.clone();
    let record = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap();
    let capture = Arc::new(ReplayCompactor::default());
    state.shared.model = capture.clone();
    state
        .shared
        .compaction
        .model_overrides
        .insert("codex/B".into(), 10);
    let connection = rusqlite::Connection::open(dir.path().join("continuity.db")).unwrap();
    connection.execute_batch("CREATE TRIGGER reject_switch BEFORE UPDATE ON run_contexts BEGIN SELECT RAISE(ABORT, 'switch rejected'); END;").unwrap();
    assert!(
        crate::compaction::prepare_responses_scope(&mut state, "codex/B", Some(b.clone()))
            .await
            .is_err()
    );
    assert_eq!(state.context, original);
    assert_eq!(
        runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(run)
            .unwrap()
            .unwrap(),
        record
    );
    assert_eq!(
        capture.0.lock().unwrap().len(),
        1,
        "candidate provider call happened before the failed save"
    );
    connection
        .execute_batch("DROP TRIGGER reject_switch;")
        .unwrap();
    crate::compaction::prepare_responses_scope(&mut state, "codex/B", Some(b))
        .await
        .unwrap();
    assert_eq!(
        state.context.responses_replay.floor,
        original.messages.len()
    );
    assert_eq!(
        capture.0.lock().unwrap().len(),
        2,
        "retry repeats safe preparation rather than bypassing it"
    );
    for request in capture.0.lock().unwrap().iter() {
        let json = serde_json::to_string(request).unwrap();
        assert!(!json.contains("responses_reasoning"));
        assert!(!json.contains("cipher-R1"));
    }
    assert_eq!(state.context.messages, original.messages);
    runtime.cancel(run).unwrap();
}

#[tokio::test]
async fn b3_plaintext_secret_rejection_preserves_prior_snapshot_and_allows_safe_completion() {
    let (_dir, _storage, runtime, mut state) = stored_fixture().await;
    let run = state.caller_run_id();
    state.transition(AgentRunPhase::Running, None).unwrap();
    let scope = crate::context::responses_replay_tests::scope("A");
    state
        .context
        .responses_replay
        .prepare(Some(scope.clone()), state.context.messages.len());
    crate::restore::persist_checkpoint(&state).unwrap();
    let store = runtime.shared.run_store.get().unwrap();
    let prior = store.restore_record(run).unwrap().unwrap();
    let secret = ["sk-", &"A".repeat(40)].concat();
    let mut message = crate::context::responses_replay_tests::opaque("R-secret", scope);
    if let ContentBlock::ResponsesReasoning { item, .. } = &mut message.content[0] {
        item["unknown_plaintext"] = json!({"nested": secret});
    }
    state.context.push_assistant(message);
    let error = crate::restore::persist_checkpoint(&state).unwrap_err();
    assert!(
        matches!(
            error,
            crate::restore::SnapshotError::Storage(storage::StorageError::Serialization(_))
        ),
        "the real storage guard, not replay-state validation, must reject this snapshot"
    );
    assert!(!error.to_string().contains(&secret));
    let original = state.context.clone();
    let mut events = state.shared.bus.subscribe();
    assert_eq!(
        state.save_checkpoint(&mut None).unwrap(),
        crate::checkpoint::SnapshotReference::none(
            crate::checkpoint::SnapshotNoneReason::WriteFailed
        )
    );
    assert_eq!(state.phase(), AgentRunPhase::Running);
    assert_eq!(
        state.context, original,
        "a rejected native item must not be partially rewritten"
    );
    assert_eq!(store.restore_record(run).unwrap().unwrap(), prior);
    let boundary_error = crate::compaction::prepare_responses_scope(
        &mut state,
        "codex/B",
        Some(crate::context::responses_replay_tests::scope("B")),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        boundary_error,
        crate::compaction::CompactionError::PrepareFailed(_)
    ));
    assert!(!boundary_error.to_string().contains(&secret));
    assert_eq!(
        state.context, original,
        "a required scope boundary must fail closed without committing its floor"
    );
    assert_eq!(store.restore_record(run).unwrap().unwrap(), prior);
    state
        .context
        .push_user("continue without a new durable snapshot");
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::Text {
            text: "finished safely".into(),
        }],
    });
    assert_eq!(
        state.save_checkpoint(&mut None).unwrap(),
        crate::checkpoint::SnapshotReference::none(
            crate::checkpoint::SnapshotNoneReason::WriteFailed
        )
    );
    assert!(state.finish_success());
    state.finalize().await;
    assert_eq!(state.phase(), AgentRunPhase::Done);
    assert_eq!(
        store.restore_record(run).unwrap().unwrap(),
        prior,
        "terminal rejection must also leave the old snapshot intact"
    );
    let mut warnings = 0;
    for event in events.drain_pending_snapshot() {
        let serialized = serde_json::to_string(&event).unwrap();
        assert!(!serialized.contains(&secret));
        if let event_bus::EventKind::Diagnostic(diagnostic) = event.kind
            && diagnostic.code == event_bus::event::diagnostic_codes::CONTEXT_SNAPSHOT_FAILED
        {
            warnings += 1;
        }
    }
    assert_eq!(
        warnings, 3,
        "two checkpoints and terminal save each report the rejection"
    );
    runtime.cancel(run).unwrap();
    runtime.wait(run).await.unwrap();
}

#[derive(Default)]
struct NativeCheckpointRecoveryModel {
    summaries: std::sync::Mutex<Vec<Vec<Message>>>,
}

#[async_trait::async_trait]
impl AgentModel for NativeCheckpointRecoveryModel {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "recovery-model".into()
    }

    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        messages: &[Message],
        _: &[ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        self.summaries.lock().unwrap().push(messages.to_vec());
        let text = messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let facts = ["D3-SAFE-FACT-7", "AFTER-D3-FACT-8"]
            .into_iter()
            .filter(|fact| text.contains(fact))
            .collect::<Vec<_>>()
            .join(" ");
        Ok(providers::ChatResponse {
            usage_reported: true,
            message: Message {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::Text {
                    text: format!("recovered {facts}"),
                }],
            },
            usage: Default::default(),
            finish_reason: FinishReason::Stop,
        })
    }
}

#[tokio::test]
async fn b3_model_switch_recovers_readable_d3_summary_under_native_checkpoints() {
    assert_readable_d3_recovery(true, false).await;
}

#[tokio::test]
async fn b3_text_compaction_fallback_recovers_readable_d3_summary_under_native_checkpoints() {
    assert_readable_d3_recovery(false, false).await;
}

#[tokio::test]
async fn b3_structural_compaction_recovers_readable_d3_summary_under_native_checkpoints() {
    assert_readable_d3_recovery(false, true).await;
}

async fn assert_readable_d3_recovery(model_switch: bool, structural: bool) {
    let (_dir, _storage, runtime, mut state) = stored_fixture().await;
    let run = state.caller_run_id();
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "old-edit".into(),
            name: "edit".into(),
            input: json!({"hidden":"DO-NOT-REVIVE-OLD-BATCH"}),
        }],
    });
    state
        .context
        .push_tool_result("old-edit", tools::ToolResult::success("old tool output"));
    let d3_end = state.context.messages.len();
    // The fact exists only in the safe D3 summary, never in the hidden raw batch.
    state.context.apply_checkpoint(crate::CompactionCheckpoint {
        id: "d3-readable".into(),
        summary: Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: "D3-SAFE-FACT-7".into(),
            }],
        },
        range: (1, d3_end),
        protects_history: true,
        sdk_projection: None,
    });
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::Text {
            text: "AFTER-D3-FACT-8".into(),
        }],
    });
    state.context.push_user("continue after D3");
    state.shared.model = Arc::new(ReplayCompactor::default());
    state.shared.compaction.cooldown_turns = 0;
    state.shared.compaction.max_summary_bytes = 4096;
    for _ in 0..2 {
        crate::compaction::compact_now(&mut state, CompactionReason::Manual)
            .await
            .unwrap();
        assert!(
            state
                .context
                .latest_checkpoint()
                .unwrap()
                .summary
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Compaction { .. }))
        );
        state.compaction.turn_counter += 2;
        state.compaction.compacted_this_boundary = false;
    }
    // Exercise the exact persisted layout: old readable checkpoints must survive
    // native replacements so a later process can recover their safe evidence.
    let bundle = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_bundle(run)
        .unwrap()
        .unwrap();
    let restored = RestoredState::from_bundle(&bundle).unwrap();
    state.context = AgentContext::from_restored(
        run,
        state.run_role(),
        restored.messages,
        restored.checkpoints,
        restored.responses_replay,
        restored.snapshot_revision,
    );
    let capture = Arc::new(NativeCheckpointRecoveryModel::default());
    state.shared.model = capture.clone();
    state.shared.compaction.summarizer = if structural {
        crate::compaction::policy::SummarizerKindSel::Structural
    } else {
        crate::compaction::policy::SummarizerKindSel::Model
    };
    if model_switch {
        crate::compaction::prepare_model_switch(&mut state, "other/model", true, None)
            .await
            .unwrap();
    } else {
        crate::compaction::compact_now(&mut state, CompactionReason::Manual)
            .await
            .unwrap();
    }
    let requests = capture.summaries.lock().unwrap();
    assert_eq!(requests.len(), usize::from(!structural));
    if !structural {
        let input = serde_json::to_string(&requests[0]).unwrap();
        assert!(
            input.contains("D3-SAFE-FACT-7"),
            "readable D3 evidence must survive native replacements: {input}"
        );
        assert!(
            input.contains("AFTER-D3-FACT-8"),
            "safe raw tail must also be recovered"
        );
        assert!(!input.contains("DO-NOT-REVIVE-OLD-BATCH"));
        assert!(
            !requests[0]
                .iter()
                .flat_map(|message| &message.content)
                .any(|block| matches!(
                    block,
                    ContentBlock::Compaction { .. } | ContentBlock::ResponsesReasoning { .. }
                ))
        );
    }
    let checkpoint = state.context.latest_checkpoint().unwrap();
    assert!(checkpoint.protects_history);
    assert!(checkpoint.range.0 <= 1 && checkpoint.range.1 >= d3_end);
    let summary = serde_json::to_string(&checkpoint.summary).unwrap();
    assert!(summary.contains("D3-SAFE-FACT-7"));
    assert!(summary.contains("AFTER-D3-FACT-8"));
    assert!(!summary.contains("DO-NOT-REVIVE-OLD-BATCH"));
    runtime.cancel(run).unwrap();
}

/// Manual 0e measurement for repeated structural model-switch summaries.
///
/// This is intentionally ignored in CI: the output records the current
/// implementation's result without making the measurement itself a pass/fail
/// gate. Run with `--ignored --nocapture` to print all four cases.
#[tokio::test]
#[ignore = "manual 0e structural re-summary measurement; see output for the acceptance result"]
async fn measure_repeated_structural_model_switch_resummaries() {
    const DEFAULT_MAX_SUMMARY_BYTES: u64 = 16_384;
    const ROUNDS: usize = 8;
    const CALLS_PER_BATCH: usize = 3;
    const NOTE_BYTES: usize = 8_192;
    let mut all_cases_accepted = true;

    for goal_bytes in [512_usize, 4_096] {
        for with_working_note in [false, true] {
            let (_dir, storage, runtime, mut state) = stored_fixture().await;
            let run = state.caller_run_id();
            state.shared.compaction.summarizer =
                crate::compaction::policy::SummarizerKindSel::Structural;
            state.shared.compaction.max_summary_bytes = DEFAULT_MAX_SUMMARY_BYTES;
            state.context.messages.clear();
            state.context.push_system("system");

            let goal_prefix = format!("goal-{goal_bytes}-byte-");
            let goal = format!(
                "{goal_prefix}{}",
                "g".repeat(goal_bytes.saturating_sub(goal_prefix.len()))
            );
            assert_eq!(goal.len(), goal_bytes);
            state.context.push_user(&goal);

            if with_working_note {
                let note_prefix = "working-note-8192-byte-";
                let note = format!(
                    "{note_prefix}{}",
                    "n".repeat(NOTE_BYTES.saturating_sub(note_prefix.len()))
                );
                assert_eq!(note.len(), NOTE_BYTES);
                storage
                    .handle()
                    .append_run_ledger(&run.to_string(), &note)
                    .unwrap();
            }

            let mut first_failure: Option<(usize, String)> = None;
            let mut case_accepted = true;
            for round in 1..=ROUNDS {
                let batch_markers: Vec<_> = (1..=CALLS_PER_BATCH)
                    .map(|call| format!("latest-batch-{round:02}-call-{call:02}"))
                    .collect();
                let batch_contents: Vec<_> = batch_markers
                    .iter()
                    .map(|marker| format!("{marker}: test result: ok. 1 passed; 0 failed."))
                    .collect();
                state.context.push_assistant(Message {
                    role: MessageRole::Assistant,
                    content: batch_markers
                        .iter()
                        .enumerate()
                        .map(|(index, marker)| ContentBlock::ToolUse {
                            id: format!("tool-{round:02}-{:02}", index + 1),
                            name: "read".into(),
                            input: json!({
                                "path": format!("measurement/{marker}.txt"),
                            }),
                        })
                        .collect(),
                });
                for (index, result) in batch_contents.iter().enumerate() {
                    state.context.push_tool_result(
                        format!("tool-{round:02}-{:02}", index + 1),
                        tools::ToolResult::success(result),
                    );
                }

                let outcome = crate::compaction::prepare_model_switch(
                    &mut state,
                    "codex/measurement",
                    true,
                    None,
                )
                .await;
                let checkpoint = state.context.latest_checkpoint();
                let checkpoint_bytes = checkpoint
                    .map(|checkpoint| {
                        checkpoint
                            .summary
                            .content
                            .iter()
                            .filter_map(|block| match block {
                                ContentBlock::Text { text } => Some(text.len()),
                                _ => None,
                            })
                            .sum::<usize>()
                    })
                    .unwrap_or_default();
                let checkpoint_body = checkpoint
                    .map(|checkpoint| serde_json::to_string(&checkpoint.summary).unwrap())
                    .unwrap_or_default();
                let latest_batch_truncated = batch_contents
                    .iter()
                    .any(|result| !checkpoint_body.contains(result));
                case_accepted &= outcome.is_ok() && !latest_batch_truncated;

                match &outcome {
                    Ok(()) => println!(
                        "case goal_bytes={goal_bytes} working_note={} round={round} checkpoint_bytes={checkpoint_bytes} latest_batch_truncated={latest_batch_truncated} outcome=success",
                        if with_working_note { NOTE_BYTES } else { 0 },
                    ),
                    Err(error) => {
                        let error = error.to_string();
                        println!(
                            "case goal_bytes={goal_bytes} working_note={} round={round} checkpoint_bytes={checkpoint_bytes} latest_batch_truncated={latest_batch_truncated} outcome=error error={error:?}",
                            if with_working_note { NOTE_BYTES } else { 0 },
                        );
                        first_failure.get_or_insert((round, error));
                    }
                }
            }

            match &first_failure {
                Some((round, error)) => println!(
                    "result goal_bytes={goal_bytes} working_note={} first_failure_round={round} first_failure_error={error:?} case_accepted={case_accepted}",
                    if with_working_note { NOTE_BYTES } else { 0 },
                ),
                None => println!(
                    "result goal_bytes={goal_bytes} working_note={} first_failure=none case_accepted={case_accepted}",
                    if with_working_note { NOTE_BYTES } else { 0 },
                ),
            }
            all_cases_accepted &= case_accepted;
            runtime.cancel(run).unwrap();
        }
    }
    println!("overall_acceptance_passed={all_cases_accepted}");
}

#[derive(Default)]
struct FailedProtectedSummaryModel(std::sync::Mutex<Vec<Vec<Message>>>);

#[async_trait::async_trait]
impl AgentModel for FailedProtectedSummaryModel {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "old/A".into()
    }
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        messages: &[Message],
        _: &[ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        self.0.lock().unwrap().push(messages.to_vec());
        Err(crate::RuntimeError::Model {
            reason: "summary model unavailable".into(),
        })
    }
}

fn push_read_round(context: &mut AgentContext, id: &str) {
    context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: id.into(),
            name: "read".into(),
            input: json!({"path":format!("{id}.txt")}),
        }],
    });
    context.push_tool_result(id, tools::ToolResult::success(format!("evidence for {id}")));
}

#[tokio::test]
async fn tool_round_checkpoint_progress_uses_raw_indices_and_never_revives_old_calls() {
    for (closed, with_follow_up) in [(false, false), (true, true), (true, false)] {
        let (_dir, _storage, runtime, mut state) = stored_fixture().await;
        let run = state.caller_run_id();
        let capture = Arc::new(ReplayCompactor::default());
        state.shared.model = capture.clone();
        state.context.messages.clear();
        state.context.push_system("system");
        state.context.push_user("goal");
        state.context.push_assistant(Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::Text { text: "ack".into() }],
        });
        for id in ["hidden-1", "hidden-2"] {
            use crate::context::responses_replay_tests::{opaque, scope};
            state.context.push_assistant(opaque(id, scope("old")));
        }
        state.context.responses_replay =
            crate::ResponsesReplayState::reset(state.context.messages.len());
        state.context.push_user("instruction 2");
        push_read_round(&mut state.context, "first");
        let first_end = state.context.messages.len();
        push_read_round(&mut state.context, "second");
        let mut events = state.shared.bus.subscribe();
        let first = crate::compaction::compact_now(&mut state, CompactionReason::Manual)
            .await
            .unwrap();
        assert_eq!(first.compacted_range, (2, first_end));
        assert_eq!(
            state.context.visible_messages()[3..],
            state.context.messages[first_end..]
        );
        let first_checkpoint = state.context.latest_checkpoint().unwrap().clone();
        assert!(!first_checkpoint.protects_history);

        let second_end = if closed {
            state.context.push_assistant(Message {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::Text {
                    text: "final answer ".repeat(500),
                }],
            });
            state.shared.compaction.keep_recent_tokens = 64;
            let end = state.context.messages.len();
            if with_follow_up {
                state.context.push_user("instruction 3");
            }
            end
        } else {
            let end = state.context.messages.len();
            push_read_round(&mut state.context, "third");
            end
        };
        state.compaction.turn_counter += 10;
        state.compaction.compacted_this_boundary = false;
        let attempts = state.compaction.compaction_count;
        let second = crate::compaction::compact_now(&mut state, CompactionReason::Manual).await;
        let committed: Vec<_> = events
            .drain_pending_snapshot()
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::Compaction(event @ CompactionEvent::Compacted { .. }) => Some(event),
                _ => None,
            })
            .collect();
        let captured = capture.0.lock().unwrap();
        if closed && !with_follow_up {
            assert_eq!(
                second,
                Err(crate::compaction::CompactionError::NothingToCompact)
            );
            assert_eq!(state.context.latest_checkpoint(), Some(&first_checkpoint));
            assert_eq!(captured.len(), 1, "no second summarization request");
            assert_eq!(committed.len(), 1);
            assert_eq!(state.compaction.compaction_count, attempts);
        } else {
            let second = second.unwrap();
            assert_eq!(second.compacted_range, (2, second_end));
            assert!(second.compacted_range.1 > first.compacted_range.1);
            assert_ne!(first.checkpoint_id, second.checkpoint_id);
            let visible = state.context.visible_messages();
            let checkpoint = state.context.latest_checkpoint().unwrap();
            assert_eq!(visible[2], checkpoint.summary);
            assert_eq!(visible[3..], state.context.messages[second_end..]);
            assert_eq!(checkpoint.id, second.checkpoint_id);
            assert_eq!(committed.len(), 2);
            assert!(matches!(&committed[1],
                CompactionEvent::Compacted {
                    checkpoint_id, compacted_range_start: 2, compacted_range_end, ..
                } if checkpoint_id == &checkpoint.id && *compacted_range_end == second_end
            ));
            let expected = state
                .context
                .compaction_view()
                .into_iter()
                .filter_map(|(index, message)| {
                    (index >= 2 && index < second_end).then_some(message)
                })
                .collect::<Vec<_>>();
            assert_eq!(
                captured[1], expected,
                "the requested slice matches the raw replacement"
            );
        }
        runtime.cancel(run).unwrap();
    }
}

#[tokio::test]
async fn model_switch_fit_carries_the_old_raw_start_when_reasoning_is_no_longer_projected() {
    use crate::context::responses_replay_tests::{opaque, scope};

    let (_dir, _storage, runtime, mut state) = stored_fixture().await;
    let run = state.caller_run_id();
    let model = Arc::new(ReplayCompactor::default());
    state.shared.model = model.clone();
    state.shared.compaction.threshold = 0.0;
    state.context.messages.clear();
    state.context.push_system("system");
    state.context.push_user("goal");
    let source = scope("A");
    state
        .context
        .responses_replay
        .prepare(Some(source.clone()), 2);
    state
        .context
        .push_assistant(opaque("previously-replayed", source));
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::Text { text: "ack".into() }],
    });
    state.context.push_user("instruction 2");
    let first = crate::compaction::compact_now(&mut state, CompactionReason::Manual)
        .await
        .unwrap();
    assert_eq!(first.compacted_range, (2, 4));
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::Text {
            text: "answer".into(),
        }],
    });
    state.context.push_user("instruction 3");

    crate::compaction::prepare_model_switch(&mut state, "codex/B", false, None)
        .await
        .unwrap();

    let checkpoint = state.context.latest_checkpoint().unwrap();
    assert_eq!(checkpoint.range, (2, 6));
    assert_ne!(checkpoint.id, first.checkpoint_id);
    let captured = model.0.lock().unwrap();
    assert_eq!(captured[0], state.context.messages[2..4]);
    assert_eq!(captured[1], state.context.messages[3..6]);
    runtime.cancel(run).unwrap();
}

#[tokio::test]
async fn runtime_model_summary_and_structural_fallback_use_the_selected_boundary() {
    let mut requests = Vec::new();
    for in_progress in [false, true] {
        let (_dir, _storage, runtime, mut state) = stored_fixture().await;
        let run = state.caller_run_id();
        let capture = Arc::new(FailedProtectedSummaryModel::default());
        state.shared.model = capture.clone();
        state.shared.compaction.summarizer = crate::compaction::policy::SummarizerKindSel::Model;
        state.shared.compaction.max_summary_bytes = 4096;
        state.context.messages.clear();
        state.context.push_system("system");
        state.context.push_user("goal\nline two");
        push_read_round(&mut state.context, "completed");
        if in_progress {
            push_read_round(&mut state.context, "retained");
        } else {
            state.context.push_user("next instruction");
        }
        let outcome = crate::compaction::compact_now(&mut state, CompactionReason::Manual)
            .await
            .unwrap();
        assert_eq!(outcome.compacted_range, (2, 4));
        let request = capture.0.lock().unwrap().pop().unwrap();
        assert_eq!(request[1..3], state.context.messages[2..4]);
        assert!(outcome.summary.contains("goal\nline two"));
        if in_progress {
            assert!(outcome.summary.contains("still in progress"));
            assert!(outcome.summary.contains("evidence for completed"));
            assert!(!outcome.summary.contains("evidence for retained"));
        } else {
            assert!(!outcome.summary.contains("still in progress"));
        }
        requests.push(request);
        runtime.cancel(run).unwrap();
    }
    let ContentBlock::Text { text } = &mut requests[0].last_mut().unwrap().content[0] else {
        panic!("last summary message must be text");
    };
    let insertion = text.find("\n\nOriginal session goal").unwrap();
    text.insert_str(insertion, "\nThis turn is still in progress: distinguish the current request and constraints, completed work and its results, and unresolved items; do not infer the results of later tool rounds or a final answer.");
    assert_eq!(
        serde_json::to_vec(&requests[0]).unwrap(),
        serde_json::to_vec(&requests[1]).unwrap()
    );
}

#[tokio::test]
async fn live_tool_round_cuts_are_not_enabled_for_idle_or_model_switch_fit() {
    use crate::compaction::{BoundaryMode, CompactionError, compact_candidate, compact_now};

    for reason in [
        CompactionReason::Automatic,
        CompactionReason::Manual,
        CompactionReason::Agent,
    ] {
        let (_dir, _storage, runtime, mut state) = stored_fixture().await;
        let run = state.caller_run_id();
        let capture = Arc::new(ReplayCompactor::default());
        state.shared.model = capture.clone();
        state.shared.compaction.threshold = 0.0;
        state.context.messages.clear();
        state.context.push_system("system");
        state.context.push_user("goal");
        push_read_round(&mut state.context, "completed");
        push_read_round(&mut state.context, "retained");
        if reason == CompactionReason::Agent {
            state.context.push_assistant(Message {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "pending-compaction-tool".into(),
                    name: "compact".into(),
                    input: json!({}),
                }],
            });
        }

        assert!(!crate::compaction::idle::has_safe_cut(&state.context, 1));
        let mut candidate = state.context.clone();
        let mut events = Vec::new();
        let mut operation =
            crate::compaction::progress::Operation::new(state.shared.bus.clone(), run.to_string());
        assert_eq!(
            compact_candidate(
                &mut state,
                &mut candidate,
                CompactionReason::Idle {
                    threshold_percent: 10,
                    delay_minutes: 1
                },
                BoundaryMode::UserOnly,
                None,
                None,
                &mut events,
                &mut operation,
            )
            .await,
            Err(CompactionError::NothingToCompact)
        );
        assert!(events.is_empty());
        assert_eq!(candidate, state.context);
        let raw_len = state.context.messages.len();
        crate::compaction::prepare_model_switch(&mut state, "codex/B", false, None)
            .await
            .unwrap();
        assert!(state.context.checkpoints().is_empty());
        assert!(capture.0.lock().unwrap().is_empty());
        // Remove the model-switch notice but retain the committed snapshot revision.
        state.context.messages.truncate(raw_len);
        let outcome = compact_now(&mut state, reason).await.unwrap();
        let end = outcome.compacted_range.1;
        assert_eq!(
            end,
            if reason == CompactionReason::Agent {
                6
            } else {
                4
            }
        );
        assert_eq!(
            state.context.visible_messages()[3..],
            state.context.messages[end..]
        );
        assert_eq!(capture.0.lock().unwrap().len(), 1);
        runtime.cancel(run).unwrap();
    }
}

async fn protected_long_tail_fixture() -> (
    tempfile::TempDir,
    storage::Storage,
    crate::AgentRuntime,
    LoopState,
    Arc<FailedProtectedSummaryModel>,
    String,
) {
    let (dir, storage, runtime, mut state) = stored_fixture().await;
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "old-hidden".into(),
            name: "edit".into(),
            input: json!({"evidence":"OLD-HIDDEN-BATCH-997"}),
        }],
    });
    state
        .context
        .push_tool_result("old-hidden", tools::ToolResult::success("hidden result"));
    let protected =
        "保護済み固有事実: D3-PRESERVED-FACT-991\noriginal decision must survive".to_string();
    state.context.apply_checkpoint(crate::CompactionCheckpoint {
        id: "trusted-text-source".into(),
        range: (1, state.context.messages.len()),
        protects_history: true,
        sdk_projection: None,
        summary: Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: protected.clone(),
            }],
        },
    });
    // At least three newer text messages push the protected User summary out of
    // Structural's recent-two heuristic. Only checkpoint provenance can retain it.
    for index in 0..4 {
        state.context.push_assistant(Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::Text {
                text: format!("tail {index}: {}", "fresh unrelated evidence ".repeat(100)),
            }],
        });
    }
    state.context.apply_checkpoint(crate::CompactionCheckpoint {
        id: "native-after-text".into(),
        range: (1, state.context.messages.len()),
        protects_history: true,
        sdk_projection: None,
        summary: Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Compaction {
                origin: None,
                encrypted_content: "opaque-native".into(),
            }],
        },
    });
    state.context.push_user("latest input remains verbatim");
    state.context.responses_replay.prepare(
        Some(crate::context::responses_replay_tests::scope("A")),
        state.context.messages.len(),
    );
    let model = Arc::new(FailedProtectedSummaryModel::default());
    state.shared.model = model.clone();
    state.shared.compaction.summarizer = crate::compaction::policy::SummarizerKindSel::Model;
    state.shared.compaction.max_summary_bytes = 1024;
    crate::restore::persist_prepared_context(&state, &state.context).unwrap();
    (dir, storage, runtime, state, model, protected)
}

#[tokio::test]
async fn b3_structural_fallback_preserves_trusted_protected_body_beyond_recent_tail() {
    for model_switch in [true, false] {
        for extra_budget in [0, 1, 1024] {
            assert_protected_structural_recovery(model_switch, extra_budget).await;
        }
    }
}

async fn assert_protected_structural_recovery(model_switch: bool, extra_budget: u64) {
    let (_dir, _storage, runtime, mut state, model, protected) =
        protected_long_tail_fixture().await;
    let run = state.caller_run_id();
    let original = state.context.messages.clone();
    state.shared.compaction.max_summary_bytes = protected.len() as u64 + extra_budget;
    if model_switch {
        crate::compaction::prepare_model_switch(&mut state, "target/B", true, None)
            .await
            .unwrap();
    } else {
        crate::compaction::compact_now(&mut state, CompactionReason::Manual)
            .await
            .unwrap();
    }
    assert_eq!(
        model.0.lock().unwrap().len(),
        1,
        "the model summary was attempted before fallback"
    );
    let summary = state
        .context
        .latest_checkpoint()
        .unwrap()
        .summary
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text),
            _ => None,
        })
        .unwrap();
    assert!(
        summary.contains(&protected),
        "trusted protected body must survive byte-for-byte, including UTF-8 and newlines: {summary}"
    );
    assert!(!summary.contains("OLD-HIDDEN-BATCH-997"));
    assert_eq!(state.context.messages, original);
    runtime.cancel(run).unwrap();
}

#[tokio::test]
async fn b3_protected_summary_limit_failure_rolls_back_scope_checkpoint_and_usage() {
    for (model_switch, byte_limit) in [
        (true, Some(32)),
        (false, Some(32)),
        (true, None),
        (false, None),
    ] {
        let (_dir, _storage, runtime, mut state, model, _) = protected_long_tail_fixture().await;
        let run = state.caller_run_id();
        if let Some(limit) = byte_limit {
            state.shared.compaction.max_summary_bytes = limit;
        } else {
            let selected = if model_switch { "target/B" } else { "old/A" };
            state
                .shared
                .compaction
                .model_overrides
                .insert(selected.into(), 16);
        }
        state.last_usage = Some(providers::Usage {
            input_tokens: 987,
            output_tokens: 12,
            ..Default::default()
        });
        state.compaction.last_usage_estimated_tokens = Some(321);
        let original = state.context.clone();
        let compaction = state.compaction.clone();
        let record = runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(run)
            .unwrap()
            .unwrap();
        let mut events = state.shared.bus.subscribe();
        let error = if model_switch {
            crate::compaction::prepare_model_switch(&mut state, "target/B", true, None).await
        } else {
            crate::compaction::compact_now(&mut state, CompactionReason::Manual)
                .await
                .map(|_| ())
        }
        .expect_err("protected content that cannot fit must stop preparation");
        assert!(matches!(
            error,
            crate::compaction::CompactionError::PrepareFailed(_)
        ));
        let expected = if byte_limit.is_some() {
            "protected summary body"
        } else {
            "target context window"
        };
        assert!(error.to_string().contains(expected), "{error}");
        assert!(!model.0.lock().unwrap().is_empty());
        assert_eq!(state.context, original);
        assert_eq!(state.compaction, compaction);
        assert_eq!(state.last_usage.unwrap().input_tokens, 987);
        assert_eq!(
            runtime
                .shared
                .run_store
                .get()
                .unwrap()
                .restore_record(run)
                .unwrap()
                .unwrap(),
            record
        );
        assert!(
            !events.drain_pending_snapshot().iter().any(|event| matches!(
                event.kind,
                event_bus::EventKind::Compaction(event_bus::CompactionEvent::Compacted { .. })
            ))
        );
        runtime.cancel(run).unwrap();
    }
}

#[derive(Default)]
struct ToolInputSecretCompactionSpy {
    native: std::sync::atomic::AtomicUsize,
    summary: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl AgentModel for ToolInputSecretCompactionSpy {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "local/mock".into()
    }
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        self.summary
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Err(crate::RuntimeError::Model {
            reason: "compaction model spy".into(),
        })
    }

    async fn compact_context(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<Option<providers::CompactionResult>, crate::RuntimeError> {
        self.native
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(None)
    }
}

#[tokio::test]
async fn tool_input_secret_compaction_stops_before_native_or_summary_without_replacing_history() {
    let (_dir, _storage, _runtime, mut state) = stored_fixture().await;
    let model = Arc::new(ToolInputSecretCompactionSpy::default());
    state.shared.model = model.clone();
    state.shared.compaction.summarizer = crate::compaction::policy::SummarizerKindSel::Model;
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "legacy-call".into(),
            name: "read".into(),
            input: json!({"path": crate::tool_input_secret::test_pem()}),
        }],
    });
    state
        .context
        .push_tool_result("legacy-call", tools::ToolResult::success("legacy result"));
    state
        .context
        .push_user("new user turn beyond the legacy tool batch");
    let unchanged = state.context.clone();
    let error = crate::compaction::compact_now(&mut state, CompactionReason::Manual).await;
    assert!(error.is_err_and(|error| error.is_tool_input_secret()));
    assert_eq!(model.native.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(model.summary.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert!(
        state.context == unchanged,
        "compaction must not rewrite history"
    );
    assert_eq!(state.run_state.phase(), AgentRunPhase::Error);
    assert!(
        matches!(&state.pending_terminal, Some((_, LifecycleEvent::AgentRunStateChanged { reason: Some(reason), .. }))
        if reason.contains("Compaction messages[") && reason.contains(r#"input["path"]"#)
            && reason.contains("reference an existing fixture") && !reason.contains("dummy-test-body"))
    );
}

// Given: a run that commits a compaction, has a second commit rejected by the store, and then
// moves to a role-chain member
// When: the next SDK request's boundary is asked for after each step
// Then: the commit declares exactly its checkpoint; the rejected commit changes nothing; the
// move adds its member; the facts stay one boundary until an attempt uses it, and a model
// switch that is not a member transition adds none
#[tokio::test]
async fn committed_compaction_and_member_moves_declare_boundary_facts_and_a_failed_commit_none() {
    use providers::sdk_boundary::BoundaryFact;
    let (dir, _storage, runtime, mut state) = stored_fixture().await;
    let run = state.caller_run_id();
    let run_id = run.to_string();
    assert!(state.sdk_boundary.handle(&run_id).is_none());

    let compacted = crate::compaction::compact_now(&mut state, CompactionReason::Manual)
        .await
        .unwrap();
    let compaction = BoundaryFact::Compaction {
        checkpoint: compacted.checkpoint_id.clone(),
    };
    let first = state.sdk_boundary.handle(&run_id).unwrap();
    assert_eq!(first.facts(), std::slice::from_ref(&compaction));

    state.context.push_user("more work");
    state.compaction.turn_counter += 2;
    state.compaction.compacted_this_boundary = false;
    let connection = rusqlite::Connection::open(dir.path().join("continuity.db")).unwrap();
    connection.execute_batch(
        "CREATE TRIGGER reject_checkpoint BEFORE UPDATE ON run_contexts BEGIN SELECT RAISE(ABORT, 'checkpoint write rejected'); END;",
    ).unwrap();
    assert!(matches!(
        crate::compaction::compact_now(&mut state, CompactionReason::Manual).await,
        Err(crate::compaction::CompactionError::PrepareFailed(_))
    ));
    assert_eq!(
        state.sdk_boundary.handle(&run_id).unwrap().facts(),
        std::slice::from_ref(&compaction),
        "a rejected commit declares nothing"
    );
    connection
        .execute_batch("DROP TRIGGER reject_checkpoint;")
        .unwrap();

    crate::compaction::prepare_model_switch(&mut state, "codex/B", false, None)
        .await
        .unwrap();
    assert_eq!(
        state.sdk_boundary.handle(&run_id).unwrap().facts(),
        std::slice::from_ref(&compaction),
        "a switch that is no member transition is no boundary fact"
    );
    let member = routing::member_key("codex", "B", Default::default());
    crate::compaction::prepare_model_switch(&mut state, "codex/B", false, Some(member.clone()))
        .await
        .unwrap();
    let second = state.sdk_boundary.handle(&run_id).unwrap();
    assert_eq!(second.id(), first.id());
    assert_eq!(
        second.facts(),
        [
            compaction,
            BoundaryFact::Member {
                to: crate::cache_boot::member_identity(&member)
            }
        ]
    );

    second
        .offer(&run_id, &crate::cache_boot::member_identity(&member), true)
        .unwrap();
    assert!(state.sdk_boundary.handle(&run_id).is_none());
    runtime.cancel(run).unwrap();
}
