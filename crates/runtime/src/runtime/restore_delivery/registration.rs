use super::*;

#[cfg(test)]
mod idle_turn_tests;
#[cfg(test)]
mod restored_child_review_tests;
#[cfg(test)]
mod scratch_publication_tests;

impl AgentRuntime {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime) fn register_restored(
        &self,
        runs: &mut RunRegistry,
        scratch_key: crate::scratch::ScratchKey,
        intents: &HashMap<RunId, cancellation::SpawnIntent>,
        execution: Arc<ExecutionControl>,
        identity: (RunId, Option<RunId>, Role, RunConfig, RunId),
        mut restored: RestoredState,
        trigger: &AgentMessage,
        durable_parent: Option<(RunId, bool)>,
        intent_admitted: bool,
    ) -> Result<(), RuntimeError> {
        let (run_id, parent, role, config, sender) = identity;
        if execution.cancelled()
            || intents.get(&run_id).is_none_or(|i| {
                i.cancelled
                    || i.execution
                        .as_ref()
                        .is_none_or(|e| !Arc::ptr_eq(e, &execution))
            })
            || parent
                .and_then(|p| intents.get(&p))
                .is_some_and(|i| i.cancelled)
        {
            return Err(RuntimeError::RunTerminated {
                run_id: run_id.to_string(),
            });
        }
        // Durable question answers are flushed by the loop. They need neither
        // a synthetic message nor a rewrite of the saved provider prefix.
        let history_only = restored.trigger.is_none();
        let name = runs.get(&run_id).map_or_else(
            || config.name.clone().unwrap_or_else(|| role.name().into()),
            |entry| entry.name.clone(),
        );
        let model = runs.get(&run_id).map_or_else(
            || {
                if let Some(basis) = &config.review_basis {
                    self.shared
                        .model_for(&config)
                        .selected_model_for_invocation(
                            &crate::AgentInvocationContext {
                                run_id: run_id.to_string(),
                                category: config.category.clone(),
                                review_basis: Some(basis.clone()),
                                ..Default::default()
                            },
                            role,
                        )
                } else {
                    self.shared
                        .model
                        .selected_model(role, config.category.as_deref())
                }
            },
            |entry| entry.model.clone(),
        );
        let (phase_tx, phase_rx) = watch::channel(AgentRunPhase::Pending);
        let (message_count_tx, message_count_rx) =
            watch::channel(restored.messages.len() + usize::from(!history_only));
        let (inbox_tx, inbox_rx) = mpsc::channel(INBOX_CAPACITY);
        let user_inbox = Arc::new(UserInbox::with_adoption_notifier(
            self.shared.input_adoption_changed.clone(),
        ));
        let inbox_rx = crate::runtime::user_inbox::InboxReceiver::new(inbox_rx, &user_inbox);
        let cancel_rx = execution.cancel_tx.subscribe();
        let (compact_tx, compact_rx) = watch::channel(0_u64);
        let (model_preference_tx, model_preference_rx) =
            watch::channel(config.model_preference.clone());
        let (result_tx, result_rx) = watch::channel(None);
        let compaction_busy = Arc::new(AtomicBool::new(false));
        let mailbox = Arc::new(RunMailbox::new());
        let channels = LoopChannels {
            phase_tx: phase_tx.clone(),
            message_count_tx,
            inbox_rx,
            user_inbox: Arc::clone(&user_inbox),
            cancel_rx,
            mailbox_version_rx: mailbox.subscribe_version(),
            compact_rx,
            model_preference_rx,
            compaction_busy: Arc::clone(&compaction_busy),
            result_tx,
        };
        if !history_only
            && trigger.kind != AgentMessageKind::Reply
            && trigger.sender_run_id != "runtime"
        {
            self.shared
                .sent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    trigger.message_id.clone(),
                    SentRecord {
                        sender,
                        recipient: run_id,
                    },
                );
        }
        let restored_event = LifecycleEvent::AgentRunRestored {
            run_id: run_id.to_string(),
            restored_by: trigger.sender_run_id.clone(),
            message_id: trigger.message_id.clone(),
        };
        let pending_reference = self
            .resolve_pending_reference(restored.pending_reference_id.as_deref())
            .unwrap_or_else(|error| {
                tracing::warn!(%run_id, %error, "assistant reference restore failed");
                None
            });
        let ancestry = crate::request_turn::RequestAncestry::resolved(
            parent,
            parent.and_then(|parent| runs.get(&parent).map(|entry| entry.parent.is_some())),
            durable_parent,
        );
        let turn = crate::request_turn::initial(
            ancestry,
            false,
            false,
            history_only,
            restored.turn.as_ref(),
        );
        let thread = self.registration_thread_context(run_id, parent, runs);
        let review_thread = self.registration_review_thread(run_id, parent, runs);
        // A same-ID re-registration is a current-process source only when the entry it
        // replaces was one and this registration brings a new input to wait on.
        let review_source_current = !history_only
            && runs
                .get(&run_id)
                .is_some_and(|entry| entry.review_source_current);
        self.bind_approval_owner(run_id, &config, &execution, thread);
        if !intent_admitted {
            self.admit_intent(
                run_id,
                execution.publication().incarnation(),
                parent,
                role,
                &trigger.content,
                &config,
                history_only,
                false,
            )?;
        }
        let saved_children = std::mem::take(&mut restored.saved_children);
        let task = restored.attach_to(RunTask {
            startup_failure: None,
            recovery_model: None,
            publication: execution.publication(),
            ancestry,
            turn,
            run_id,
            role,
            prompt: String::new(),
            start: if history_only {
                crate::agent_loop::RunStart::Resume
            } else {
                crate::agent_loop::RunStart::WithInput
            },
            config: config.clone(),
            parent,
            mailbox: Arc::clone(&mailbox),
            handoff: None,
            restored: None,
            initial_prompt_id: None,
        });
        self.advance_scratch_epochs(&[scratch_key]);
        runs.insert(
            run_id,
            RunEntry {
                terminal_reason: None,
                idle_turn: None,
                waiting: None,
                role,
                name,
                model,
                config,
                parent,
                escalated_from: None,
                review_thread,
                review_source_current,
                // This registration owns a new completion generation. The old
                // generation's relay/observation state stays on its own receipt.
                completion_relay: CompletionRelay::Automatic,
                completion_notice: crate::mailbox::CompletionNotice::new(
                    parent,
                    run_id,
                    self.shared
                        .next_completion_generation
                        .fetch_add(1, Ordering::Relaxed),
                ),
                phase_tx,
                phase_rx,
                message_count_rx,
                inbox_tx,
                user_inbox,
                pending_reference: Arc::new(Mutex::new(pending_reference)),
                execution,
                compact_tx,
                model_preference_tx,
                result_rx,
                archived_waiting: None,
                compaction_busy,
                mailbox,
                _join: None,
            },
        );
        runs.publish_saved_children(saved_children);
        if let Some(entry) = runs.get(&run_id) {
            self.release_held_messages(run_id, &entry.mailbox);
        }
        self.schedule_question_recovery(run_id);
        self.shared.bus.emit(Event::new(restored_event));
        self.shared
            .bus
            .emit(Event::new(LifecycleEvent::AgentRunStateChanged {
                run_id: run_id.to_string(),
                from: AgentRunPhase::Pending,
                to: AgentRunPhase::Pending,
                reason: Some("registered".into()),
                waiting: None,
            }));
        // The context is built on the child's own task, ahead of its first model or tool
        // request, so no store read happens under the registries the callers still hold.
        let shared = Arc::downgrade(&self.shared);
        let join = tokio::spawn(async move {
            if let (Some(parent), Some(runtime)) = (parent, Self::from_weak(&shared)) {
                runtime.prepare_restored_child_review(run_id, parent);
            }
            Self::run_guarded(shared, task, channels, None).await
        });
        if let Some(entry) = runs.get_mut(&run_id) {
            entry._join = Some(join);
        }
        // A run restored by a message or an answer ends here, so a delegated child's leaf is
        // followed again; a recovery activation starts the shared plan projector itself (see
        // `activate_component_reserved`). The runs registry is held, so this only schedules.
        self.follow_restored_delegate(run_id);
        Ok(())
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;

    #[tokio::test]
    async fn restored_registration_defers_review_until_trusted_input_materializes_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("review.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(32));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(ToolExecutor::new(bus)),
            Arc::new(crate::escalation_review::support::ScriptedModel::new([])),
        )
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        for has_evidence in [false, true] {
            let run = runtime.reserve_run_id();
            if has_evidence {
                storage
                    .handle()
                    .record_review_evidence(&[crate::run_store::evidence_row(
                        &run.to_string(),
                        &run.to_string(),
                        "initial_prompt",
                        "first",
                    )])
                    .unwrap();
            }
            let trigger = AgentMessage {
                message_id: format!("trigger-{run}"),
                sender_run_id: run.to_string(),
                recipient_run_id: run.to_string(),
                kind: AgentMessageKind::Send,
                content: "internal".into(),
                reply_to: None,
            };
            let scratch_key = runtime.scratch_key(run);
            let mut intents = runtime.shared.spawn_intents.lock().unwrap();
            let mut admissions = runtime.shared.admissions.lock().unwrap();
            let execution = AgentRuntime::prepare_restored_execution(run, None, &intents).unwrap();
            AgentRuntime::install_restored_execution(
                run,
                None,
                &mut intents,
                &mut admissions,
                &execution,
            );
            runtime
                .register_restored(
                    &mut lock_runs(&runtime.shared.runs),
                    scratch_key,
                    &intents,
                    execution,
                    (run, None, Role::Worker, RunConfig::default(), run),
                    RestoredState {
                        saved_children: Default::default(),
                        model_system: None,
                        archive_cache_diagnostic: None,
                        input_selection_transition: None,
                        recovery_waits: Vec::new(),
                        tool_descriptions: None,
                        mcp_snapshot: None,
                        harness_notice_pending: false,
                        provenance: Default::default(),
                        snapshot_revision: crate::restore::revision::SnapshotRevision::fresh(),
                        responses_replay: Default::default(),
                        host_inputs: Vec::new(),
                        cache_observation: None,
                        reasoning_pin: None,
                        image_targets: Default::default(),
                        sdk_unsent_basis: false,
                        cloud_interruptions: None,
                        sdk_wake: Default::default(),
                        sdk_safe_stop: None,
                        sdk_batch_return_unknown: None,
                        sdk_stop_proven: false,
                        sdk_unattended_boundary: false,
                        sdk_user_origin: false,
                        previous_end_cause: None,
                        admission_reservation: None,
                        turn: None,
                        boundary_pending: false,
                        continuity: Default::default(),
                        pending_reference_id: None,
                        messages: vec![],
                        checkpoints: vec![],
                        trigger: None,
                        turn_completed: true,
                        saved_turn_completed: true,
                        saved_run_id: None,
                        idle_turn_observed: false,
                        sdk_finished: None,
                        allowed_directories: Default::default(),
                        allowed_instructions: Default::default(),
                        project_rule_injections: Default::default(),
                        plan_notice: Default::default(),
                        plan_reminder: Default::default(),
                        loaded_skills: Vec::new(),
                    },
                    &trigger,
                    None,
                    false,
                )
                .unwrap();
            drop(admissions);
            drop(intents);
            assert!(
                !runtime
                    .shared
                    .review_runs
                    .lock()
                    .unwrap()
                    .contains_key(&run)
            );
            let result = runtime.send_message(run, "followup".into());
            let rows = runtime
                .shared
                .run_store
                .get()
                .unwrap()
                .review_evidence_for_lineage(&[run.to_string()])
                .unwrap();
            if has_evidence {
                result.unwrap();
                assert_eq!(rows.len(), 2);
                assert_eq!(
                    runtime.shared.review_runs.lock().unwrap()[&run]
                        .requests()
                        .0
                        .len(),
                    2
                );
                assert_eq!(runtime.follow_up_status(run).unwrap().pending, 1);
            } else {
                assert!(matches!(result, Err(RuntimeError::ReviewEvidence { .. })));
                assert!(rows.is_empty());
                assert_eq!(runtime.follow_up_status(run).unwrap().pending, 0);
            }
            runtime.cancel(run).unwrap();
        }
    }
}

