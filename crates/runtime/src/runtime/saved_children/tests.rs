use super::*;
use crate::escalation_review::support::{ScriptedModel, text_response};
use crate::output_attachments::{self, Source};
use event_bus::{AgentMessageKind, EventBus};
use providers::FinishReason;
use serde_json::{Value, json};
use storage::{Database, Storage, StorageConfig};

struct Fixture {
    _dir: tempfile::TempDir,
    db: Database,
    config: StorageConfig,
    store: Storage,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("observed.db"),
            ..Default::default()
        };
        let store = Storage::open(config.clone()).unwrap();
        let db = Database::open_read_only(&config.db_path).unwrap();
        Self {
            _dir: dir,
            db,
            config,
            store,
        }
    }

    fn runtime(&self, responses: &[&str]) -> AgentRuntime {
        self.runtime_with(Arc::new(ScriptedModel::new(
            responses
                .iter()
                .map(|body| Ok(text_response(body, FinishReason::Stop))),
        )))
    }

    fn runtime_with(&self, model: Arc<dyn crate::AgentModel>) -> AgentRuntime {
        let bus = Arc::new(EventBus::new(128));
        AgentRuntime::new(bus.clone(), Arc::new(tools::ToolExecutor::new(bus)), model)
            .with_run_store(crate::RunStore::open(&self.config, self.store.handle()).unwrap())
    }

    fn rewrite(
        &self,
        run: RunId,
        rewrite: impl FnOnce(&mut storage::RunContextRecord, &mut Value),
    ) {
        let mut record = self.db.run_context(&run.to_string()).unwrap().unwrap();
        let mut descriptor = serde_json::from_str(&record.config_json).unwrap();
        rewrite(&mut record, &mut descriptor);
        record.config_json = descriptor.to_string();
        self.store.handle().upsert_run_context(&record).unwrap();
    }
}

async fn root(runtime: &AgentRuntime, thread: &str) -> RunId {
    let run = runtime
        .delegate_chat(
            thread,
            Role::Orchestrator,
            "root".into(),
            RunConfig::default(),
        )
        .unwrap();
    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Done);
    run
}

async fn child(runtime: &AgentRuntime, parent: RunId, role: Role, config: RunConfig) -> RunId {
    let run = runtime
        .delegate_background_as_child(parent, role, "child", config)
        .unwrap();
    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Done);
    run
}

fn observe(runtime: &AgentRuntime, parent: RunId, source: RunId) -> Value {
    serde_json::to_value(runtime.run_output(parent, source).unwrap()).unwrap()
}

fn review_error(runtime: &AgentRuntime, parent: RunId, source: RunId) -> String {
    runtime
        .final_review_basis(parent, source, &RunConfig::default())
        .unwrap_err()
}

fn attach(
    runtime: &AgentRuntime,
    parent: RunId,
    source: RunId,
    old_ref: &Value,
) -> Result<String, String> {
    output_attachments::expand(
        runtime,
        parent,
        "review".into(),
        &[Source {
            run: source,
            output_ref: old_ref.as_str().unwrap().to_owned(),
        }],
    )
}

