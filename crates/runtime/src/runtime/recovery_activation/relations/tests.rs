use super::*;
use serde_json::json;

#[tokio::test]
async fn message_ids_advance_across_components_and_exhaust_without_wrapping() {
    struct Model;
    #[async_trait::async_trait]
    impl crate::AgentModel for Model {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "fixed".into()
        }
        async fn complete(
            &self,
            _: &crate::AgentInvocationContext,
            _: Role,
            _: &[providers::Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, RuntimeError> {
            std::future::pending().await
        }
    }
    let bus = Arc::new(event_bus::EventBus::new(64));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(Model),
    );
    for (component, number) in [(1, 40), (2, 7), (3, 90)] {
        let mut root = source(component, None);
        root.record.root = root.record.run_id;
        root.record.next_message_id = number + 1;
        let mut d = delivery(&format!("msg-{number}"));
        d.recipient = root.record.run_id;
        d.state = DurableDeliveryState::Consumed;
        d.consumed_receipt = Some(d.message_id.clone());
        d.notice = DurableNotice::Explicit;
        d.message = None;
        root.record.deliveries.push(d);
        let mut relations = PreparedRelations::prepare(&[root]).unwrap();
        relations.publish(&runtime, &mut vec![]);
        let next = runtime.allocate_message_id().unwrap();
        assert_eq!(
            next,
            format!("msg-{}", if number == 7 { 42 } else { number + 1 })
        );
    }
    let mut root = source(1, None);
    let mut d = delivery(&format!("msg-{}", u64::MAX));
    d.state = DurableDeliveryState::Consumed;
    d.consumed_receipt = Some(d.message_id.clone());
    d.notice = DurableNotice::Explicit;
    d.message = None;
    root.record.deliveries.push(d);
    assert!(PreparedRelations::prepare(&[root]).is_err());
    runtime
        .shared
        .next_message_id
        .store(u64::MAX, Ordering::Release);
    assert!(runtime.allocate_message_id().is_err());
    assert!(runtime.allocate_message_id().is_err());
    assert_eq!(
        runtime.shared.next_message_id.load(Ordering::Acquire),
        u64::MAX
    );
}

#[test]
fn absent_or_understated_message_id_evidence_is_not_recoverable() {
    let mut root = source(1, None);
    let mut value = serde_json::to_value(&root.record).unwrap();
    value.as_object_mut().unwrap().remove("next_message_id");
    assert!(serde_json::from_value::<RunRecoveryRecord>(value).is_err());
    root.record.next_message_id = 0;
    assert!(PreparedRelations::prepare(std::slice::from_ref(&root)).is_err());
    root.record.next_message_id = 1;
    root.record.deliveries.push(delivery("msg-1"));
    let mut sources = [root, source(2, Some(1))];
    assert!(PreparedRelations::prepare(&sources).is_err());
    sources[0].record.next_message_id = 2;
    assert!(PreparedRelations::prepare(&sources).is_ok());
}

#[test]
fn component_ancestry_preserves_grandchild_metadata_before_publication() {
    let graph =
        PreparedRelations::prepare(&[source(1, None), source(2, Some(1)), source(3, Some(2))])
            .unwrap();
    assert!(!graph.ancestries[&RunId::new(1)].is_subagent);
    assert!(graph.ancestries[&RunId::new(2)].is_subagent);
    assert_eq!(graph.ancestries[&RunId::new(2)].parent_subagent_id, None);
    assert!(graph.ancestries[&RunId::new(3)].is_subagent);
    assert_eq!(
        graph.ancestries[&RunId::new(3)].parent_subagent_id,
        Some(RunId::new(2))
    );
}

fn source(id: u64, parent: Option<u64>) -> RecoverySource {
    let run = RunId::new(id);
    let parent = parent.map(RunId::new);
    let intent = serde_json::from_value(json!({
        "version":1,"run_id":run,"incarnation":"old","parent_run_id":parent,"role":"worker",
        "wait":{"kind":"admission"},"initial_input":null,"inputs":[],"active":true,
        "resume_requested":true,"stop_reason":null,"checkpoint":null,"snapshot":null,
        "tool_intent":[],"provider_input":null,"boundary_pending":false,
        "responses_replay":crate::ResponsesReplayState::default(),"compactions":[],"route_pins":[]
    }))
    .unwrap();
    RecoverySource {
        record: serde_json::from_value(json!({
            "version":1,"run_id":run,"old_incarnation":"old","intent_revision":1,
            "parent":parent,"root":RunId::new(1),"thread":null,"project":null,"role":"worker",
            "recipe":{"settings_reference":"current","policy":{"owner":"core_owned"},
                "goal_id":null,"team":null,"lane":null,"descriptor":null},
            "waits":[],"deliveries":[],"completion":null,"auto_wakes":20,
            "user_reset_generation":9,"input_ids":[],"next_message_id":100
        }))
        .unwrap(),
        intent,
        bundle: None,
        snapshot: None,
    }
}