#[cfg(test)]
mod provenance_tests {
    use super::*;

    fn restored_state(has_new_input: bool, message: &AgentMessage) -> RestoredState {
        RestoredState {
            saved_children: Default::default(),
            model_system: None,
            archive_cache_diagnostic: None,
            input_selection_transition: None,
            recovery_waits: Vec::new(),
            tool_descriptions: None,
            mcp_snapshot: None,
            harness_notice_pending: false,
            provenance: Default::default(),
            snapshot_revision: crate::restore::revision::SnapshotRevision::fresh(),
            responses_replay: Default::default(),
            host_inputs: Vec::new(),
            cache_observation: None,
            reasoning_pin: None,
            image_targets: Default::default(),
            sdk_unsent_basis: false,
            cloud_interruptions: None,
            sdk_wake: Default::default(),
            sdk_safe_stop: None,
            sdk_batch_return_unknown: None,
            sdk_stop_proven: false,
            sdk_unattended_boundary: false,
            sdk_user_origin: false,
            previous_end_cause: None,
            admission_reservation: None,
            turn: None,
            boundary_pending: false,
            continuity: Default::default(),
            pending_reference_id: None,
            messages: vec![],
            checkpoints: vec![],
            trigger: has_new_input
                .then(|| crate::mailbox::QueuedMessage::explicit(message.clone())),
            turn_completed: true,
            saved_turn_completed: true,
            saved_run_id: None,
            idle_turn_observed: false,
            sdk_finished: None,
            allowed_directories: Default::default(),
            allowed_instructions: Default::default(),
            project_rule_injections: Default::default(),
            plan_notice: Default::default(),
            plan_reminder: Default::default(),
            loaded_skills: Vec::new(),
        }
    }