#[tokio::test]
async fn saved_observation_requires_review_evidence_but_does_not_grant_attachment_authority() {
    let f = Fixture::new();
    let old = f.runtime(&[
        "root",
        "no-bit",
        "false-bit",
        "internal",
        "conversation",
        "planner",
        "   ",
        "old text",
        "revoked",
        "unrelated root",
        "unrelated child",
        "grandchild",
    ]);
    let parent = root(&old, "review-evidence").await;
    let mut unqualified = Vec::new();
    for (role, config) in [
        (Role::Worker, RunConfig::default()),
        (Role::Worker, RunConfig::default()),
        (
            Role::Worker,
            RunConfig {
                purpose: crate::RunPurpose::LessonExtract {
                    source_run_id: parent,
                },
                ..RunConfig::default()
            },
        ),
        (
            Role::Worker,
            RunConfig {
                conversation: true,
                ..RunConfig::default()
            },
        ),
        (Role::Planner, RunConfig::default()),
    ] {
        let child = child(&old, parent, role, config).await;
        unqualified.push((child, observe(&old, parent, child)));
    }
    let blank = child(&old, parent, Role::Worker, RunConfig::default()).await;
    let changed = child(&old, parent, Role::Worker, RunConfig::default()).await;
    let old_ref = observe(&old, parent, changed)["output_ref"].clone();
    let revoked = child(&old, parent, Role::Worker, RunConfig::default()).await;
    let revoked_ref = observe(&old, parent, revoked)["output_ref"].clone();
    let stranger = root(&old, "unrelated").await;
    let unrelated = child(&old, stranger, Role::Worker, RunConfig::default()).await;
    let grandchild = child(&old, unqualified[0].0, Role::Worker, RunConfig::default()).await;
    drop(old);
    f.rewrite(unqualified[0].0, |_, d| {
        d.as_object_mut().unwrap().remove("implementation_worker");
    });
    f.rewrite(unqualified[1].0, |_, d| {
        d["implementation_worker"] = json!(false)
    });
    f.rewrite(changed, |record, _| {
        record.messages_json = record.messages_json.replace("old text", "[redacted]")
    });
    let mut row = f.db.resume_intent(&revoked.to_string()).unwrap().unwrap();
    let mut intent = ResumeIntent::decode(row.clone()).unwrap();
    intent.revoke_replay();
    intent.active = false;
    intent.resume_requested = false;
    intent.stop_reason = None;
    row.payload = serde_json::to_string(&intent).unwrap();
    f.store
        .handle()
        .save_resume_intent(row.clone(), Some(row.incarnation.clone()))
        .unwrap();
    let revision = f.db.resume_intent_revision(&row.run_id).unwrap();

    let fresh = f.runtime(&["restored"]);
    fresh
        .continue_goal(parent, "inspect".into(), RunConfig::default())
        .unwrap();
    for (id, old) in unqualified {
        assert!(review_error(&fresh, parent, id).starts_with("review_source_not_worker:"));
        assert_eq!(observe(&fresh, parent, id)["output"], old["output"]);
        assert!(
            attach(&fresh, parent, id, &old["output_ref"])
                .unwrap()
                .contains(old["output"].as_str().unwrap())
        );
    }
    assert!(review_error(&fresh, parent, blank).starts_with("review_source_output_missing:"));
    let attachment_error = |id, r: &Value| {
        serde_json::from_str::<Value>(&attach(&fresh, parent, id, r).unwrap_err()).unwrap()["code"]
            .clone()
    };
    assert_eq!(
        attachment_error(changed, &old_ref),
        "attachment_output_changed"
    );
    assert_eq!(
        attachment_error(changed, &json!(format!("out-v1-sha256:{}", "0".repeat(64)))),
        "attachment_output_changed"
    );
    for id in [parent, unrelated, grandchild, RunId::new(999)] {
        assert_eq!(attachment_error(id, &old_ref), "attachment_source_denied");
        assert!(fresh.run_output(parent, id).is_err());
        assert!(review_error(&fresh, parent, id).starts_with("review_source_denied:"));
    }
    let denied = observe(&fresh, parent, revoked);
    assert_eq!(denied["status"], "failed");
    assert_eq!(denied["reason"], REPLAY_SECRET_REASON);
    assert_eq!(denied["continuable"], false);
    assert!(denied["output"].is_null() && denied.get("output_ref").is_none());
    assert_eq!(
        attachment_error(revoked, &revoked_ref),
        "attachment_source_unsuccessful"
    );
    assert!(review_error(&fresh, parent, revoked).starts_with("review_source_not_worker:"));
    assert_eq!(f.db.resume_intent(&row.run_id).unwrap(), Some(row.clone()));
    assert_eq!(f.db.resume_intent_revision(&row.run_id).unwrap(), revision);
}