fn delivery(id: &str) -> DurableDelivery {
    DurableDelivery {
        message_id: id.into(),
        sender: RunId::new(2),
        recipient: RunId::new(1),
        sequence: 0,
        state: DurableDeliveryState::Mailbox,
        consumed_receipt: None,
        notice: DurableNotice::Completion {
            child: RunId::new(2),
            recipient: Some(RunId::new(1)),
            generation: 7,
            observed: false,
        },
        message: Some(AgentMessage {
            message_id: id.into(),
            sender_run_id: "run-2".into(),
            recipient_run_id: "run-1".into(),
            kind: AgentMessageKind::Send,
            content: "finished".into(),
            reply_to: None,
        }),
    }
}

#[test]
fn completion_queue_and_output_share_the_saved_generation_and_observation() {
    let mut root = source(1, None);
    root.record.deliveries = vec![delivery("msg-5")];
    let child = source(2, Some(1));
    let relations = PreparedRelations::prepare(&[root, child]).unwrap();
    let queued = &relations.queues[&RunId::new(1)][0].1;
    let notice = &relations.completions[&RunId::new(2)];
    let crate::mailbox::completion::MessageOrigin::CompletionNotice(queued_notice) = &queued.origin
    else {
        panic!("wrong receipt");
    };
    assert!(Arc::ptr_eq(notice, queued_notice));
    assert_eq!(notice.generation, 7);
    assert!(!queued.observed());
    notice.observe();
    assert!(queued.observed());
    assert_eq!(relations.wakes[&RunId::new(1)], (20, 9));

    let root = source(1, None);
    let mut unread = source(2, Some(1));
    unread.record.completion_generation = Some(37);
    let restored = PreparedRelations::prepare(&[root, unread]).unwrap();
    let notice = &restored.completions[&RunId::new(2)];
    assert_eq!(notice.generation, 37);
    assert!(!notice.observed());
    assert!(restored.queues.is_empty());
}

#[test]
fn restored_completion_does_not_consume_an_ordinary_mailbox_slot() {
    let mut root = source(1, None);
    root.record.deliveries.push(delivery("msg-1"));
    let capacity = crate::mailbox::MAILBOX_CAPACITY;
    for index in 2..=capacity + 1 {
        let mut explicit = delivery(&format!("msg-{index}"));
        explicit.notice = DurableNotice::Explicit;
        explicit.sequence = index as u64;
        root.record.deliveries.push(explicit);
    }
    let mut sources = [root, source(2, Some(1))];
    let relations = PreparedRelations::prepare(&sources).unwrap();
    let mailbox = RunMailbox::new();
    for (_, message) in &relations.queues[&RunId::new(1)] {
        mailbox.try_push_queued(message.clone()).unwrap();
    }
    assert_eq!(mailbox.len(), capacity + 1);
    let mut overflow = delivery(&format!("msg-{}", capacity + 2));
    overflow.notice = DurableNotice::Explicit;
    assert_eq!(
        mailbox.try_push(overflow.message.clone().unwrap()),
        Err(PushError::Full)
    );
    sources[0].record.deliveries.push(overflow);
    assert!(PreparedRelations::prepare(&sources).is_err());
}

