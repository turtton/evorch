//! All fallible preparation precedes the FULL activation transaction.
use super::*;
use crate::restore::{RestoredState, RunRestoreDescriptor};
use std::collections::BTreeMap;
use storage::recovery::{RecoveryActivationRequest, RecoverySnapshotExpectation};

/// Current, caller-granted capabilities, never deserialized from a recipe.
/// Every executable member needs its own config and live ownership permit.
pub struct CurrentRecoveryAuthority {
    pub members: BTreeMap<RunId, RunConfig>,
}

impl AgentRuntime {
    /// Core planned startup calls this after Ready and before FULL activation ACK.
    pub fn prepare_planned_component_tool_evidence(
        &self,
        paused: &PausedRecoveryComponent,
        authority: &CurrentRecoveryAuthority,
        models: &RecoveryModels,
    ) -> Result<(), RuntimeError> {
        if !self.has_restart_adoption() {
            return Ok(());
        }
        for source in &paused.sources {
            let Some(config) = authority.members.get(&source.record.run_id) else {
                continue;
            };
            let Some(input) = source.intent.provider_input.as_ref() else {
                continue;
            };
            self.validate_recovery_authority(source, config)?;
            let model = models.current(self, source.record.run_id, config)?;
            let restored = source
                .bundle
                .as_ref()
                .map(|bundle| RestoredState::from_recovery_bundle(bundle, &source.record.waits))
                .transpose()?;
            self.prepare_planned_run_tools(
                source.record.run_id,
                &source.intent.incarnation,
                input,
                config,
                Role::from_name(&source.record.role).map_err(error)?,
                source.record.parent,
                &model,
                restored
                    .as_ref()
                    .and_then(|state| state.mcp_snapshot.as_ref()),
                restored
                    .as_ref()
                    .and_then(|state| state.tool_descriptions.as_ref()),
                source.record.thread.as_deref(),
                crate::restore::video_history_of(restored.as_ref()),
                restored
                    .as_ref()
                    .map(|state| state.image_targets.hidden())
                    .unwrap_or_default(),
            )?;
        }
        Ok(())
    }

    /// Reconnect evidence without publishing endpoints or consuming any notice.
    pub fn restore_relations_and_continuations(
        &self,
        paused: &mut PausedRecoveryComponent,
    ) -> Result<(), RuntimeError> {
        if !Weak::ptr_eq(&paused.runtime, &Arc::downgrade(&self.shared)) {
            return Err(error("foreign paused recovery component"));
        }
        paused.relations = Some(relations::PreparedRelations::prepare(&paused.sources)?);
        Ok(())
    }

    /// No task, model admission, tool, or wake starts until ALL members have
    /// been prepared, the FULL writer ACK received, and ALL endpoints published.
    ///
    /// The caller must load/publish any catalog needed for model compatibility
    /// before calling this API. Missing evidence blocks before ACK without
    /// fetching metadata or modifying the model's pins.
    pub fn activate_component(
        &self,
        paused: PausedRecoveryComponent,
        authority: CurrentRecoveryAuthority,
        reservation: impl Into<ActivationReservation>,
    ) -> Result<(Vec<RunId>, ActivatedReservation), crate::ActivationFailure> {
        let models = self.pin_recovery_models(&authority);
        self.activate_component_with_models(paused, authority, models, reservation)
    }

    /// Core startup retains these same pins while publishing catalogs. A stale
    /// context is rejected before ACK; after ACK execution keeps the pinned model.
    pub fn activate_component_with_models(
        &self,
        paused: PausedRecoveryComponent,
        authority: CurrentRecoveryAuthority,
        models: RecoveryModels,
        reservation: impl Into<ActivationReservation>,
    ) -> Result<(Vec<RunId>, ActivatedReservation), crate::ActivationFailure> {
        let mut reservation = Some(reservation.into());
        self.activate_component_reserved(paused, authority, models, &mut reservation)
            .map_err(|error| crate::ActivationFailure {
                error: Box::new(error),
                reservation,
            })
    }