#[tokio::test]
async fn explicit_waits_observe_terminals_without_acks_and_never_wait_on_saved_checkpoints() {
    let f = Fixture::new();
    let old = f.runtime(&[
        "root",
        "done",
        "old consumed",
        "partial",
        "stopped",
        "cancelled",
    ]);
    let parent = root(&old, "wait-observations").await;
    let mut children = Vec::new();
    for _ in 0..5 {
        children.push(child(&old, parent, Role::Worker, RunConfig::default()).await);
    }
    let [done, consumed, checkpoint, failed, cancelled]: [RunId; 5] = children.try_into().unwrap();
    let consumed_ref = observe(&old, parent, consumed)["output_ref"].clone();
    drop(old);
    f.rewrite(consumed, |record, descriptor| {
        record.restorable = false;
        descriptor["restorable"] = json!(false);
        descriptor["non_restorable_reason"] = json!(CONSUMED);
    });
    f.rewrite(checkpoint, |record, descriptor| {
        record.terminal_phase = "Checkpoint".into();
        record.restorable = false;
        descriptor["restorable"] = json!(false);
        descriptor["non_restorable_reason"] = json!("checkpoint has no renewal authority");
    });
    for run in [failed, cancelled] {
        f.rewrite(run, |record, _| record.terminal_phase = "Error".into());
    }
    let mut cancelled_row = f.db.resume_intent(&cancelled.to_string()).unwrap().unwrap();
    let mut intent = ResumeIntent::decode(cancelled_row.clone()).unwrap();
    intent.stop_reason = Some(StopReason::Cancelled);
    cancelled_row.payload = serde_json::to_string(&intent).unwrap();
    f.store
        .handle()
        .save_resume_intent(
            cancelled_row.clone(),
            Some(cancelled_row.incarnation.clone()),
        )
        .unwrap();
    let fresh = f.runtime(&["continued"]);
    fresh.resume_chat(parent, RunConfig::default()).unwrap();
    assert!(fresh.wait_runs(parent, &[]).unwrap().is_empty());
    let explicit = fresh.wait_runs(parent, &[done]).unwrap();
    assert_eq!(explicit.len(), 1);
    assert!(explicit[0].terminal() && explicit[0].notice.is_none());
    assert!(
        fresh
            .run_output(parent, done)
            .unwrap()
            .completion_notice
            .is_none()
    );
    for id in [consumed, checkpoint] {
        let output = observe(&fresh, parent, id);
        assert_eq!(output["status"], "saved_not_restored");
        assert_eq!(output["continuable"], false);
        assert!(output["phase"].is_null() && output.get("output_ref").is_none());
        assert!(review_error(&fresh, parent, id).starts_with("review_source_not_ready:"));
        let error: Value =
            serde_json::from_str(&fresh.wait_runs(parent, &[done, id]).err().unwrap()).unwrap();
        assert_eq!(error["code"], "wait_saved_not_restored");
        let error: Value = serde_json::from_str(
            &fresh
                .wait_runs(parent, &[id, RunId::new(999)])
                .err()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(error["code"], "wait_denied");
    }
    assert_eq!(
        observe(&fresh, parent, consumed)["continuation_blocked"],
        CONSUMED
    );
    assert!(
        attach(&fresh, parent, consumed, &consumed_ref)
            .unwrap_err()
            .contains("attachment_source_not_ready")
    );
    assert!(
        fresh
            .send_agent_message(
                parent,
                consumed,
                AgentMessageKind::Send,
                "not allowed",
                None
            )
            .is_err()
    );
    assert_eq!(observe(&fresh, parent, failed)["status"], "failed");
    assert_eq!(observe(&fresh, parent, cancelled)["status"], "cancelled");
    assert!(review_error(&fresh, parent, failed).starts_with("review_source_unsuccessful:"));
    fresh
        .set_tombstone_guard(crate::thread_retention::TombstoneGuard::new(
            storage::thread_retention::TombstoneSet {
                runs: [failed.to_string()].into(),
                ..Default::default()
            },
        ))
        .unwrap();
    assert!(fresh.run_output(parent, failed).is_err());
    assert!(fresh.wait_runs(parent, &[failed]).is_err());
    assert!(
        attach(&fresh, parent, failed, &consumed_ref)
            .unwrap_err()
            .contains("attachment_source_denied")
    );
    let before = observe(&fresh, parent, done);
    fresh.reserve_admission(done, Some(parent));
    assert_eq!(observe(&fresh, parent, done)["status"], "still_running");
    assert!(
        attach(&fresh, parent, done, &before["output_ref"])
            .unwrap_err()
            .contains("attachment_source_not_ready")
    );
    fresh.fail_admission(
        done,
        Some(parent),
        &RunConfig::default(),
        RuntimeError::Model {
            reason: "provider refused".into(),
        },
    );
    let refused = observe(&fresh, parent, done);
    assert_eq!(refused["status"], "failed");
    assert!(refused["output"].is_null() && refused.get("output_ref").is_none());
}

#[tokio::test]
async fn partial_child_snapshot_damage_does_not_hide_healthy_siblings() {
    let f = Fixture::new();
    let old = f.runtime(&["root", "valid sibling", "broken format", "wrong identity"]);
    let parent = root(&old, "partial").await;
    let healthy = child(&old, parent, Role::Worker, RunConfig::default()).await;
    let format = child(&old, parent, Role::Worker, RunConfig::default()).await;
    let identity = child(&old, parent, Role::Worker, RunConfig::default()).await;
    drop(old);
    rusqlite::Connection::open(&f.config.db_path)
        .unwrap()
        .execute(
            "UPDATE run_contexts SET body_format=0 WHERE run_id=?1",
            [format.to_string()],
        )
        .unwrap();
    f.rewrite(identity, |_, d| d["role"] = json!(Role::Planner.name()));
    let fresh = f.runtime(&["restored"]);
    fresh.resume_chat(parent, RunConfig::default()).unwrap();
    assert_eq!(observe(&fresh, parent, healthy)["output"], "valid sibling");
    assert!(fresh.run_output(parent, format).is_err());
    assert!(fresh.run_output(parent, identity).is_err());
}

#[test]
fn extraction_never_normalizes_or_searches_an_earlier_assistant() {
    use providers::{ContentBlock, Message, Role};
    let first = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: "earlier".into(),
        }],
    };
    let empty = Message {
        role: Role::Assistant,
        content: Vec::new(),
    };
    let final_answer = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "  日\r\n".into(),
            },
            ContentBlock::Text {
                text: "🙂  ".into(),
            },
        ],
    };
    let user = Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: "user".into(),
        }],
    };
    assert_eq!(
        crate::agent_loop::final_assistant_text(&[first.clone(), empty]),
        None
    );
    assert_eq!(
        crate::agent_loop::final_assistant_text(&[first, final_answer, user]).as_deref(),
        Some("  日\r\n\n🙂  ")
    );
}