#[test]
fn archived_waiting_publishes_the_original_completion_once_on_release() {
    struct NoProvider;
    #[async_trait::async_trait]
    impl crate::AgentModel for NoProvider {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "unused".into()
        }

        async fn complete(
            &self,
            _: &crate::AgentInvocationContext,
            _: Role,
            _: &[providers::Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, RuntimeError> {
            panic!("relation transfer cannot call a provider");
        }
    }

    let root_id = RunId::new(1);
    let child_id = RunId::new(2);
    let mut root = source(1, None);
    root.record.deliveries = vec![delivery("msg-5")];
    let mut consumed = delivery("msg-6");
    consumed.state = DurableDeliveryState::Consumed;
    consumed.consumed_receipt = Some(consumed.message_id.clone());
    consumed.message = None;
    consumed.notice = DurableNotice::Explicit;
    root.record.deliveries.push(consumed);
    let mut sources = [root, source(2, Some(1))];
    let mut retained = PreparedRelations::prepare(&sources).unwrap();
    retained.hold_for_archived_root(root_id);
    let (state, queued) = &retained.queues[&root_id][0];
    assert_eq!(retained.queues[&root_id].len(), 1);
    assert_eq!(*state, DurableDeliveryState::Held);
    assert_eq!(queued.message.message_id, "msg-5");
    assert!(!queued.observed());
    assert!(!retained.completions[&child_id].observed());
    assert!(retained.deliveries.iter().any(|d| d.message_id == "msg-6"
        && d.state == DurableDeliveryState::Consumed
        && d.consumed_receipt.as_deref() == Some("msg-6")));

    // Capture/restore again: neither the event identity nor its observation
    // position should advance just because there is a second successor.
    sources[0].record.deliveries = retained.deliveries;
    let mut second = PreparedRelations::prepare(&sources).unwrap();
    second.hold_for_archived_root(root_id);
    let [(state, queued)] = second.queues[&root_id].as_slice() else {
        panic!("a second retention must neither drop nor duplicate the completion")
    };
    assert_eq!(*state, DurableDeliveryState::Held);
    assert_eq!(queued.message.message_id, "msg-5");
    assert_eq!(second.completions[&child_id].generation, 7);
    assert!(!queued.observed());

    let notice = Arc::clone(&second.completions[&child_id]);
    let bus = Arc::new(event_bus::EventBus::new(64));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(NoProvider),
    );
    let mailbox = RunMailbox::new();
    second.publish(&runtime, &mut vec![]);
    assert!(mailbox.drain_all().is_empty());
    assert_eq!(runtime.held_message_count(), 1);
    runtime.release_held_messages(root_id, &mailbox);
    let arrived = mailbox.drain_queued_where(|_| true);
    let [delivery] = arrived.as_slice() else {
        panic!("the original completion must reach the resumed mailbox once");
    };
    assert_eq!(delivery.message.message_id, "msg-5");
    runtime.observe_completion(&notice);
    assert!(delivery.observed());
    runtime.release_held_messages(root_id, &mailbox);
    assert!(mailbox.drain_all().is_empty());
}

#[test]
fn consumed_receipt_has_no_queue_or_live_sender_dependency_and_duplicates_are_fenced() {
    let mut root = source(1, None);
    let mut consumed = delivery("msg-5");
    consumed.sender = RunId::new(99);
    consumed.state = DurableDeliveryState::Consumed;
    consumed.consumed_receipt = Some("msg-5".into());
    consumed.notice = DurableNotice::Explicit;
    consumed.message = None;
    root.record.deliveries = vec![consumed.clone(), consumed.clone()];
    let restored = PreparedRelations::prepare(&[root]).unwrap();
    assert!(restored.queues.is_empty());
    assert_eq!(restored.deliveries.len(), 1);

    let mut root = source(1, None);
    consumed.consumed_receipt = Some("wrong".into());
    root.record.deliveries.push(consumed);
    assert!(PreparedRelations::prepare(&[root]).is_err());

    let mut root = source(1, None);
    let original = delivery("msg-5");
    let mut conflicting = original.clone();
    conflicting.message.as_mut().unwrap().content = "different".into();
    root.record.deliveries = vec![original, conflicting];
    assert!(PreparedRelations::prepare(&[root, source(2, Some(1))]).is_err());
}

#[test]
fn question_messages_share_one_receipt_and_generation_conflicts_fail_closed() {
    let mut root = source(1, None);
    let mut first = delivery("msg-5");
    first.notice = DurableNotice::Question {
        id: "question-1".into(),
        parent: RunId::new(1),
        child: RunId::new(2),
        blocking: true,
        observed: false,
        admitted: true,
        paused: true,
    };
    first.message.as_mut().unwrap().sender_run_id = "runtime".into();
    let mut second = first.clone();
    second.message_id = "msg-6".into();
    second.message.as_mut().unwrap().message_id = second.message_id.clone();
    second.sequence = 1;
    root.record.deliveries = vec![first, second];
    let relations = PreparedRelations::prepare(&[root, source(2, Some(1))]).unwrap();
    let queue = &relations.queues[&RunId::new(1)];
    assert!(Arc::ptr_eq(
        queue[0].1.question_notice().unwrap(),
        queue[1].1.question_notice().unwrap()
    ));
    let notice = &relations.questions["question-1"];
    assert!(notice.paused.load(Ordering::Acquire));
    assert!(notice.admitted.load(Ordering::Acquire));
    assert!(!notice.observed());

    let mut root = source(1, None);
    root.record.deliveries.push(delivery("msg-5"));
    let mut child = source(2, Some(1));
    child.record.completion = Some(crate::quiesce::ObservedGeneration {
        id: "run-2".into(),
        generation: 8,
    });
    assert!(PreparedRelations::prepare(&[root, child]).is_err());
}

