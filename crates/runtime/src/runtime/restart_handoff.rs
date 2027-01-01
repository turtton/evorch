//! Narrow successor adapters. Production composition/Ready and cancel decisions belong to 4b-D.
use super::*;
use std::collections::BTreeSet;
use storage::recovery::restart::{handoff::*, tools::*, *};

/// Holds the runtime's physical proof; a DB row or serialized hold cannot construct it.
/// One-use tool replacement only. No history replacement, model/settings/permission grant.
pub struct PlannedToolSchemaBoundary {
    old: crate::quiesce::ProviderInput,
    new: crate::quiesce::ProviderInput,
}
impl PlannedToolSchemaBoundary {
    pub fn apply(
        self,
        old: &crate::quiesce::ProviderInput,
    ) -> Result<crate::quiesce::ProviderInput, RuntimeError> {
        if *old != self.old {
            return Err(error("tool boundary input changed"));
        }
        Ok(self.new)
    }
}
impl AgentRuntime {
    /// Records that `intents` were activated by the restart this process adopted (a planned
    /// handoff's proof or a clean stop's cold seal). Only runs the adopted capture activated
    /// are named; any other run restored in this process is not part of that restart. The
    /// builds are those of the adopted transaction; a transaction that cannot be read names
    /// none, which the record shows as unknown.
    ///
    /// The adoption of the last component of a planned handoff completes the transaction, and
    /// both callers (the activation and the wake of a retained wait) run after it, so the
    /// transaction is read in any phase it can be in. This reads two build names for the record
    /// and decides nothing: the authorizing reads of the adopted transaction are unchanged.
    pub(crate) fn note_activated_restart<'a>(
        &self,
        intents: impl IntoIterator<Item = &'a crate::quiesce::ResumeIntent>,
    ) {
        let origin = if self.shared.cold_adoption.get().is_some() {
            crate::sdk_boundary::RestartOrigin::Cold
        } else if self.shared.planned_adoption.get().is_some() {
            crate::sdk_boundary::RestartOrigin::Planned
        } else {
            return;
        };
        let (old_build, new_build) = match self.read_adopted_recovery(true) {
            Ok(tx) => (Some(tx.metadata.old_build), tx.adopted_build),
            Err(error) => {
                tracing::warn!(%error, "the adopted restart's builds could not be read");
                (None, None)
            }
        };
        let activation = crate::sdk_boundary::Activation {
            origin,
            old_build,
            new_build,
            stopped_at: None,
        };
        self.shared
            .sdk_restarts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .note(
                intents.into_iter().map(|intent| {
                    (
                        intent.run_id,
                        intent.incarnation.clone(),
                        intent
                            .checkpoint
                            .as_ref()
                            .map(|checkpoint| checkpoint.boundary),
                    )
                }),
                &activation,
            );
    }

    /// The restart `run`'s activation came from, handed over once: to the first loop of that
    /// activation. A later loop of the same run (a Continue after a failed attempt) gets none.
    pub(crate) fn take_activated_restart(
        &self,
        run: RunId,
    ) -> Option<crate::sdk_boundary::Activation> {
        let incarnation = self.run_incarnation(run).ok()?;
        self.shared
            .sdk_restarts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take(run, &incarnation)
    }

    /// Mirror bounded file diagnostics through the existing writer when it is
    /// available. The receipt never supplies a phase, deadline or recovery grant.
    #[cfg(target_os = "linux")]
    pub fn record_restart_boot_receipt(
        &self,
        receipt: &core_instance::handoff::receipt::RestartBootReceipt,
        restarting_at_ms: u64,
    ) -> Result<RestartBootProgress, RuntimeError> {
        receipt.validate().map_err(error)?;
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        let tx = store
            .with_database(|db| db.restart_transaction(&receipt.transaction_id))
            .map_err(error)?
            .ok_or_else(|| error("missing restart diagnostic"))?;
        if tx.metadata.config_identity != receipt.config_identity
            || tx.metadata.old_epoch != receipt.predecessor_epoch
            || tx
                .metadata
                .planned_target()
                .is_none_or(|target| target.successor_epoch != receipt.successor_epoch)
        {
            return Err(error("stale boot diagnostic"));
        }
        let (failure, exit_code) = match receipt.status {
            core_instance::handoff::receipt::BootStatus::Restarting => (None, None),
            core_instance::handoff::receipt::BootStatus::Failed { failure, exit_code } => {
                use core_instance::handoff::boot::BootFailure as F;
                (
                    Some(match failure {
                        F::BeforeAdopt => BootFailure::Bootstrap,
                        F::AdoptRejected => BootFailure::AdoptRejected,
                        F::AdoptAckUnknown => BootFailure::AckUnknown,
                        F::AdoptedBeforeReady | F::SandboxProbe => BootFailure::BeforeReady,
                        F::Interrupt => BootFailure::Interrupted,
                        F::Terminate => BootFailure::Terminated,
                    }),
                    Some(exit_code),
                )
            }
        };
        let value = RestartBootProgress {
            restarting_at_ms,
            failure,
            exit_code,
            diagnostic_revision: receipt.revision,
        };
        let result = store.handle.mutate_restart(
            receipt.transaction_id.clone(),
            Some(tx.revision),
            RestartMutation::BootProgress(value.clone()),
        );
        if store
            .with_database(|db| db.restart_boot_progress(&receipt.transaction_id))
            .map_err(error)?
            .as_ref()
            != Some(&value)
        {
            return Err(result
                .err()
                .map(error)
                .unwrap_or_else(|| error("boot diagnostic unconfirmed")));
        }
        Ok(value)
    }
    pub(super) fn read_adopted_restart(
        &self,
        completed: bool,
    ) -> Result<RestartTransaction, RuntimeError> {
        let proof = self
            .shared
            .planned_adoption
            .get()
            .ok_or_else(|| error("inherited proof required"))?;
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        let tx = store
            .with_database(|db| db.restart_transaction(proof.restart_id()))
            .map_err(error)?
            .ok_or_else(|| error("missing adopted restart"))?;
        if tx.metadata.restart_id != proof.restart_id()
            || tx.metadata.config_identity != proof.config_identity()
            || tx.metadata.planned_target().is_none_or(|t| {
                t.successor_epoch != proof.successor_epoch()
                    || t.successor_build != proof.successor_build()
            })
            || tx.adopted_epoch != Some(proof.successor_epoch())
            || tx.ticket_nonce_hash.as_deref() != Some(proof.nonce_hash())
            || !(tx.phase == RestartPhase::Adopted
                || completed && tx.phase == RestartPhase::Completed)
        {
            return Err(error("adopted restart proof mismatch"));
        }
        store
            .with_database(|db| db.validate_restart_capture_digest(proof.restart_id()))
            .map_err(error)?;
        Ok(tx)
    }
    /// The physical proof and canonical DB readback identify the same adopted transaction.
    pub fn adopted_restart_transaction(&self) -> Result<RestartTransaction, RuntimeError> {
        self.read_adopted_restart(true)
    }
    /// Call once the final learning cohort has normally returned and capture expected
    /// membership is persisted. Includes all eligible Pending, without fake attempts.
    pub async fn persist_restart_learning_inventory(
        &self,
        session: &mut RestartCaptureSession,
        pause: &crate::learning_suspend::LearningPause,
        suspension: &crate::learning_suspend::LearningSuspension,
    ) -> Result<LearningInventory, RuntimeError> {
        self.validate_learning_handoff(pause, suspension)
            .map_err(error)?;
        suspension.wait().await.map_err(error)?;
        self.validate_capture_session(session)?;
        let id = session.restart_id.as_str();
        if self.shared.active_restart_capture.get().map(String::as_str) != Some(id) {
            return Err(error("learning inventory requires current capture"));
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        let inventory = store
            .with_database(|db| {
                db.restart_learning_inventory(self.learning_origin(), suspension.id().into())
            })
            .map_err(error)?;
        let tx = store
            .with_database(|db| db.restart_transaction(id))
            .map_err(error)?
            .ok_or_else(|| error("capture missing"))?;
        let write = store.handle.mutate_restart(
            id.into(),
            Some(tx.revision),
            RestartMutation::LearningInventory(inventory.clone()),
        );
        // Same identity readback after any ACK result. Never invent a replacement cohort.
        let saved = store
            .with_database(|db| db.restart_saved_learning_inventory(id))
            .map_err(error)?;
        if saved.as_ref() != Some(&inventory) {
            return Err(write
                .err()
                .map(error)
                .unwrap_or_else(|| error("learning inventory unconfirmed")));
        }
        session.revision = store
            .with_database(|db| db.restart_transaction(id))
            .map_err(error)?
            .ok_or_else(|| error("capture missing"))?
            .revision;
        Ok(inventory)
    }
    /// Ready gates requeue, not learning completion. Same-member receipts survive
    /// retry and subsequent Start; PID liveness is intentionally not consulted.
    pub fn resume_planned_learning(&self) -> Result<Vec<LearningHandoffStatus>, RuntimeError> {
        let tx = self.read_adopted_restart(true)?;
        if tx.ready_at_ms.is_none() {
            return Err(error("learning requeue before Ready"));
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        let id = tx.metadata.restart_id;
        let members = store
            .with_database(|db| db.restart_learning_members(&id))
            .map_err(error)?;
        for status in members.into_iter().filter(|s| s.disposition == "pending") {
            let tx = self.read_adopted_restart(true)?;
            let result = store.handle.mutate_restart(
                id.clone(),
                Some(tx.revision),
                RestartMutation::ResumeLearning {
                    task_id: status.member.key.task_id.clone(),
                    to: self.learning_origin(),
                },
            );
            let after = store
                .with_database(|db| db.restart_learning_members(&id))
                .map_err(error)?;
            if after
                .iter()
                .find(|s| s.member.key.task_id == status.member.key.task_id)
                .is_none_or(|s| s.disposition == "pending")
            {
                return Err(result
                    .err()
                    .map(error)
                    .unwrap_or_else(|| error("learning requeue unconfirmed")));
            }
        }
        let statuses = store
            .with_database(|db| db.restart_learning_members(&id))
            .map_err(error)?;
        // Only after Ready and durable requeue. The coordinator may retain its
        // learning pause; opening that gate wakes the owned scheduler later.
        self.ensure_learning_scheduler();
        self.shared
            .learning_jobs_changed
            .send_modify(|n| *n = n.wrapping_add(1));
        Ok(statuses)
    }
    /// Cold disposition of Interrupted jobs that predate a complete inventory.
    /// The existing origin janitor still handles process-restart omissions.
    pub fn quarantine_cold_learning(
        &self,
        probe: &dyn crate::learning_jobs::OriginProbe,
    ) -> Result<(), RuntimeError> {
        if self.has_planned_restart_handoff() {
            return Err(error("planned successor is not cold"));
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        // Cleanup must also work after the quick learning profile is removed.
        let queue = self.learning_job_queue().unwrap_or_else(|| {
            crate::learning_jobs::LearningJobQueue::new(
                store.handle.clone(),
                storage::StorageConfig {
                    db_path: store.db_path.clone(),
                    ..Default::default()
                },
                self.learning_origin(),
            )
        });
        if queue.origin().kind != storage::learning_jobs::LearningOriginKind::Core
            || queue.origin().config_identity.is_none()
        {
            return Err(error("cold learning requires an identified core origin"));
        }
        // A graph may already be Completed when a crash precedes learning requeue.
        // Its pending learning membership still has no authority on a cold boot.
        for id in store
            .with_database(|db| db.restart_learning_candidates())
            .map_err(error)?
        {
            let cohort = store.with_database(|db| {
                Ok((
                    db.restart_transaction(&id)?,
                    db.restart_saved_learning_inventory(&id)?,
                    db.restart_learning_members(&id)?,
                ))
            });
            let (Some(tx), Some(inventory), members) = (match cohort {
                Ok(cohort) => cohort,
                Err(e) if e.is_data_decode_error() => {
                    tracing::warn!(restart_id = %id, "corrupt cold learning cohort isolated");
                    continue;
                }
                Err(e) => return Err(error(e)),
            }) else {
                continue;
            };
            if !matches!(
                tx.phase,
                RestartPhase::Invalidated
                    | RestartPhase::Aborted
                    | RestartPhase::Superseded
                    | RestartPhase::Completed
            ) {
                return Err(error("cold learning requires graph quarantine first"));
            }
            if tx.metadata.config_identity
                != inventory.origin.config_identity.as_deref().unwrap_or("")
                || members
                    .iter()
                    .filter(|m| m.disposition == "pending")
                    .any(|m| !inventory.members.contains(&m.member))
            {
                tracing::warn!(restart_id = %id, "cold learning origin mismatch isolated");
                continue;
            }
            if inventory.origin.kind == storage::learning_jobs::LearningOriginKind::Core
                && inventory.origin.config_identity == queue.origin().config_identity
                && inventory.origin.instance != queue.origin().instance
                && probe.liveness(&inventory.origin) == crate::learning_jobs::OriginLiveness::Dead
            {
                match store.handle.mutate_restart(
                    tx.metadata.restart_id,
                    Some(tx.revision),
                    RestartMutation::QuarantineLearningCold,
                ) {
                    Ok(_) => {}
                    Err(e) if e.is_data_decode_error() => {
                        tracing::warn!(restart_id = %id, "corrupt cold learning member isolated")
                    }
                    Err(e) => return Err(error(e)),
                }
            }
        }
        let bound = store
            .with_database(|db| db.pending_restart_learning_task_ids())
            .map_err(error)?;
        for job in store
            .with_database(|db| {
                db.learning_jobs_isolated(&[storage::learning_jobs::LearningJobState::Interrupted])
            })
            .map_err(error)?
        {
            if !bound.contains(&job.task_id)
                && job.origin.kind == storage::learning_jobs::LearningOriginKind::Core
                && job.origin.config_identity == queue.origin().config_identity
                && job.origin.instance != queue.origin().instance
                && probe.liveness(&job.origin) == crate::learning_jobs::OriginLiveness::Dead
            {
                match queue.change(
                    &job.key(),
                    storage::learning_jobs::LearningAttemptChange::Abandon(
                        storage::learning_jobs::LearningEndReason::NoResumeAuthority,
                    ),
                ) {
                    Ok(_) => {}
                    Err(e) if e.is_data_decode_error() => {
                        tracing::warn!(task_id = %job.task_id, "corrupt cold learning job isolated");
                    }
                    Err(e) => return Err(error(e)),
                }
            }
        }
        Ok(())
    }
    /// Cold startup only; graph quarantine must have run first. This never dispatches.
    pub fn quarantine_cold_learning_from_proc(&self) -> Result<(), RuntimeError> {
        let probe = crate::learning_jobs::ProcOriginProbe::new(&self.learning_origin());
        self.quarantine_cold_learning(&probe)
    }
    /// Metadata-only build-owned names for a caller constructing RestartMetadata.
    /// This is deliberately broader than --describe-handoff's standard-tools-v1.
    pub fn restart_builtin_tool_names(&self) -> BTreeSet<String> {
        self.restart_builtin_tool_catalog(&[])
            .into_iter()
            .map(|tool| tool.name)
            .collect()
    }
    /// Metadata-only full build registry with exact visible projections overlaid.
    /// Handoff capture and fixture builders must not use the role-filtered list
    /// as the build-owned name set. This does not register or execute any tool.
    pub fn restart_builtin_tool_catalog(
        &self,
        effective: &[providers::ToolSpec],
    ) -> Vec<providers::ToolSpec> {
        let executor = self
            .shared
            .executor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.restart_builtin_catalog_from_executor(&executor, effective)
    }
    fn restart_builtin_catalog_from_executor(
        &self,
        executor: &::tools::ToolExecutor,
        effective: &[providers::ToolSpec],
    ) -> Vec<providers::ToolSpec> {
        #[cfg(any(test, feature = "recovery-test-support"))]
        if let Some(raw) = self.shared.restart_builtin_catalog_fixture.get() {
            return crate::agent_loop::tool_catalog::overlay_builtin_catalog(
                raw.clone(),
                effective,
            );
        }
        crate::agent_loop::tool_catalog::builtin_catalog(executor, effective)
    }
    /// Explicit predecessor-build fixture only; scoped to this runtime instance.
    /// Raw build metadata may be replaced once, never provider-visible projections.
    #[cfg(any(test, feature = "recovery-test-support"))]
    pub fn set_restart_builtin_catalog_for_fixture(
        &self,
        raw: Vec<providers::ToolSpec>,
    ) -> Result<(), RuntimeError> {
        self.shared
            .restart_builtin_catalog_fixture
            .set(raw)
            .map_err(|_| error("fixture builtin catalog already fixed"))
    }
    /// Test fixture: sandboxed runs of this runtime start `run_js` workers through `launcher`.
    #[cfg(feature = "recovery-test-support")]
    pub fn set_run_js_launcher_for_fixture(
        &self,
        launcher: ::tools::tools::run_js::WorkerLauncher,
    ) -> Result<(), RuntimeError> {
        self.shared
            .run_js_launcher_fixture
            .set(launcher)
            .map_err(|_| error("fixture run_js launcher already fixed"))
    }
    pub(super) fn validated_restart_builtin_catalog(
        &self,
        executor: &::tools::ToolExecutor,
        effective: &[providers::ToolSpec],
    ) -> Result<Vec<providers::ToolSpec>, RuntimeError> {
        let catalog = self.restart_builtin_catalog_from_executor(executor, effective);
        #[cfg(any(test, feature = "recovery-test-support"))]
        if self.shared.restart_builtin_catalog_fixture.get().is_some() {
            let compiled = crate::agent_loop::tool_catalog::builtin_catalog(executor, &[]);
            if effective.iter().any(|tool| {
                compiled.iter().any(|s| s.name == tool.name)
                    && !catalog.iter().any(|s| s.name == tool.name)
            }) {
                return Err(error(
                    "effective builtin missing from fixture build catalog",
                ));
            }
        }
        Ok(catalog)
    }
    /// Predecessor-only: fix the exact effective schemas and non-tool authority after
    /// expected capture has been persisted, before committing/arming the restart.
    /// M2 adapter: snapshot the actual sent input before Commit. Metadata names
    /// select compiled builtins, never rewrite schemas or invent a fresh request.
    pub fn persist_restart_tool_snapshots(
        &self,
        session: &mut RestartCaptureSession,
    ) -> Result<(), RuntimeError> {
        self.validate_capture_session(session)?;
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        let tx = store
            .with_database(|db| db.restart_transaction(&session.restart_id))
            .map_err(error)?
            .ok_or_else(|| error("missing capture"))?;
        for member in &tx.expected {
            let row = store
                .with_database(|db| db.resume_intent(&member.run_id))
                .map_err(error)?
                .ok_or_else(|| error("capture intent missing"))?;
            let intent = crate::quiesce::ResumeIntent::decode(row).map_err(error)?;
            let Some(input) = intent.provider_input else {
                continue;
            };
            let catalog = {
                let executor = self
                    .shared
                    .executor
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                self.validated_restart_builtin_catalog(&executor, &input.request.tools)?
            };
            let policy = self.execution_policy_for_thread(
                Role::from_name(&intent.role).map_err(error)?,
                member.thread_id.as_deref(),
            );
            self.persist_restart_tool_snapshot(
                session,
                intent.run_id,
                &catalog,
                &policy_fingerprint(&policy)?,
            )?;
        }
        Ok(())
    }
    /// Preview only the compiled part. External schemas are preserved exactly;
    /// the real loop performs its ordinary external/config compatibility checks.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_planned_run_tools(
        &self,
        run: RunId,
        incarnation: &str,
        input: &crate::quiesce::ProviderInput,
        config: &RunConfig,
        role: Role,
        parent: Option<RunId>,
        model: &Arc<dyn AgentModel>,
        mcp: Option<&::tools::mcp::types::FrozenMcpSnapshot>,
        descriptions: Option<&crate::tool_descriptions::FrozenToolDescriptions>,
        review_thread: Option<&str>,
        video_history: providers::message::video::HistoryVideo,
        image_targets: crate::compose::FrozenImageTargets,
    ) -> Result<(), RuntimeError> {
        self.read_adopted_recovery(false)?;
        let (candidate, catalog, policy) = self.restart_tool_candidate(
            run,
            input,
            config,
            role,
            parent,
            model,
            mcp,
            descriptions,
            self.goal_thread(run).is_some(),
            review_thread,
            None,
            video_history,
            image_targets,
        )?;
        let evidence =
            self.prepare_restart_tool_evidence(run, incarnation, &candidate, &catalog, &policy)?;
        if let Some(boundary) = self.consume_restart_tool_boundary(evidence, candidate.clone())?
            && boundary.apply(input)? != candidate
        {
            return Err(error("tool boundary candidate changed"));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(super) fn restart_tool_candidate(
        &self,
        run: RunId,
        input: &crate::quiesce::ProviderInput,
        config: &RunConfig,
        role: Role,
        parent: Option<RunId>,
        model: &Arc<dyn AgentModel>,
        mcp: Option<&::tools::mcp::types::FrozenMcpSnapshot>,
        descriptions: Option<&crate::tool_descriptions::FrozenToolDescriptions>,
        plan_thread_bound: bool,
        review_thread: Option<&str>,
        validated_edit: Option<config::EditToolConfig>,
        video_history: providers::message::video::HistoryVideo,
        image_targets: crate::compose::FrozenImageTargets,
    ) -> Result<
        (
            crate::quiesce::ProviderInput,
            Vec<providers::ToolSpec>,
            String,
        ),
        RuntimeError,
    > {
        let mcp = if config.purpose.setup_binding().is_some() {
            if mcp.is_some_and(|snapshot| !snapshot.tools.is_empty()) {
                return Err(error(crate::setup::START_AGAIN));
            }
            None
        } else {
            mcp
        };
        let project = self.shared.run_project(config);
        let shared = super::loop_shared_for(
            &Arc::downgrade(&self.shared),
            project.as_deref(),
            None,
            None,
        )
        .ok_or_else(|| error("no runtime"))?;
        // The actual restored loop registers this same frozen catalog before
        // composing tools. No discovery, credentials or mutable live catalog.
        let raw = crate::agent_loop::tool_catalog::restored_specs(&shared.executor, mcp)
            .map_err(|kind| error(format!("saved MCP metadata invalid: {kind:?}")))?;

        let mut policy = self
            .execution_policy_for_thread(role, review_thread)
            .for_run_config(config, parent.is_none())
            .with_image_generation(model.image_generation_enabled())
            .with_plan_thread_binding(plan_thread_bound);
        if let Some(snapshot) = mcp {
            crate::agent_loop::tool_catalog::allow_saved_mcp_tools(&mut policy, snapshot);
        }
        let settings = self.run_js_settings();
        let family = descriptions.map_or_else(
            || crate::prompt::classify(&model.selected_model(role, config.category.as_deref())),
            |s| s.family,
        );
        if let Some(snapshot) = descriptions {
            snapshot.validate()?;
        }
        let registry = crate::agent_loop::tool_catalog::description_registry(&shared.executor);
        let (descriptions, _) = descriptions
            .map(|s| s.project(&registry))
            .unwrap_or_default();
        let effective = crate::agent_loop::tool_catalog::compose(
            raw,
            &policy,
            crate::agent_loop::tool_catalog::CatalogOptions {
                descriptions: Some(&descriptions),
                skills: shared.skills.is_some(),
                child: parent.is_some(),
                web: self.web_tools_in_catalog(Some(input)),
                artifacts: self.artifact_pages().is_some(),
                run_js: self.run_js_in_catalog(Some(input), role, config.category.as_deref()),
                run_js_settings: &settings,
                family,
                candidate_send: crate::agent_loop::tool_catalog::candidate_send_class(
                    role,
                    parent.is_none(),
                    Some(config),
                ),
                image_targets,
            },
        );
        let effective = request_tools_preview(
            model.as_ref(),
            run,
            role,
            config.category.as_deref(),
            config.purpose.setup_binding().is_some(),
            effective,
            validated_edit,
            video_history,
            (input.protocol, &input.request.model),
        )?;
        let catalog = self.validated_restart_builtin_catalog(&shared.executor, &effective)?;
        let mut candidate = input.clone();
        candidate.request.tools = effective;
        Ok((candidate, catalog, policy_fingerprint(&policy)?))
    }
    pub fn persist_restart_tool_snapshot(
        &self,
        session: &mut RestartCaptureSession,
        run: RunId,
        catalog: &[providers::ToolSpec],
        permissions_fingerprint: &str,
    ) -> Result<(), RuntimeError> {
        let _retention_admission = self.retention_run_admission(run);
        self.deny_deleted_run(&run.to_string()).map_err(error)?;
        self.validate_capture_session(session)?;
        let id = session.restart_id.as_str();
        if self.shared.active_restart_capture.get().map(String::as_str) != Some(id) {
            return Err(error("tool snapshot requires current capture"));
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        let tx = store
            .with_database(|db| db.restart_transaction(id))
            .map_err(error)?
            .ok_or_else(|| error("missing capture"))?;
        let member = tx
            .expected
            .iter()
            .find(|m| m.run_id == run.to_string())
            .ok_or_else(|| error("capture member missing"))?;
        let row = store
            .with_database(|db| db.resume_intent(&run.to_string()))
            .map_err(error)?
            .ok_or_else(|| error("capture intent missing"))?;
        let intent = crate::quiesce::ResumeIntent::decode(row).map_err(error)?;
        if intent.incarnation != member.incarnation {
            return Err(error("capture tool incarnation mismatch"));
        }
        let input = intent
            .provider_input
            .ok_or_else(|| error("capture has no provider input"))?;
        let snapshot = tool_snapshot(&input, catalog, permissions_fingerprint)?;
        let result = store.handle.mutate_restart(
            id.into(),
            Some(tx.revision),
            RestartMutation::CaptureTools {
                run_id: run.to_string(),
                incarnation: member.incarnation.clone(),
                snapshot: snapshot.clone(),
            },
        );
        if store
            .with_database(|db| db.restart_tool_snapshot(id, &run.to_string(), &member.incarnation))
            .map_err(error)?
            .as_ref()
            != Some(&snapshot)
        {
            return Err(result
                .err()
                .map(error)
                .unwrap_or_else(|| error("tool capture readback mismatch")));
        }
        session.revision = store
            .with_database(|db| db.restart_transaction(id))
            .map_err(error)?
            .ok_or_else(|| error("capture missing"))?
            .revision;
        Ok(())
    }
    /// Compare exact saved provider input and the candidate input, never reconstructed
    /// history. Current authority supplies the non-wire permissions fingerprint.
    pub fn prepare_restart_tool_evidence(
        &self,
        run: RunId,
        incarnation: &str,
        new: &crate::quiesce::ProviderInput,
        new_catalog: &[providers::ToolSpec],
        permissions_fingerprint: &str,
    ) -> Result<RestartToolsEvidence, RuntimeError> {
        let tx = self.read_adopted_recovery(false)?;
        let old_input = self.captured_provider_input(&tx, run, incarnation)?;
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        let old = store
            .with_database(|db| {
                db.restart_tool_snapshot(&tx.metadata.restart_id, &run.to_string(), incarnation)
            })
            .map_err(error)?
            .ok_or_else(|| error("no predecessor tool snapshot"))?;
        let old_wire = predecessor_wire_snapshot(old.clone(), &old_input)?;
        let role = store
            .with_database(|db| db.resume_intent(&run.to_string()))
            .map_err(error)?
            .ok_or_else(|| error("tool intent missing"))?;
        let role = crate::quiesce::ResumeIntent::decode(role)
            .map_err(error)?
            .role;
        let role = Role::from_name(&role).map_err(error)?;
        let withheld = role.withheld_common_tools();
        RestartToolsEvidence::compare_with_role_grants(
            run.to_string(),
            incarnation.into(),
            tx.metadata.old_build,
            tx.adopted_build
                .ok_or_else(|| error("missing adopted build"))?,
            old,
            old_wire,
            wire_tool_snapshot(new, new_catalog, permissions_fingerprint)?,
            &withheld,
            &crate::policy::reminder_grants(role),
        )
        .map_err(error)
    }
    fn captured_provider_input(
        &self,
        tx: &RestartTransaction,
        run: RunId,
        incarnation: &str,
    ) -> Result<crate::quiesce::ProviderInput, RuntimeError> {
        if !tx
            .expected
            .iter()
            .any(|m| m.run_id == run.to_string() && m.incarnation == incarnation)
        {
            return Err(error("tool capture incarnation mismatch"));
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        if !store
            .with_database(|db| {
                db.restart_tool_member_eligible(
                    &tx.metadata.restart_id,
                    &run.to_string(),
                    incarnation,
                )
            })
            .map_err(error)?
        {
            return Err(error("tool capture not eligible"));
        }
        let intent = store
            .with_database(|db| db.resume_intent(&run.to_string()))
            .map_err(error)?
            .ok_or_else(|| error("tool intent missing"))?;
        if intent.incarnation != incarnation {
            return Err(error("tool intent incarnation changed"));
        }
        let intent = crate::quiesce::ResumeIntent::decode(intent).map_err(error)?;
        if !intent.active || intent.stop_reason.is_some() {
            return Err(error("tool intent stopped"));
        }
        intent
            .provider_input
            .ok_or_else(|| error("no captured provider input"))
    }
    /// Returns no new capability after consumption, including unknown-ACK retries.
    /// A failed/unknown consumption never grants a speculative boundary. Only a cold
    /// adoption grants one: without it, evidence asking for a boundary is refused
    /// before anything is recorded.
    pub fn consume_restart_tool_boundary(
        &self,
        evidence: RestartToolsEvidence,
        new: crate::quiesce::ProviderInput,
    ) -> Result<Option<PlannedToolSchemaBoundary>, RuntimeError> {
        let cold = self.shared.cold_adoption.get();
        if evidence.boundary && cold.is_none() {
            return Err(error("only a cold adoption grants a tool-schema boundary"));
        }
        let tx = self.read_adopted_recovery(false)?;
        let run = evidence.run_id.parse::<RunId>().map_err(error)?;
        let old = self.captured_provider_input(&tx, run, &evidence.incarnation)?;
        let mut expected = old.clone();
        expected.request.tools = new.request.tools.clone();
        let old_wire = predecessor_wire_snapshot(evidence.old.clone(), &old)?;
        if expected != new
            || old_wire != evidence.old_wire
            || snapshot_tool_values(new.protocol, &new.request.tools)? != evidence.new.effective
        {
            return Err(error("tool boundary changes more than tools"));
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| error("no run store"))?;
        let id = tx.metadata.restart_id.clone();
        if let Some((saved, consumed)) = store
            .with_database(|db| {
                db.restart_tools_evidence(&id, &evidence.run_id, &evidence.incarnation)
            })
            .map_err(error)?
        {
            if saved != evidence {
                return Err(error("tool comparison changed"));
            }
            if consumed {
                return Ok(None);
            }
        } else {
            store
                .handle
                .mutate_restart(
                    id.clone(),
                    Some(tx.revision),
                    RestartMutation::Tools(Box::new(evidence.clone())),
                )
                .map_err(error)?;
        }
        let Some(cold) = cold.filter(|_| evidence.boundary) else {
            return Ok(None);
        };
        let tx = self.read_adopted_recovery(false)?;
        let consumed = providers::sdk_boundary::RestartFact {
            old_build: Some(evidence.old_build.clone()),
            new_build: Some(evidence.new_build.clone()),
            old_catalog: Some(evidence.old_catalog_fingerprint.clone()),
            new_catalog: Some(evidence.new_catalog_fingerprint.clone()),
            old_effective: Some(
                providers::provider::claude_agent_sdk::effective_catalog_digest(&old.request.tools),
            ),
            new_effective: Some(
                providers::provider::claude_agent_sdk::effective_catalog_digest(&new.request.tools),
            ),
        };
        let mutation = RestartMutation::ConsumeColdTools {
            run_id: evidence.run_id,
            incarnation: evidence.incarnation,
            boot: cold.boot.storage_evidence().clone(),
            seal_revision: cold.seal.revision(),
            seal_digest: cold.seal.digest().into(),
        };
        store
            .handle
            .mutate_restart(id, Some(tx.revision), mutation)
            .map_err(error)?;
        // The restored run's first request is the one tool-schema boundary this evidence allows.
        self.shared
            .handoff_tool_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(run, consumed);
        Ok(Some(PlannedToolSchemaBoundary { old, new }))
    }
}
fn error(e: impl ToString) -> RuntimeError {
    crate::quiesce::runtime::error(e)
}

pub(super) fn tool_snapshot(
    input: &crate::quiesce::ProviderInput,
    catalog: &[providers::ToolSpec],
    permissions: &str,
) -> Result<ToolSnapshot, RuntimeError> {
    let mut stable = input.clone();
    stable.request.tools.clear();
    Ok(ToolSnapshot {
        effective: raw_tool_values(&input.request.tools)?,
        builtins: raw_tool_values(catalog)?,
        stable_context: restart_digest(&(stable, permissions)).map_err(error)?,
    })
}

pub(super) fn wire_tool_snapshot(
    input: &crate::quiesce::ProviderInput,
    catalog: &[providers::ToolSpec],
    permissions: &str,
) -> Result<ToolSnapshot, RuntimeError> {
    let stable = tool_snapshot(input, catalog, permissions)?.stable_context;
    wire_tool_snapshot_of(input.protocol, &input.request.tools, catalog, stable)
}

/// The snapshot of the tools a request carries, as the provider wire shows them, for the
/// compiled `catalog` and the digest of everything else the comparison holds equal.
pub(super) fn wire_tool_snapshot_of(
    protocol: model::ApiProtocol,
    tools: &[providers::ToolSpec],
    catalog: &[providers::ToolSpec],
    stable_context: String,
) -> Result<ToolSnapshot, RuntimeError> {
    Ok(ToolSnapshot {
        effective: snapshot_tool_values(protocol, tools)?,
        builtins: snapshot_builtin_values(
            protocol,
            tools,
            snapshot_tool_values(protocol, catalog)?,
        )?,
        stable_context,
    })
}

pub(super) fn predecessor_wire_snapshot(
    snapshot: ToolSnapshot,
    input: &crate::quiesce::ProviderInput,
) -> Result<ToolSnapshot, RuntimeError> {
    predecessor_wire_snapshot_of(snapshot, input.protocol, &input.request.tools)
}

/// A predecessor's saved snapshot projected to the provider wire, for the `tools` it was sent.
pub(super) fn predecessor_wire_snapshot_of(
    mut snapshot: ToolSnapshot,
    protocol: model::ApiProtocol,
    tools: &[providers::ToolSpec],
) -> Result<ToolSnapshot, RuntimeError> {
    if raw_tool_values(tools)? != snapshot.effective {
        return Err(error("predecessor tool snapshot mismatch"));
    }
    snapshot.effective = snapshot_tool_values(protocol, tools)?;
    snapshot.builtins = normalize_snapshot_tool_values(protocol, snapshot.builtins)?;
    snapshot.builtins = snapshot_builtin_values(protocol, tools, snapshot.builtins)?;
    Ok(snapshot)
}

/// The tools the next request of a run carries, from its authorized and composed `effective`
/// tools: the edit interface the run's model selects (`validated_edit` when one was already
/// validated) and the video declaration exactly when the run's next ordinary request has it. Only
/// the provider-visible tools are compared, never the wider authorized catalog.
#[allow(clippy::too_many_arguments)]
pub(crate) fn request_tools_preview(
    model: &dyn crate::AgentModel,
    run: RunId,
    role: Role,
    category: Option<&str>,
    setup: bool,
    effective: Vec<providers::ToolSpec>,
    validated_edit: Option<config::EditToolConfig>,
    video_history: providers::message::video::HistoryVideo,
    (protocol, request_model): (model::ApiProtocol, &str),
) -> Result<Vec<providers::ToolSpec>, RuntimeError> {
    let effective = if setup {
        // Setup has no editing interface and may have no Worker route.
        // Recovery already validated its explicit model against the wire.
        effective
    } else {
        match validated_edit {
            Some(edit) => crate::edit_tools::narrow(&effective, edit),
            None => {
                crate::edit_tools::preview(model, &run.to_string(), role, category, &effective)?
            }
        }
    };
    // The request the restored run sends next carries the declaration exactly when the
    // run's next ordinary request would: its member reads video, its history is
    // eligible and `read` is among its tools.
    let mut effective = effective;
    if video_history == providers::message::video::HistoryVideo::Eligible
        && crate::compose::video::member_reads_video(protocol, request_model)
        && effective.iter().any(|tool| tool.name == "read")
    {
        effective.push(providers::message::video::declaration());
    }
    Ok(effective)
}

fn raw_tool_values(tools: &[providers::ToolSpec]) -> Result<Vec<serde_json::Value>, RuntimeError> {
    tools
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()
        .map_err(error)
}

/// The definition compared across a restart. The Codex mark and the description
/// provenance are internal and never part of it. A marked Codex function tool is compared
/// as its top-level wire form, so the schema change a build makes is what differs; every
/// other tool keeps the value it always had.
fn comparison_definition(
    protocol: model::ApiProtocol,
    tool: &providers::ToolSpec,
) -> Result<serde_json::Value, RuntimeError> {
    // The native video declaration is compared as the wire carries it, not as its marker.
    if providers::message::video::is_declaration(tool) {
        return Ok(providers::message::video::comparison_definition());
    }
    if matches!(
        protocol,
        model::ApiProtocol::OpenAiResponses | model::ApiProtocol::OpenAiCodexResponses
    ) && let Some(definition) =
        providers::wire::responses::apply_patch_wire_definition(tool).map_err(error)?
    {
        return Ok(definition);
    }
    let mut value = serde_json::to_value(tool).map_err(error)?;
    let object = value
        .as_object_mut()
        .expect("ToolSpec serializes as an object");
    object.remove("description_overridden");
    object.remove("codex_nullable_closed_v1");
    if protocol == model::ApiProtocol::OpenAiCodexResponses && tool.codex_nullable_closed_v1 {
        object.insert(
            "input_schema".into(),
            providers::wire::responses::project_closed_optionals(&tool.input_schema),
        );
    }
    Ok(value)
}

/// Whether two provider inputs would show the model different tools. Compared as restart
/// evidence is: an internal mark alone is no difference.
pub(crate) fn tools_differ_on_the_wire(
    before: &crate::quiesce::ProviderInput,
    after: &crate::quiesce::ProviderInput,
) -> bool {
    let values = |input: &crate::quiesce::ProviderInput| {
        snapshot_tool_values(input.protocol, &input.request.tools)
    };
    match (values(before), values(after)) {
        (Ok(before), Ok(after)) => before != after,
        _ => true,
    }
}

fn snapshot_tool_values(
    protocol: model::ApiProtocol,
    tools: &[providers::ToolSpec],
) -> Result<Vec<serde_json::Value>, RuntimeError> {
    tools
        .iter()
        .map(|tool| comparison_definition(protocol, tool))
        .collect()
}

fn normalize_snapshot_tool_values(
    protocol: model::ApiProtocol,
    values: Vec<serde_json::Value>,
) -> Result<Vec<serde_json::Value>, RuntimeError> {
    values
        .into_iter()
        .map(|mut value| {
            // The declaration is compared as the wire carries it, on every protocol.
            if value.get("input_schema").is_some()
                && let Ok(tool) = serde_json::from_value::<providers::ToolSpec>(value.clone())
                && providers::message::video::is_declaration(&tool)
            {
                return comparison_definition(protocol, &tool);
            }
            let responses = matches!(
                protocol,
                model::ApiProtocol::OpenAiResponses | model::ApiProtocol::OpenAiCodexResponses
            );
            // Before override provenance was stored, Responses always
            // substituted FREEFORM_DESCRIPTION for the canonical apply_patch
            // schema, even if the saved ToolSpec carried an override string.
            if responses && value.get("input_schema").is_some() {
                let mut tool: providers::ToolSpec = serde_json::from_value(value).map_err(error)?;
                tool.description_overridden = false;
                return comparison_definition(protocol, &tool);
            }
            if let Some(object) = value.as_object_mut() {
                object.remove("description_overridden");
                object.remove("codex_nullable_closed_v1");
            }
            Ok(value)
        })
        .collect()
}

fn snapshot_builtin_values(
    protocol: model::ApiProtocol,
    effective: &[providers::ToolSpec],
    mut builtins: Vec<serde_json::Value>,
) -> Result<Vec<serde_json::Value>, RuntimeError> {
    if !matches!(
        protocol,
        model::ApiProtocol::OpenAiResponses | model::ApiProtocol::OpenAiCodexResponses
    ) {
        return Ok(builtins);
    }

    for builtin in &mut builtins {
        if builtin.get("name").and_then(serde_json::Value::as_str)
            != Some(apply_patch::tool_contract::NAME)
        {
            continue;
        }
        let Some(tool) = effective
            .iter()
            .find(|tool| tool.name == apply_patch::tool_contract::NAME)
        else {
            continue;
        };
        if let Some(definition) =
            providers::wire::responses::apply_patch_wire_definition(tool).map_err(error)?
        {
            *builtin = definition;
        }
    }
    Ok(builtins)
}

// Role/build-derived tool grants are compared as ordered catalog evidence. The
// non-tool execution authority must remain identical across the handoff.
pub(super) fn policy_fingerprint(p: &crate::ExecutionPolicy) -> Result<String, RuntimeError> {
    restart_digest(&(
        &p.role_name,
        p.capabilities.can_delegate,
        p.escalation_approval,
        p.escalate_to_user_on_deny,
    ))
    .map_err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use providers::wire::responses::{ResponsesRequestOptions, to_wire_request};
    use providers::{ChatRequest, CodexModelCapabilities, ResponsesDialect, ToolSpec};

    #[test]
    fn sandbox_escalation_changes_are_not_a_tools_only_handoff() {
        use config::EscalationApproval::{Auto, Off};
        let original = crate::ExecutionPolicy::for_role(crate::Role::Worker)
            .with_escalation_approval(Auto)
            .with_escalate_to_user_on_deny(false);
        let fingerprint = policy_fingerprint(&original).unwrap();
        let mode = original.clone().with_escalation_approval(Off);
        let fallback = original.with_escalate_to_user_on_deny(true);
        assert_ne!(fingerprint, policy_fingerprint(&mode).unwrap());
        assert_ne!(fingerprint, policy_fingerprint(&fallback).unwrap());
    }

    struct Unused;
    #[async_trait::async_trait]
    impl crate::AgentModel for Unused {
        fn selected_model(&self, _: crate::Role, _: Option<&str>) -> String {
            "unused".into()
        }
        async fn complete(
            &self,
            _: &crate::AgentInvocationContext,
            _: crate::Role,
            _: &[providers::Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, crate::RuntimeError> {
            unreachable!("the fingerprint test makes no request")
        }
    }

    // Given: a thread pinned to a pair / When: only the global pair changes
    // Then: the pinned thread's authority, as the handoff compares it, is the same, while a
    // thread that follows the global pair and a change of the pin are seen
    #[test]
    fn a_handoff_compares_the_threads_effective_pair_not_the_global_one() {
        use config::EscalationApproval::{Auto, Off, Yolo};
        let bus = std::sync::Arc::new(event_bus::EventBus::new(8));
        let runtime = crate::AgentRuntime::new(
            bus.clone(),
            std::sync::Arc::new(crate::runtime::ToolExecutor::new(bus)),
            std::sync::Arc::new(Unused),
        );
        let fingerprint = |thread: Option<&str>| {
            policy_fingerprint(&runtime.execution_policy_for_thread(crate::Role::Worker, thread))
                .unwrap()
        };
        runtime.set_sandbox_escalation(Auto, false);
        runtime.set_thread_sandbox_review("pinned", Some((Off, false)));
        let pinned = fingerprint(Some("pinned"));
        let following = fingerprint(Some("following"));
        runtime.set_sandbox_escalation(Yolo, true);
        assert_eq!(pinned, fingerprint(Some("pinned")));
        assert_ne!(following, fingerprint(Some("following")));
        runtime.set_thread_sandbox_review("pinned", Some((Yolo, false)));
        assert_ne!(pinned, fingerprint(Some("pinned")));
    }

    fn sent(tool: &ToolSpec, lite: bool) -> serde_json::Value {
        let mut request: ChatRequest = serde_json::from_value(serde_json::json!({
            "model": "gpt-6-astra",
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
        }))
        .unwrap();
        request.tools = vec![tool.clone()];
        let wire = serde_json::to_value(to_wire_request(
            &request,
            &ResponsesRequestOptions {
                dialect: ResponsesDialect::Codex,
                prompt_cache_key: None,
                codex_model: Some(CodexModelCapabilities {
                    use_responses_lite: lite,
                    ..CodexModelCapabilities::default()
                }),
            },
        ))
        .unwrap();
        if lite {
            wire["input"][0]["tools"][0]["tools"][0].clone()
        } else {
            wire["tools"][0].clone()
        }
    }

    // Given: every tool of the current catalog, as the build before this change saved it
    // (no mark) and as this build saves it
    // When: the restart comparison, the top-level wire and the Lite wire are compared
    // Then: all three differ for exactly the same tools, so a restart sees a tool-schema
    // change exactly where the model would see one; other protocols never see the mark
    #[test]
    fn the_comparison_differs_exactly_where_both_codex_wires_differ() {
        let mut tools = crate::compiled_standard_tool_catalog();
        tools.extend(
            crate::META_OPS
                .iter()
                .map(|name| crate::meta::tool_spec(name)),
        );
        let codex = model::ApiProtocol::OpenAiCodexResponses;
        let mut changed = 0;
        for new in tools {
            let old = ToolSpec {
                codex_nullable_closed_v1: false,
                ..new.clone()
            };
            let compared = snapshot_tool_values(codex, std::slice::from_ref(&old)).unwrap()
                != snapshot_tool_values(codex, std::slice::from_ref(&new)).unwrap();
            let top_level = sent(&old, false) != sent(&new, false);
            let lite = sent(&old, true) != sent(&new, true);
            assert_eq!(compared, top_level, "{} top-level", new.name);
            assert_eq!(compared, lite, "{} lite", new.name);
            assert_eq!(compared, new.codex_nullable_closed_v1, "{}", new.name);
            changed += usize::from(compared);
            let saved = serde_json::to_value(&old).unwrap();
            assert_eq!(
                normalize_snapshot_tool_values(codex, vec![saved]).unwrap(),
                snapshot_tool_values(codex, std::slice::from_ref(&old)).unwrap(),
                "{} predecessor value",
                new.name
            );
            for protocol in [
                model::ApiProtocol::OpenAiResponses,
                model::ApiProtocol::AnthropicMessages,
                model::ApiProtocol::OpenAiCompletions,
            ] {
                assert_eq!(
                    snapshot_tool_values(protocol, std::slice::from_ref(&old)).unwrap(),
                    snapshot_tool_values(protocol, std::slice::from_ref(&new)).unwrap(),
                    "{} {protocol:?}",
                    new.name
                );
            }
        }
        assert!(changed > 20, "{changed} tools change");
    }

    // Given: the record the build before this change saved for a planned restart (its
    // ProviderInput and ToolSnapshot, tests/recovery_activation_cache/predecessor-codex-nullable-record.json)
    // When: this build reads it as the predecessor and compares it with its own catalog
    // Then: its raw snapshot is the one its tools serialize to, the absent mark reads as the old
    // wire, the stable context it hashed is the one this build hashes, and the catalog this
    // build marks is a tools-only boundary while an unmarked one is none
    #[test]
    fn a_record_the_previous_build_saved_is_read_as_the_old_wire() {
        use storage::recovery::restart::tools::{RestartToolsEvidence, ToolSnapshot};
        let record: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/recovery_activation_cache/predecessor-codex-nullable-record.json"
        ))
        .unwrap();
        let input: crate::quiesce::ProviderInput =
            serde_json::from_value(record["provider_input"].clone()).unwrap();
        let saved: ToolSnapshot = serde_json::from_value(record["snapshot"].clone()).unwrap();
        assert!(
            input
                .request
                .tools
                .iter()
                .all(|t| !t.codex_nullable_closed_v1)
        );
        assert!(
            saved
                .effective
                .iter()
                .all(|t| t.get("codex_nullable_closed_v1").is_none())
        );
        assert_eq!(
            tool_snapshot(&input, &input.request.tools, "fixture-permissions").unwrap(),
            saved,
            "this build computes what the previous build saved"
        );
        let old_wire = predecessor_wire_snapshot(saved.clone(), &input).unwrap();

        let mut current = crate::compiled_standard_tool_catalog();
        current.extend(
            crate::META_OPS
                .iter()
                .map(|name| crate::meta::tool_spec(name)),
        );
        let successor_tools = |marked: bool| -> Vec<ToolSpec> {
            input
                .request
                .tools
                .iter()
                .map(|old| {
                    let new = current.iter().find(|tool| tool.name == old.name).unwrap();
                    let mut tool = old.clone();
                    tool.codex_nullable_closed_v1 = marked && new.codex_nullable_closed_v1;
                    tool
                })
                .collect()
        };
        let evidence = |marked: bool| {
            let mut new_input = input.clone();
            new_input.request.tools = successor_tools(marked);
            let new =
                wire_tool_snapshot(&new_input, &new_input.request.tools, "fixture-permissions")
                    .unwrap();
            RestartToolsEvidence::compare_with_old_wire(
                "run-1".into(),
                "incarnation".into(),
                "old-build".into(),
                "new-build".into(),
                saved.clone(),
                old_wire.clone(),
                new,
                &Default::default(),
            )
            .unwrap()
        };
        let boundary = evidence(true);
        assert!(boundary.boundary);
        assert_eq!(boundary.old.stable_context, boundary.new.stable_context);
        assert!(!evidence(false).boundary);
    }

    fn snapshot(
        tools: &[ToolSpec],
        builtin_names: &[&str],
    ) -> storage::recovery::restart::tools::ToolSnapshot {
        let codex = model::ApiProtocol::OpenAiCodexResponses;
        let builtins: Vec<ToolSpec> = tools
            .iter()
            .filter(|tool| builtin_names.contains(&tool.name.as_str()))
            .cloned()
            .collect();
        storage::recovery::restart::tools::ToolSnapshot {
            effective: snapshot_tool_values(codex, tools).unwrap(),
            builtins: snapshot_tool_values(codex, &builtins).unwrap(),
            stable_context: "context".into(),
        }
    }

    fn spec(name: &str, schema: serde_json::Value) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: format!("{name} tool"),
            description_overridden: false,
            codex_nullable_closed_v1: false,
            input_schema: schema,
        }
    }

    // Given: a verified planned handoff whose effective tools hold a frozen external tool between
    // two build-owned ones, the predecessor unmarked and the successor marked
    // When: the tools are compared
    // Then: a build that changes no visible built-in schema is no boundary; one whose `delegate` is
    // now sent strict compatible is a built-in-only boundary, and the external tool keeps its
    // definition, order and place
    #[test]
    fn a_frozen_external_tool_never_takes_part_in_the_marked_schema_boundary() {
        use storage::recovery::restart::tools::RestartToolsEvidence;
        let external_schema = serde_json::json!({
            "type": "object",
            "properties": {"query": {"type": "string"}, "limit": {"type": "integer"}},
            "required": ["query"],
            "additionalProperties": false
        });
        let read = spec(
            "read",
            serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"], "additionalProperties": false}),
        );
        let delegate = spec(
            "delegate",
            serde_json::json!({"type": "object", "properties": {"prompt": {"type": "string"}, "review_of": {"type": "string"}}, "required": ["prompt"], "additionalProperties": false}),
        );
        let external = spec("mcp__docs__search", external_schema);
        let compare = |old: &[ToolSpec], new: &[ToolSpec]| {
            let builtin = ["delegate", "read"];
            let (old, new) = (snapshot(old, &builtin), snapshot(new, &builtin));
            RestartToolsEvidence::compare_with_old_wire(
                "run-1".into(),
                "incarnation".into(),
                "old-build".into(),
                "new-build".into(),
                old.clone(),
                old,
                new,
                &Default::default(),
            )
        };
        let marked = |tool: &ToolSpec| ToolSpec {
            codex_nullable_closed_v1: true,
            ..tool.clone()
        };
        // 1. Nothing visible changes: `delegate` has no property to promote in this catalog.
        let plain = spec(
            "delegate",
            serde_json::json!({"type": "object", "properties": {"prompt": {"type": "string"}}, "required": ["prompt"], "additionalProperties": false}),
        );
        let old = [plain.clone(), external.clone(), read.clone()];
        let new = [plain.clone(), external.clone(), read.clone()];
        assert!(!compare(&old, &new).unwrap().boundary);
        // 2. `delegate` takes the marked form; the external tool is exactly where it was.
        let old = [delegate.clone(), external.clone(), read.clone()];
        let new = [marked(&delegate), external.clone(), read.clone()];
        let evidence = compare(&old, &new).unwrap();
        assert!(evidence.boundary);
        assert_eq!(evidence.old_wire.effective[1], evidence.new.effective[1]);
        assert_eq!(evidence.new.effective[1]["name"], "mcp__docs__search");
        assert_eq!(
            evidence.new.effective[1]["input_schema"], external.input_schema,
            "an external tool is never projected"
        );
        assert_ne!(evidence.old_wire.effective[0], evidence.new.effective[0]);
        assert_eq!(evidence.old_wire.effective[2], evidence.new.effective[2]);
        // 3. The external tool moves or changes: that is refused, not explained by the mark.
        let moved = [external.clone(), marked(&delegate), read.clone()];
        assert!(compare(&old, &moved).is_err());
        let changed = ToolSpec {
            description: "changed".into(),
            ..external
        };
        let new = [marked(&delegate), changed, read];
        assert!(compare(&old, &new).is_err());
    }
}