    // Given: a live in-process run re-registered under the same ID / When: once with a new input
    // and once with history only / Then: only the new input keeps the current-process provenance,
    // and a run whose prior registration was restored never gains it
    #[tokio::test]
    async fn same_id_reregistration_keeps_provenance_only_with_a_new_input() {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("review.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(32));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(ToolExecutor::new(bus)),
            Arc::new(crate::escalation_review::support::ScriptedModel::new([])),
        )
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        for (prior_current, has_new_input, expected) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
            (false, false, false),
        ] {
            let run = runtime.reserve_run_id();
            let trigger = AgentMessage {
                message_id: format!("trigger-{run}"),
                sender_run_id: run.to_string(),
                recipient_run_id: run.to_string(),
                kind: AgentMessageKind::Send,
                content: "internal".into(),
                reply_to: None,
            };
            // The run is registered live under this ID; the prior provenance is set by hand for
            // the restored case, which the runtime produces from a restore.
            runtime
                .spawn_reserved(run, None, Role::Worker, "first", RunConfig::default())
                .unwrap();
            lock_runs(&runtime.shared.runs)
                .get_mut(&run)
                .unwrap()
                .review_source_current = prior_current;
            let scratch_key = runtime.scratch_key(run);
            {
                let mut intents = runtime.shared.spawn_intents.lock().unwrap();
                let mut admissions = runtime.shared.admissions.lock().unwrap();
                let execution =
                    AgentRuntime::prepare_restored_execution(run, None, &intents).unwrap();
                AgentRuntime::install_restored_execution(
                    run,
                    None,
                    &mut intents,
                    &mut admissions,
                    &execution,
                );
                runtime
                    .register_restored(
                        &mut lock_runs(&runtime.shared.runs),
                        scratch_key,
                        &intents,
                        execution,
                        (run, None, Role::Worker, RunConfig::default(), run),
                        restored_state(has_new_input, &trigger),
                        &trigger,
                        None,
                        true,
                    )
                    .unwrap();
            }
            assert_eq!(
                lock_runs(&runtime.shared.runs)
                    .get(&run)
                    .unwrap()
                    .review_source_current,
                expected,
                "prior_current={prior_current}, has_new_input={has_new_input}"
            );
            runtime.cancel(run).unwrap();
        }
    }
}