    fn activate_component_reserved(
        &self,
        mut paused: PausedRecoveryComponent,
        mut authority: CurrentRecoveryAuthority,
        models: RecoveryModels,
        reservation_slot: &mut Option<ActivationReservation>,
    ) -> Result<(Vec<RunId>, ActivatedReservation), RuntimeError> {
        #[cfg(test)]
        self.record_graph_effect(0);
        let reservation = reservation_slot
            .as_ref()
            .expect("activation owns its reservation");
        reservation.validate(self, &paused.claim.manifest_id)?;
        let _dispatch = self.dispatch_registration_guard()?;
        self.require_recovery_manifest(&paused.claim.manifest_id)?;
        if !Weak::ptr_eq(&paused.runtime, &Arc::downgrade(&self.shared)) {
            return Err(error("foreign paused recovery component"));
        }
        let mut relations = paused
            .relations
            .take()
            .ok_or_else(|| error("relations have not been prepared"))?;
        let ids = paused
            .sources
            .iter()
            .map(|s| s.record.run_id)
            .collect::<BTreeSet<_>>();
        let resume = paused
            .controls
            .iter()
            .map(|(id, _)| *id)
            .collect::<BTreeSet<_>>();
        if resume.is_empty() {
            return Err(error(storage::resume_intent::REPLAY_SECRET_REASON));
        }
        if authority.members.keys().copied().collect::<BTreeSet<_>>() != resume {
            return Err(error("current authority membership mismatch"));
        }
        models.validate_members(self, &resume)?;
        self.validate_adopted_clean_component(&paused.claim.manifest_id, &authority, &models)?;
        let gates = ids
            .iter()
            .map(|id| self.stop_restore_gate(*id))
            .collect::<Vec<_>>();
        let _stop = gates
            .iter()
            .map(|g| g.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
            .collect::<Vec<_>>();
        paused.controls.sort_unstable_by_key(|(id, _)| *id);
        let _publication = paused
            .controls
            .iter()
            .map(|(_, e)| e.publication_gate())
            .collect::<Vec<_>>();
        let mut indexes = self
            .shared
            .spawn_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        {
            let admissions = self
                .shared
                .admissions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let runs = lock_runs(&self.shared.runs);
            for source in &paused.sources {
                let id = source.record.run_id;
                let index = indexes
                    .get(&id)
                    .ok_or_else(|| error("missing paused index"))?;
                if index.cancelled
                    || index.paused_recovery.as_ref().is_none_or(|p| {
                        p.claim_id != paused.claim.claim_id
                            || p.old_incarnation != source.intent.incarnation
                    })
                    || admissions.contains_key(&id)
                    || runs.contains_key(&id)
                {
                    return Err(error("recovery member stopped or replaced"));
                }
            }
        }
        relations.reconcile_current(self)?;
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        // Revalidate the Prepared claim against current rows before loading its
        // retained bundles. The activation transaction repeats this fence.
        store
            .handle
            .validate_recovery_claim(paused.claim.claim_id.clone())
            .map_err(error)?;
        let captured = if self.has_restart_adoption() {
            Some(self.read_adopted_recovery(false)?)
        } else {
            None
        };
        let mut candidates = Vec::new();
        let mut endpoints = Vec::new();
        let mut intents = Vec::new();
        let mut snapshots = Vec::new();
        for source in &paused.sources {
            let id = source.record.run_id;
            if let Some(bundle) = &source.bundle {
                snapshots.push(RecoverySnapshotExpectation {
                    run_id: id.to_string(),
                    receipt: source
                        .snapshot
                        .clone()
                        .ok_or_else(|| error("missing snapshot receipt"))?,
                    config_json: bundle.record.config_json.clone(),
                });
            }
            let Some((_, execution)) = paused.controls.iter().find(|(run, _)| *run == id) else {
                endpoints.push(relations.terminal_endpoint(source)?);
                continue;
            };
            if execution.cancelled() {
                return Err(error("recovery member stopped"));
            }
            let mut config = authority.members.remove(&id).expect("membership checked");
            self.validate_recovery_authority(source, &config)?;
            if config.name.is_none() && source.record.run_id == source.record.root {
                config.name = restored_chat_name(
                    source.record.thread.as_deref(),
                    source.record.recipe.descriptor.as_ref(),
                );
            }
            // Resolve before candidate construction: its ordinary registration
            // fallback logs errors, which is not sufficient for atomic recovery.
            if let Some(bundle) = &source.bundle {
                let d: RunRestoreDescriptor =
                    serde_json::from_str(&bundle.record.config_json).map_err(error)?;
                self.resolve_pending_reference(d.pending_reference_id.as_deref())?;
                config.spawn_credits = d.spawn_credits.clone();
            }
            let continuation = if let Some(bundle) = &source.bundle {
                if source.intent.checkpoint.as_ref().is_some_and(|c| {
                    c.boundary == crate::checkpoint::CheckpointBoundary::ToolsWaiting
                }) != !source.record.waits.is_empty()
                {
                    return Err(error("intent/continuation ToolsWaiting boundary mismatch"));
                }
                let mut restored =
                    RestoredState::from_recovery_bundle(bundle, &source.record.waits)?;
                // #2358: the claim fences the intent judged here, the one activation replaces.
                restored.sdk_stop_proven =
                    crate::sdk_entry::settlement(&source.intent, &bundle.record, false)
                        == crate::sdk_entry::Settlement::Settled(
                            crate::checkpoint::CheckpointBoundary::ToolsApplied,
                        );
                restored.idle_turn_observed = source.record.idle_turn_observed;
                if restored.plan_notice == crate::conversation_plan::notice::PlanNotice::Pending
                    && self.has_restart_adoption()
                {
                    let tx = self.read_adopted_recovery(true)?;
                    let evidence = store
                        .with_database(|db| {
                            db.restart_tools_evidence(
                                &tx.metadata.restart_id,
                                &id.to_string(),
                                &source.intent.incarnation,
                            )
                        })
                        .map_err(error)?;
                    if evidence.is_some_and(|(evidence, consumed)| consumed && evidence.boundary) {
                        // Only the plan notice is delayed: compaction and other
                        // boundary context retain their existing semantics.
                        restored.plan_notice =
                            crate::conversation_plan::notice::PlanNotice::Deferred;
                    }
                }
                RunContinuation::Resume {
                    restored: Box::new(restored),
                    handoff: None,
                    after_stop: None,
                    automatic: false,
                }
            } else {
                source
                    .intent
                    .initial_input
                    .as_ref()
                    .ok_or_else(|| error("missing admission input"))?;
                RunContinuation::Fresh
            };
            let prompt = source
                .intent
                .initial_input
                .as_ref()
                .map(|i| i.text.clone())
                .unwrap_or_default();
            let mut candidate = self
                .build_run_candidate(
                    id,
                    source.record.parent,
                    Role::from_name(&source.record.role).map_err(error)?,
                    prompt,
                    config,
                    continuation,
                    None,
                    execution.clone(),
                    &indexes,
                )
                .map_err(|e| error(format!("recovery candidate refused: {e}")))?;
            if candidate.entry.config.project_root != source.record.project {
                return Err(error(
                    "project binding changed while building recovery candidate",
                ));
            }
            if candidate.task.startup_failure.is_some() {
                return Err(error("recovery candidate failed startup"));
            }
            if let Some(tx) = &captured {
                let member = tx
                    .expected
                    .iter()
                    .find(|member| member.run_id == id.to_string())
                    .ok_or_else(|| error("pending follow-up capture member missing"))?;
                if member.incarnation != source.intent.incarnation
                    || member.intent_revision != source.record.intent_revision
                    || member.snapshot != source.snapshot
                    || member.root_run_id != source.record.root.to_string()
                {
                    return Err(error("pending follow-up capture member changed"));
                }
                let pending = store
                    .with_database(|db| {
                        super::super::follow_up_recovery::accepted(
                            db,
                            &source.intent,
                            &member.root_run_id,
                            source.bundle.as_ref().map(|b| &b.record),
                        )
                    })
                    .map_err(error)?;
                if !super::super::follow_up_recovery::matches(
                    &member.pending_follow_up_ids,
                    &pending,
                ) {
                    return Err(error("pending follow-up cut changed"));
                }
                super::super::follow_up_recovery::stage(&candidate, pending)?;
            }
            let model = models.current(self, id, &candidate.entry.config)?;
            if source
                .record
                .recipe
                .descriptor
                .as_ref()
                .is_some_and(|d| d.input_selection_transition.is_some())
                && let Some(preference) = &candidate.entry.config.model_preference
            {
                model.validate_model_preference(preference)?;
            }
            model.validate_checkpoint_compatibility(
                &crate::AgentInvocationContext {
                    run_id: id.to_string(),
                    category: candidate.entry.config.category.clone(),
                    review_basis: candidate.entry.config.review_basis.clone(),
                    model_system_destination: source
                        .record
                        .recipe
                        .descriptor
                        .as_ref()
                        .and_then(RunRestoreDescriptor::prepared_prompt_member),
                    model_preference: source
                        .record
                        .recipe
                        .descriptor
                        .as_ref()
                        .and_then(|d| d.input_selection_transition.as_ref())
                        .map(|t| t.previous_preference.clone())
                        .unwrap_or_else(|| candidate.entry.config.model_preference.clone()),
                    ..Default::default()
                },
                candidate.task.role,
                &source.intent.route_pins,
                source.intent.provider_input.as_ref(),
            )?;
            candidate.task.recovery_model = Some(model);
            relations.connect_candidate(&mut candidate)?;
            let mut intent = source.intent.clone();
            intent.incarnation = execution.publication().incarnation();
            intents.push(intent);
            candidates.push(candidate);
        }
        // Hold generation guards across the writer transaction and publication.
        // Never hold the global runs lock while waiting for the writer.
        reservation.validate(self, &paused.claim.manifest_id)?;
        let request = RecoveryActivationRequest {
            reservation: reservation.control(),
            claim_id: paused.claim.claim_id.clone(),
            intents: intents
                .iter()
                .map(|i| {
                    Ok(storage::resume_intent::ResumeIntentRecord {
                        run_id: i.run_id.to_string(),
                        incarnation: i.incarnation.clone(),
                        payload: serde_json::to_string(i).map_err(error)?,
                    })
                })
                .collect::<Result<_, RuntimeError>>()?,
            snapshots,
        };
        #[cfg(test)]
        self.execution_hook(
            cancellation::HookPoint::RecoveryBeforeActivation,
            &paused.controls[0].1,
        );
        // Recheck the actual inner model, not only its mutable wrapper, at the
        // last fallible boundary. Later reloads cannot change pinned execution.
        for candidate in &candidates {
            models.current(self, candidate.task.run_id, &candidate.entry.config)?;
        }
        // On an uncertain ACK, retain the durable claim and the closed gate.
        // Observation is diagnostic only: it never permits release or replay.
        #[cfg(feature = "recovery-test-support")]
        self.recovery_activation_probe(RecoveryActivationBoundary::BeforeFullAck)?;
        if let Err(write_error) = store.handle.activate_recovery_claim(request) {
            if self.shared.cold_adoption.get().is_some()
                && matches!(write_error, storage::StorageError::RecoveryGraphConflict(_))
            {
                return Err(error(write_error));
            }
            self.supervise_activation(
                reservation_slot
                    .take()
                    .expect("activation owns its reservation"),
                paused.claim.clone(),
            );
            let observation =
                store.with_database(|db| db.observe_recovery_activation(&paused.claim));
            return Err(error(format!(
                "activation ACK uncertain: {write_error}; observation={observation:?}"
            )));
        }
        #[cfg(feature = "recovery-test-support")]
        if let Err(error) = self.recovery_activation_probe(RecoveryActivationBoundary::AfterFullAck)
        {
            self.supervise_activation(
                reservation_slot
                    .take()
                    .expect("activation owns its reservation"),
                paused.claim.clone(),
            );
            return Err(error);
        }
        #[cfg(test)]
        if paused.lose_activation_ack {
            self.supervise_activation(
                reservation_slot
                    .take()
                    .expect("activation owns its reservation"),
                paused.claim.clone(),
            );
            return Err(error(
                "activation ACK lost after committed FULL transaction",
            ));
        }
        #[cfg(test)]
        self.execution_hook(
            cancellation::HookPoint::RecoveryActivated,
            &paused.controls[0].1,
        );
        // Pure checks above succeeded for every member. Adopt only after FULL ACK,
        // before any task can reach provider admission through the common gate.
        for source in &paused.sources {
            if paused
                .controls
                .iter()
                .any(|(id, _)| *id == source.record.run_id)
            {
                models
                    .model(source.record.run_id)
                    .expect("validated recovery model")
                    .adopt_recovery_checkpoint(
                        &source.record.run_id.to_string(),
                        &source.intent.route_pins,
                        source.intent.provider_input.as_ref(),
                    );
            }
        }
        self.note_activated_restart(&intents);
        self.shared.quiesce.adopt(intents, true);
        let (gate, closed) = watch::channel(false);
        relations.publish(self, &mut endpoints);
        for candidate in candidates {
            self.publish_run_candidate(candidate, Some(closed.clone()));
        }
        for id in &ids {
            indexes
                .get_mut(id)
                .expect("paused index held")
                .paused_recovery = None;
        }
        for reservation in &mut paused._reservations {
            reservation.commit();
        }
        drop(indexes);
        self.publish_replay_rejections(&paused.sources);
        #[cfg(test)]
        self.execution_hook(
            cancellation::HookPoint::RecoveryPublished,
            &paused.controls[0].1,
        );
        // Restored runs start when the gate opens: subscribe the shared plan projector first, so
        // their phase changes project the stored leaves however each leaf was made.
        self.start_plan_projector();
        // All durable and process-local relationships are now connected.
        gate.send_replace(true);
        #[cfg(test)]
        self.execution_hook(
            cancellation::HookPoint::RecoveryGateOpened,
            &paused.controls[0].1,
        );
        Ok((
            resume.into_iter().collect(),
            ActivatedReservation::new(
                reservation_slot
                    .take()
                    .expect("activation owns its reservation"),
            ),
        ))
    }

    pub(super) fn validate_recovery_authority(
        &self,
        source: &RecoverySource,
        config: &RunConfig,
    ) -> Result<(), RuntimeError> {
        self.validate_recovery_config(&source.record, config)
    }

    pub(super) fn validate_recovery_config(
        &self,
        record: &RunRecoveryRecord,
        config: &RunConfig,
    ) -> Result<(), RuntimeError> {
        if record.recipe.settings_reference != crate::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE {
            return Err(error("unknown current settings selector"));
        }
        if !record.recipe.policy.core_owned() {
            return Err(error(
                "current CLI continuity is not supplied by core authority",
            ));
        }
        if config.project_root != record.project
            || config.lane_scope != record.recipe.lane
            || config.initial_prompt_id.is_some()
            || config.prompt_origin.is_some()
            || config.initial_thread_goal.is_some()
            || !config.skill_mentions.is_empty()
        {
            return Err(error("current recovery authority identity mismatch"));
        }
        let role = Role::from_name(&record.role).map_err(|_| error("unknown saved role"))?;
        let saved_thread = record
            .recipe
            .descriptor
            .as_ref()
            .and_then(|d| d.thread_id.as_ref());
        if record
            .recipe
            .descriptor
            .as_ref()
            .is_some_and(crate::restore::RunRestoreDescriptor::mixes_dedicated_markers)
        {
            return Err(error(crate::github_intake::REFUSED));
        }
        if self
            .verify_github_intake_restore(
                record.recipe.descriptor.as_ref(),
                config,
                role,
                record.parent,
                record.thread.as_deref(),
            )
            .map_err(|_| error(crate::github_intake::REFUSED))?
            && saved_thread != record.thread.as_ref()
        {
            return Err(error(crate::github_intake::REFUSED));
        }
        if self
            .verify_discord_intake_restore(
                record.recipe.descriptor.as_ref(),
                config,
                role,
                record.parent,
                record.thread.as_deref(),
            )
            .map_err(|_| error(crate::discord_intake::REFUSED))?
            && saved_thread != record.thread.as_ref()
        {
            return Err(error(crate::discord_intake::REFUSED));
        }
        if self
            .verify_setup_restore(
                record.recipe.descriptor.as_ref(),
                config,
                role,
                record.parent,
            )
            .map_err(|_| error(crate::setup::START_AGAIN))?
            && record
                .recipe
                .descriptor
                .as_ref()
                .and_then(|d| d.thread_id.as_ref())
                != record.thread.as_ref()
        {
            return Err(error(crate::setup::START_AGAIN));
        }
        if let Some(saved) = record.recipe.descriptor.as_ref()
            && (config.category != saved.category
                || config.model_preference != saved.model_preference
                || config.review_basis != saved.review_basis
                || config.planner_scratch != saved.planner_scratch
                || config.load_skills != saved.load_skills
                || config.interactive != saved.interactive
                || config.keep_alive != saved.keep_alive)
        {
            return Err(error(
                "current execution settings differ from the checkpoint",
            ));
        }
        Ok(())
    }
}

/// A chat root keeps the identity it was started under, or its next snapshot
/// is saved as a bare role and the thread can no longer find its conversation.
/// Only the exact chat name of the record's own thread is taken.
fn restored_chat_name(
    thread: Option<&str>,
    saved: Option<&crate::restore::RunRestoreDescriptor>,
) -> Option<String> {
    let (thread, saved) = (thread?, saved?);
    saved
        .name
        .clone()
        .filter(|name| *name == format!("chat:{}:{thread}", saved.role))
}

#[cfg(test)]
mod chat_name_tests {
    use super::restored_chat_name;
    use crate::restore::RunRestoreDescriptor;
    fn saved(name: Option<&str>) -> RunRestoreDescriptor {
        serde_json::from_value(serde_json::json!({
            "role": "Orchestrator", "name": name, "interactive": true, "keep_alive": true,
            "load_skills": [], "restorable": true
        }))
        .unwrap()
    }
    #[test]
    fn only_the_exact_chat_name_of_the_records_thread_is_restored() {
        let chat = saved(Some("chat:Orchestrator:thread"));
        assert_eq!(
            restored_chat_name(Some("thread"), Some(&chat)).as_deref(),
            Some("chat:Orchestrator:thread")
        );
        assert_eq!(restored_chat_name(Some("other"), Some(&chat)), None);
        assert_eq!(restored_chat_name(None, Some(&chat)), None);
        assert_eq!(restored_chat_name(Some("thread"), None), None);
        for name in [None, Some("goal-1"), Some("chat:Worker:thread")] {
            assert_eq!(restored_chat_name(Some("thread"), Some(&saved(name))), None);
        }
    }
}