fn finished(id: u64, parent: u64, stop: Option<crate::quiesce::StopReason>) -> RecoverySource {
    let mut source = source(id, Some(parent));
    source.intent.active = false;
    source.intent.resume_requested = false;
    source.intent.stop_reason = stop;
    source.record.role = "Worker".into();
    source.bundle = Some(storage::thread_index::SnapshotBundle {
        record: storage::RunContextRecord {
            run_id: RunId::new(id).to_string(),
            role: "Worker".into(),
            name: "child".into(),
            parent_run_id: Some(RunId::new(parent).to_string()),
            config_json: json!({
                "role": "Worker", "name": "child", "interactive": true, "keep_alive": true,
                "category": null, "load_skills": [], "model_preference": null,
                "restorable": true, "non_restorable_reason": null,
                "lane_scope": "lane", "project_root": "/work/project"
            })
            .to_string(),
            messages_json: "[]".into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Error".into(),
            restorable: true,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        },
        header_revision: 1,
        snapshot_revision: 1,
        source_revision: 1,
        provenance: None,
        latest_note: None,
    });
    source
}

// Given: a finished child that its lane cancelled, and one that ended normally
// When: each is restored as a terminal endpoint
// Then: the endpoint runs nothing (no task handle) and carries the lane, project and chat flags
//       the live entry had, so that the next restart's recipe check compares the same values;
//       only the cancelled one carries the cancellation reason that refuses a continuation
#[test]
fn a_restored_finished_child_runs_nothing_and_keeps_its_comparison_values() {
    let sources = [
        source(1, None),
        finished(2, 1, Some(crate::quiesce::StopReason::Cancelled)),
        finished(3, 1, Some(crate::quiesce::StopReason::Terminal)),
    ];
    let relations = PreparedRelations::prepare(&sources).unwrap();
    for (source, reason) in [
        (&sources[1], Some(event_bus::CANCELLED_REASON)),
        (&sources[2], None),
    ] {
        let (_, entry) = relations.terminal_endpoint(source).unwrap();
        assert!(entry._join.is_none());
        assert_eq!(entry.config.lane_scope, Some(event_bus::LaneScope::Lane));
        assert_eq!(
            entry.config.project_root.as_deref(),
            Some(std::path::Path::new("/work/project"))
        );
        assert!(entry.config.interactive && entry.config.keep_alive);
        assert!(!entry.config.conversation);
        assert_eq!(entry.terminal_reason.as_deref(), reason);
    }
}

/// A source of the run `run`, in the tree of `parent` (or of itself).
fn source_for(run: RunId, parent: Option<RunId>) -> RecoverySource {
    let mut source = source(1, None);
    let root = parent.unwrap_or(run);
    source.intent.run_id = run;
    source.intent.parent_run_id = parent;
    source.record.run_id = run;
    source.record.parent = parent;
    source.record.root = root;
    source
}

/// What a child saved when a full disk refused its tool intent.
struct SavedFullErrorChild {
    parent: RunId,
    child: RunId,
    bundle: storage::thread_index::SnapshotBundle,
    intent: Option<ResumeIntent>,
}

async fn saved_full_error_child() -> SavedFullErrorChild {
    use crate::escalation_review::support::{ScriptedModel, text_response};
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("relations.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let mut call = text_response("", providers::FinishReason::ToolUse);
    call.message.content = vec![providers::ContentBlock::ToolUse {
        id: "call".into(),
        name: "read".into(),
        input: json!({"path": "x"}),
    }];
    let model = ScriptedModel::new([
        Ok(text_response("root", providers::FinishReason::Stop)),
        Ok(call),
    ]);
    let bus = Arc::new(event_bus::EventBus::new(128));
    let store = crate::RunStore::open(&config, storage.handle()).unwrap();
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(model),
    )
    .with_run_store(store);
    let parent = runtime.delegate_background(Role::Worker, "root".into(), RunConfig::default());
    assert_eq!(runtime.wait(parent).await.unwrap(), AgentRunPhase::Done);
    crate::end_cause::test_support::fail_model_activity(&config.db_path, parent);
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Error);
    let bundle = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_bundle(child)
        .unwrap()
        .unwrap();
    let intent = storage::Database::open_read_only(&config.db_path)
        .unwrap()
        .resume_intent(&child.to_string())
        .unwrap()
        .map(|row| ResumeIntent::decode(row).unwrap());
    SavedFullErrorChild {
        parent,
        child,
        bundle,
        intent,
    }
}