#[tokio::test]
async fn send_registers_one_more_generation_of_observations_and_replaces_the_old_ref() {
    let f = Fixture::new();
    let old = f.runtime(&["root", "old work", "grandchild output"]);
    let parent = root(&old, "three-levels").await;
    let worker = child(&old, parent, Role::Worker, RunConfig::default()).await;
    let grandchild = child(&old, worker, Role::Worker, RunConfig::default()).await;
    let old_worker_ref = observe(&old, parent, worker)["output_ref"].clone();
    let boundary = f.db.run_context(&parent.to_string()).unwrap().unwrap();
    let boundary = serde_json::from_str::<Vec<providers::Message>>(&boundary.messages_json)
        .unwrap()
        .iter()
        .filter(|message| message.role != providers::Role::System)
        .count() as u64;
    drop(old);

    let next = Arc::new(ScriptedModel::new([
        Ok(text_response("forked", FinishReason::Stop)),
        Ok(text_response(
            "parent acknowledged completion",
            FinishReason::Stop,
        )),
    ]));
    let release_worker = Arc::new(tokio::sync::Notify::new());
    next.gate_key("child", release_worker.clone()).await;
    next.add_keyed("child", [Ok(text_response("new work", FinishReason::Stop))])
        .await;
    let fresh = f.runtime_with(next.clone());
    let fork = fresh
        .delegate_chat_seeded(
            "different",
            Role::Orchestrator,
            "run fork".into(),
            RunConfig::default(),
            Some(crate::ChatForkSeed {
                source_run_id: parent.to_string(),
                context_len: boundary,
            }),
        )
        .unwrap();
    assert_ne!(fork, parent);
    assert_eq!(fresh.wait(fork).await.unwrap(), AgentRunPhase::Done);
    assert!(fresh.run_output(fork, worker).is_err());
    assert!(
        attach(&fresh, fork, worker, &old_worker_ref)
            .unwrap_err()
            .contains("attachment_source_denied")
    );
    fresh.resume_chat(parent, RunConfig::default()).unwrap();
    assert_eq!(
        observe(&fresh, parent, worker)["output_ref"],
        old_worker_ref
    );
    assert!(fresh.run_output(parent, grandchild).is_err());
    assert!(fresh.run_output(worker, grandchild).is_err());
    assert!(
        fresh
            .send_agent_message(fork, worker, AgentMessageKind::Send, "unauthorized", None)
            .is_err()
    );
    assert!(fresh.run_output(worker, grandchild).is_err());

    fresh
        .send_agent_message(parent, worker, AgentMessageKind::Send, "continue", None)
        .unwrap();
    assert_eq!(observe(&fresh, parent, worker)["status"], "still_running");
    assert!(observe(&fresh, parent, worker).get("output_ref").is_none());
    assert!(
        attach(&fresh, parent, worker, &old_worker_ref)
            .unwrap_err()
            .contains("attachment_source_not_ready")
    );
    // At the first provider request, exercise the same relationship-checked
    // runtime projection. Worker tool permissions do not include run_output.
    let first = next.wait_for_request(1).await;
    assert!(
        first
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(block,
        providers::ContentBlock::Text { text } if text == "child"))
    );
    assert_eq!(
        observe(&fresh, worker, grandchild)["output"],
        "grandchild output"
    );
    assert!(fresh.run_output(parent, grandchild).is_err());
    release_worker.notify_one();
    assert_eq!(fresh.wait(worker).await.unwrap(), AgentRunPhase::Done);
    assert!(
        attach(&fresh, parent, worker, &old_worker_ref)
            .unwrap_err()
            .contains("attachment_output_changed")
    );
}

#[tokio::test]
async fn a_failed_child_header_query_leaves_the_parent_snapshot_unconsumed() {
    let f = Fixture::new();
    let old = f.runtime(&["root", "child"]);
    let parent = root(&old, "refused-query").await;
    let child = child(&old, parent, Role::Worker, RunConfig::default()).await;
    let id = parent.to_string();
    let before = f.db.snapshot_bundle(&id).unwrap().unwrap();
    drop(old);
    let fresh = f.runtime(&["continued"]);
    let store = fresh.shared.run_store.get().unwrap();
    store
        .fail_child_snapshot_query
        .store(true, std::sync::atomic::Ordering::Release);
    assert!(matches!(
        fresh.resume_chat(parent, RunConfig::default()),
        Err(RuntimeError::RunRestoreFailed {
            reason: RunRestoreFailure::CorruptContext(_),
            ..
        })
    ));
    assert!(fresh.inspect_agent(parent).is_err());
    assert!(fresh.inspect_agent(child).is_err());
    let after = f.db.snapshot_bundle(&id).unwrap().unwrap();
    assert_eq!(after.snapshot_revision, before.snapshot_revision);
    assert_eq!(after.header_revision, before.header_revision);
    assert_eq!(after.record.config_json, before.record.config_json);
    store
        .fail_child_snapshot_query
        .store(false, std::sync::atomic::Ordering::Release);
    assert_eq!(
        fresh.resume_chat(parent, RunConfig::default()).unwrap(),
        parent
    );
    assert_eq!(observe(&fresh, parent, child)["output"], "child");
}