#[tokio::test]
async fn a_restored_terminal_endpoint_carries_the_cause_its_snapshot_saved() {
    let saved = saved_full_error_child().await;
    let mut child = source_for(saved.child, Some(saved.parent));
    child.intent.active = false;
    child.intent.resume_requested = false;
    child.record.role = "Worker".into();
    match saved.intent {
        Some(intent) => child.intent = intent,
        None => child.intent.incarnation = saved.child.to_string(),
    }
    child.record.old_incarnation = child.intent.incarnation.clone();
    child.bundle = Some(saved.bundle);
    let sources = [source_for(saved.parent, None), child];
    let relations = PreparedRelations::prepare(&sources).unwrap();
    let (_, entry) = relations.terminal_endpoint(&sources[1]).unwrap();
    assert_eq!(
        entry.terminal_reason,
        Some(format!(
            "{}durable resume intent cannot be persisted: {}",
            crate::end_cause::SAVED_END_CAUSE_PREFIX,
            crate::end_cause::test_support::CAUSE
        ))
    );
}

/// [`finished`] with a saved cause of `text` on a snapshot of `phase`.
fn finished_with_cause(
    id: u64,
    stop: Option<crate::quiesce::StopReason>,
    phase: &str,
    text: &str,
) -> RecoverySource {
    let mut source = finished(id, 1, stop);
    let record = &mut source.bundle.as_mut().unwrap().record;
    let mut descriptor: serde_json::Value = serde_json::from_str(&record.config_json).unwrap();
    descriptor["end_cause"] = json!({"class": "storage_full", "text": text});
    record.config_json = descriptor.to_string();
    record.terminal_phase = phase.into();
    source
}

#[test]
fn a_saved_cause_never_reads_as_a_control_reason_of_a_terminal_endpoint() {
    use crate::quiesce::StopReason;
    let shown = |text: &str| {
        Some(format!(
            "{}{text}",
            crate::end_cause::SAVED_END_CAUSE_PREFIX
        ))
    };
    let terminal = Some(StopReason::Terminal);
    let mut revoked = finished_with_cause(5, None, "Error", "x");
    revoked.intent.revoke_replay();
    // A replay-revoked endpoint reads its incarnation as a run ID.
    revoked.intent.incarnation = RunId::new(5).to_string();
    revoked.record.old_incarnation = revoked.intent.incarnation.clone();
    let sources = [
        source(1, None),
        finished_with_cause(2, terminal, "Error", event_bus::CANCELLED_REASON),
        finished_with_cause(3, terminal, "Error", "snapshot_consumed"),
        finished_with_cause(4, Some(StopReason::Cancelled), "Error", "x"),
        revoked,
        finished_with_cause(6, terminal, "Done", "x"),
    ];
    let relations = PreparedRelations::prepare(&sources).unwrap();
    let endpoint = |index: usize| relations.terminal_endpoint(&sources[index]).unwrap().1;

    let like_cancelled = endpoint(1);
    assert_eq!(
        like_cancelled.terminal_reason,
        shown(event_bus::CANCELLED_REASON)
    );
    assert_ne!(
        like_cancelled.terminal_reason.as_deref(),
        Some(event_bus::CANCELLED_REASON)
    );
    assert!(!crate::runtime::child_renewal::continuation_cancelled(
        &like_cancelled
    ));
    let like_consumed = endpoint(2).terminal_reason;
    assert_eq!(like_consumed, shown("snapshot_consumed"));
    assert_ne!(like_consumed.as_deref(), Some("snapshot_consumed"));
    assert_eq!(
        endpoint(3).terminal_reason.as_deref(),
        Some(event_bus::CANCELLED_REASON)
    );
    assert_eq!(
        endpoint(4).terminal_reason.as_deref(),
        Some(storage::resume_intent::REPLAY_SECRET_REASON)
    );
    assert_eq!(endpoint(5).terminal_reason, None);
}