#[tokio::test]
async fn a_lost_snapshot_cas_does_not_publish_grandchildren() {
    let f = Fixture::new();
    let old = f.runtime(&["root", "child", "grandchild"]);
    let parent = root(&old, "stale-cas").await;
    let worker = child(&old, parent, Role::Worker, RunConfig::default()).await;
    let grandchild = child(&old, worker, Role::Worker, RunConfig::default()).await;
    let old_ref = observe(&old, parent, worker)["output_ref"].clone();
    drop(old);
    let fresh = f.runtime(&[]);
    fresh.resume_chat(parent, RunConfig::default()).unwrap();
    let writer = f.store.handle();
    let row = f.db.run_context(&worker.to_string()).unwrap().unwrap();
    // Make the read snapshot stale after preparing descendants but before the
    // existing writer transaction can consume it and publish the execution.
    fresh.on_execution(
        HookPoint::RestoreMessagePrepared,
        &fresh.execution_snapshot(parent).unwrap(),
        move || {
            writer.upsert_run_context(&row).unwrap();
        },
    );
    assert!(matches!(
        fresh.send_agent_message(parent, worker, AgentMessageKind::Send, "continue", None),
        Err(RuntimeError::RunRestoreFailed {
            reason: RunRestoreFailure::SnapshotConsumeFailed(_),
            ..
        })
    ));
    assert!(fresh.inspect_agent(worker).is_err());
    assert!(
        lock_runs(&fresh.shared.runs)
            .saved_child(&fresh, worker, grandchild)
            .is_none()
    );
    assert_eq!(observe(&fresh, parent, worker)["output_ref"], old_ref);
}

// Given: finished SDK children that were cancelled: one saved as an Error end, one that had
//        finished Done before it was cancelled, seen both after a restart that restored only
//        the parent and while still registered
// When: the parent's current execution sends to each
// Then: each is refused as cancelled (or as stopped by the operator) before the stop of its old
//       session is looked at; nothing is registered or sent for it
#[tokio::test]
async fn a_cancelled_sdk_child_is_not_continued_by_its_parent() {
    use crate::runtime::restore_delivery::tests::{SdkRoutedModel, sdk_answered_pins};
    let f = Fixture::new();
    let chat = || RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let model = Arc::new(SdkRoutedModel::default());
    let old = f.runtime_with(model.clone());
    let mut events = old.shared.bus.subscribe();
    let parent = old
        .delegate_chat("sdk-cancelled", Role::Orchestrator, "root".into(), chat())
        .unwrap();
    until_waiting(&mut events, parent).await;
    let mut children = Vec::new();
    for _ in 0..3 {
        let run = child(&old, parent, Role::Worker, RunConfig::default()).await;
        f.rewrite(run, |_, descriptor| {
            descriptor["route_pins"] = serde_json::to_value(sdk_answered_pins()).unwrap();
        });
        children.push(run);
    }
    let [saved_error, done_then_cancelled, registered]: [RunId; 3] = children.try_into().unwrap();
    f.rewrite(saved_error, |record, _| {
        record.terminal_phase = "Error".into()
    });
    let mut row =
        f.db.resume_intent(&saved_error.to_string())
            .unwrap()
            .unwrap();
    let mut intent = ResumeIntent::decode(row.clone()).unwrap();
    intent.stop_reason = Some(StopReason::Cancelled);
    row.payload = serde_json::to_string(&intent).unwrap();
    f.store
        .handle()
        .save_resume_intent(row.clone(), Some(row.incarnation.clone()))
        .unwrap();
    old.cancel(done_then_cancelled).unwrap();

    let refused = |runtime: &AgentRuntime, run: RunId| {
        let token = runtime.execution_snapshot(parent).unwrap().publication();
        let requests = model.requests_of(run);
        let result =
            runtime.send_agent_message_as(parent, &token, run, AgentMessageKind::Send, "go", None);
        assert_eq!(model.requests_of(run), requests, "nothing was sent");
        match result {
            Err(RuntimeError::RunRestoreFailed {
                reason:
                    crate::RunRestoreFailure::Cancelled | crate::RunRestoreFailure::StoppedByOperator,
                ..
            }) => {}
            other => panic!("{run} must be refused as cancelled: {other:?}"),
        }
    };
    old.cancel(registered).unwrap();
    old.stop(registered, crate::StopScope::SelfOnly).unwrap();
    refused(&old, registered);

    old.stop(parent, crate::StopScope::SelfOnly).unwrap();
    old.wait(parent).await.unwrap();
    drop(old);
    let fresh = f.runtime_with(model.clone());
    fresh.resume_chat(parent, chat()).unwrap();
    for run in [saved_error, done_then_cancelled] {
        refused(&fresh, run);
        assert!(
            !lock_runs(&fresh.shared.runs).contains_key(&run),
            "{run} is not registered"
        );
    }
}

async fn until_waiting(events: &mut event_bus::EventReceiver, run: RunId) {
    use event_bus::{EventKind, LifecycleEvent};
    loop {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            events.recv().await.unwrap().kind
            && run_id == run.to_string()
            && to == AgentRunPhase::Waiting
        {
            return;
        }
    }
}

#[tokio::test]
async fn a_saved_error_cause_is_shown_only_when_no_control_reason_applies() {
    let f = Fixture::new();
    let old = f.runtime(&["root", "a", "b", "c", "d", "e", "f", "g"]);
    let parent = root(&old, "saved-cause").await;
    let mut children = Vec::new();
    for _ in 0..7 {
        children.push(child(&old, parent, Role::Worker, RunConfig::default()).await);
    }
    let [
        plain,
        full,
        like_consumed,
        like_cancelled,
        consumed,
        cancelled,
        revoked,
    ]: [RunId; 7] = children.try_into().unwrap();
    drop(old);
    let cause = "SQLite error: database or disk is full";
    for (run, text) in [
        (plain, None),
        (full, Some(cause)),
        (like_consumed, Some(CONSUMED)),
        (like_cancelled, Some(event_bus::CANCELLED_REASON)),
        (consumed, Some(cause)),
        (cancelled, Some(cause)),
        (revoked, Some(cause)),
    ] {
        f.rewrite(run, |record, descriptor| {
            record.terminal_phase = "Error".into();
            if let Some(text) = text {
                descriptor["end_cause"] = json!({"class": "storage_full", "text": text});
            }
            if run == consumed {
                record.restorable = false;
                descriptor["restorable"] = json!(false);
                descriptor["non_restorable_reason"] = json!(CONSUMED);
            }
        });
    }
    for run in [cancelled, revoked] {
        let mut row = f.db.resume_intent(&run.to_string()).unwrap().unwrap();
        let mut intent = ResumeIntent::decode(row.clone()).unwrap();
        if run == cancelled {
            intent.stop_reason = Some(StopReason::Cancelled);
        } else {
            intent.revoke_replay();
            intent.active = false;
            intent.resume_requested = false;
            intent.stop_reason = None;
        }
        row.payload = serde_json::to_string(&intent).unwrap();
        f.store
            .handle()
            .save_resume_intent(row.clone(), Some(row.incarnation.clone()))
            .unwrap();
    }

    let fresh = f.runtime(&["restored"]);
    fresh
        .continue_goal(parent, "inspect".into(), RunConfig::default())
        .unwrap();
    let shown = |text: &str| format!("{}{text}", crate::end_cause::SAVED_END_CAUSE_PREFIX);
    let plain = observe(&fresh, parent, plain);
    assert_eq!(plain["status"], "failed");
    assert!(plain["reason"].is_null());
    for (run, text) in [
        (full, cause),
        (like_consumed, CONSUMED),
        (like_cancelled, event_bus::CANCELLED_REASON),
    ] {
        let output = observe(&fresh, parent, run);
        assert_eq!(output["status"], "failed", "{text}");
        assert_eq!(output["reason"], shown(text).as_str());
        for field in ["continuable", "continuation_blocked"] {
            assert_eq!(output.get(field), plain.get(field), "{field} {text}");
        }
    }
    for (run, status, reason) in [
        (consumed, "saved_not_restored", CONSUMED),
        (cancelled, "cancelled", event_bus::CANCELLED_REASON),
        (revoked, "failed", REPLAY_SECRET_REASON),
    ] {
        let output = observe(&fresh, parent, run);
        assert_eq!(output["status"], status, "{reason}");
        assert_eq!(output["reason"], reason);
    }
}
