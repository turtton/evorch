use super::*;
use crate::quiesce::{ResumeIntent, SnapshotAdmission, StopProof, StopReason};
use crate::restore::{RestoredState, RunRestoreDescriptor};
use crate::sdk_entry::{Settlement, Wake};
use crate::{CorruptContextError, RunRestoreFailure, RunStore};
use child_renewal::{ChildContinuation, ChildEntry, followup_cancelled};
use providers::sdk_boundary::StopPoint;

mod registration;
#[cfg(test)]
pub(super) mod tests;

mod authorization;

impl AgentRuntime {
    // Read phase and incarnation from the same registered entry under runs;
    // a closed mailbox alone is not evidence that finalization has published.
    pub(super) fn retry_published_retirement(
        &self,
        run: RunId,
        entry: Option<&RunEntry>,
        store: &RunStore,
    ) -> Result<(), crate::quiesce::AdmissionError> {
        if let Some(entry) = entry
            && entry.archived_waiting.is_none()
            && matches!(
                *entry.phase_rx.borrow(),
                AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
            )
        {
            self.shared.quiesce.retry_terminal_retirement(
                run,
                &entry.execution.publication().incarnation(),
                store,
            )?;
        }
        Ok(())
    }

    pub(super) fn restore_and_deliver(
        &self,
        sender: RunId,
        proof: Option<&cancellation::PublicationToken>,
        recipient: RunId,
        message: AgentMessage,
    ) -> Result<MessageDelivery, RuntimeError> {
        self.restore_queued_and_deliver(
            sender,
            recipient,
            crate::mailbox::QueuedMessage::explicit(message),
            proof,
        )
        .map(|delivery| delivery.expect("explicit messages cannot be observed completions"))
    }

    /// None means an in-flight automatic notice was acknowledged before commit.
    /// Keep its receipt even while waiting for restore_gate or reading storage.
    /// `proof` is the fence of the sender's execution when the sender's own `send` tool carries
    /// the message, and None for every other delivery.
    pub(super) fn restore_queued_and_deliver(
        &self,
        sender: RunId,
        recipient: RunId,
        mut queued: crate::mailbox::QueuedMessage,
        proof: Option<&cancellation::PublicationToken>,
    ) -> Result<Option<MessageDelivery>, RuntimeError> {
        let _dispatch = self.dispatch_registration_guard()?;
        let fail = |reason| RuntimeError::RunRestoreFailed {
            run_id: recipient.to_string(),
            reason,
        };
        self.deny_deleted_run(&recipient.to_string())
            .map_err(|deleted| fail(RunRestoreFailure::ThreadDeleted(deleted)))?;
        // Serialize snapshot reads through registration; never acquire this gate under runs.
        let _restore_guard = self.shared.run_store.get().map(|store| {
            store
                .restore_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        self.ensure_no_saved_compaction(recipient)?;
        let mut live_retry_available = true;
        loop {
            let previous = {
                let runs = lock_runs(&self.shared.runs);
                if queued.observed() {
                    return Ok(None);
                }
                if let Some(entry) = runs.get(&recipient) {
                    if is_live(entry) {
                        drop(runs);
                        self.validate_run_mutation(recipient)?;
                        let result =
                            self.try_live_queued_delivery(sender, recipient, queued.clone());
                        match result {
                            Err(RuntimeError::RunTerminated { .. }) if live_retry_available => {
                                live_retry_available = false;
                                continue;
                            }
                            result => return result,
                        }
                    }
                    self.authorize_restore(
                        &runs,
                        sender,
                        (recipient, entry.parent),
                        &queued.message,
                    )?;
                    // A subagent's report to its finished parent is never lost:
                    // it is held until the parent continues, and while the
                    // operator's stop holds the parent is not woken for it.
                    let from_child =
                        runs.get(&sender).and_then(|sender| sender.parent) == Some(recipient);
                    (Some(Arc::clone(&entry.mailbox)), from_child)
                } else {
                    (None, false)
                }
            };
            let (previous, from_child) = previous;
            if previous.is_some() {
                // Authorization above is established before a first-detection
                // revocation; the replay gate takes precedence over Stop's
                // ordinary held-report/renewal exceptions.
                self.ensure_replay_allowed(recipient)?;
                let refusal = self
                    .continuation_refusal(recipient, lock_runs(&self.shared.runs).get(&recipient));
                match refusal {
                    Some(RunRestoreFailure::StoppedByOperator) if from_child => {
                        return self.hold_queued_for_parent(sender, recipient, queued);
                    }
                    Some(reason) => return Err(fail(reason)),
                    None => {}
                }
            }
            let store = match self.shared.run_store.get() {
                Some(store) => store,
                None if from_child => {
                    return self.hold_queued_for_parent(sender, recipient, queued);
                }
                None if previous.is_some() => {
                    return Err(fail(RunRestoreFailure::StorageNotConfigured));
                }
                None => return Err(unknown_run(recipient)),
            };
            let identity = store.restore_parent(recipient).map_err(|error| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::parent_read(error),
                ))
            })?;
            let Some(parent_id) = identity else {
                let known = previous.is_some()
                    || !store
                        .ledger_entries(recipient)
                        .map_err(|error| {
                            fail(RunRestoreFailure::CorruptContext(
                                CorruptContextError::ledger_read(error),
                            ))
                        })?
                        .is_empty();
                return Err(if known {
                    fail(RunRestoreFailure::MissingContext)
                } else {
                    unknown_run(recipient)
                });
            };
            let parent = parent_id
                .as_deref()
                .map(|id| {
                    id.parse::<RunId>().map_err(|error| {
                        fail(RunRestoreFailure::CorruptContext(
                            CorruptContextError::parent_run_id(error),
                        ))
                    })
                })
                .transpose()?;
            if previous.is_none() {
                self.authorize_restore(
                    &lock_runs(&self.shared.runs),
                    sender,
                    (recipient, parent),
                    &queued.message,
                )?;
                self.ensure_replay_allowed(recipient)?;
            }
            // Optional ancestry is read before runs is held; bind it to the exact parent ID.
            let durable_parent = parent
                .filter(|parent| !lock_runs(&self.shared.runs).contains_key(parent))
                .and_then(|parent| {
                    store
                        .restore_parent(parent)
                        .ok()
                        .flatten()
                        .and_then(|grandparent| match grandparent {
                            None => Some((parent, false)),
                            Some(id) if id.parse::<RunId>().is_ok() => Some((parent, true)),
                            _ => None,
                        })
                });
            let bundle = store
                .restore_bundle(recipient)
                .map_err(|error| {
                    fail(RunRestoreFailure::CorruptContext(
                        CorruptContextError::snapshot_bundle_read(error),
                    ))
                })?
                .ok_or_else(|| fail(RunRestoreFailure::MissingContext))?;
            let mut record = bundle.record.clone();
            let mut descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json)
                .map_err(|error| fail(RunRestoreFailure::from_descriptor_decode(error)))?;
            if descriptor.parent_run_id != parent || descriptor.role != record.role {
                return Err(fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::descriptor_identity(),
                )));
            }
            let role = Role::from_name(&descriptor.role)
                .map_err(|error| fail(RunRestoreFailure::UnsupportedConfig(error.to_string())))?;
            self.reject_nested_orchestrator(&record, &descriptor)?;
            let entry = self.child_entry((parent, sender), from_child, &queued, proof);
            // Owner-free current and ownership-only legacy snapshots follow the
            // same disk path. Never rebuild root authority from the recipe.
            let (mut restored, finished_basis, judged) =
                match self.renew_child(&bundle, &descriptor, entry) {
                    Ok(restored) => restored,
                    Err(_) if from_child => {
                        return self.hold_queued_for_parent(sender, recipient, queued);
                    }
                    Err(error) => return Err(error),
                };
            let held_retry = self.sdk_held_retry(&bundle.record, &descriptor, entry, judged);
            // The stop evidence of an SDK child saved mid-run is read under the run's stop gate,
            // held until the restored run is admitted and registered, so that nothing rewrites
            // the intent it comes from in between (restore gate, then stop gate, as for a root).
            let stop_gate = self.child_stop_gate(recipient, judged);
            let mut stop_guard = lock_child_gate(stop_gate.as_deref());
            // The incarnation of the intent that proves the batch unreturned: the admission
            // replaces that one and no other. With nothing proven there is none to replace.
            let mut evidence = None;
            if stop_guard.is_some() {
                restored.sdk_wake = Wake::ParentSend;
                let (settlement, incarnation) =
                    self.child_stop_evidence(store, recipient, &bundle.record);
                // With nothing proven, only a history that ends in a batch has one to summarize.
                restored.sdk_safe_stop =
                    match crate::sdk_entry::check_entry(Wake::ParentSend, settlement) {
                        Ok(StopPoint::ToolsApplied) => Some(StopPoint::ToolsApplied),
                        Ok(unproven)
                            if crate::sdk_boundary::last_batch_calls(&restored.messages)
                                .is_some() =>
                        {
                            Some(unproven)
                        }
                        _ => None,
                    };
                if restored.sdk_safe_stop == Some(StopPoint::ToolsApplied) {
                    evidence = incarnation;
                }
            } else if held_retry {
                restored.sdk_wake = Wake::ParentSend;
            }
            // Every refusal that can be judged now is judged before the continuation is marked.
            if finished_basis.is_some()
                && let Some(parent) = parent
            {
                self.refuse_unfit_finished_child(parent, recipient, store)
                    .map_err(fail)?;
            }
            if previous.is_none() {
                restored.saved_children = self.prepare_saved_children(store, recipient)?;
            }
            // E-in2: a saved history that ends in an SDK rejection that was not continued is
            // refused below, after the checks that already come first. Nothing is reserved for it.
            let rejected = crate::sdk_rejection::pending(
                &restored.messages,
                crate::sdk_rejection::Extent::Whole,
            );
            if !rejected {
                self.reserve_restored_shell_handles(recipient, &restored)?;
            }
            if let Some(basis) = finished_basis {
                restored.sdk_finished = Some(self.plan_finished_child(
                    basis,
                    &bundle.record,
                    &descriptor,
                    &restored,
                    rejected,
                    &mut queued.message,
                )?);
            }
            // A child's record of a refused first SDK request is used up by the admission of
            // the continuation it allowed, as a root's is.
            if parent.is_some() {
                descriptor.sdk_unsent_first = None;
            }
            descriptor.restorable = false;
            descriptor.non_restorable_reason = Some("snapshot_consumed".into());
            record.restorable = false;
            record.config_json = serde_json::to_string(&descriptor).map_err(|error| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::descriptor_encode(error),
                ))
            })?;
            let config = RunConfig {
                name: descriptor.name,
                lane_scope: descriptor.lane_scope,
                spawn_credits: descriptor.spawn_credits.clone(),
                interactive: descriptor.interactive,
                keep_alive: descriptor.keep_alive,
                category: descriptor.category,
                review_basis: descriptor.review_basis,
                planner_scratch: descriptor.planner_scratch,
                load_skills: descriptor.load_skills,
                model_preference: descriptor.model_preference,
                project_root: descriptor.project_root,
                ..RunConfig::default()
            };
            #[cfg(test)]
            {
                let execution = match self.execution_snapshot(recipient) {
                    Ok(execution) => Ok(execution),
                    Err(_) => self.execution_snapshot(sender),
                };
                if let Ok(execution) = execution {
                    self.execution_hook(HookPoint::RestoreMessagePrepared, &execution);
                }
            }
            let scratch_key = self.restored_scratch_publication_key(recipient, parent);
            let route_model = self.shared.model_for(&config);
            let mut intents = self
                .shared
                .spawn_intents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut admissions = self
                .shared
                .admissions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut runs = lock_runs(&self.shared.runs);
            // Linearize observation against snapshot consumption and registration.
            if queued.observed() {
                return Ok(None);
            }
            // A complete intervening restore may already be terminal: phase alone is not a generation check.
            match (previous.as_ref(), runs.get(&recipient)) {
                (_, Some(entry)) if is_live(entry) => {
                    drop(runs);
                    drop(admissions);
                    drop(intents);
                    drop(stop_guard.take());
                    self.validate_run_mutation(recipient)?;
                    let result = self.try_live_queued_delivery(sender, recipient, queued.clone());
                    match result {
                        Err(RuntimeError::RunTerminated { .. }) if live_retry_available => {
                            live_retry_available = false;
                            continue;
                        }
                        result => return result,
                    }
                }
                (Some(old), Some(entry)) if Arc::ptr_eq(old, &entry.mailbox) => {}
                (None, None) => {}
                _ => continue,
            }
            let parent = runs.get(&recipient).map_or(parent, |entry| entry.parent);
            self.authorize_restore(&runs, sender, (recipient, parent), &queued.message)?;
            if let Some(reason) = self.continuation_refusal(recipient, runs.get(&recipient)) {
                return Err(fail(reason));
            }
            if rejected {
                return Err(fail(RunRestoreFailure::UnsupportedConfig(
                    crate::sdk_rejection::CONTINUATION_REFUSED.into(),
                )));
            }
            if finished_basis.is_some()
                && let Some(token) = proof
            {
                Self::recheck_finished_child(
                    (sender, token),
                    recipient,
                    &intents,
                    &admissions,
                    &runs,
                )?;
            }
            // The parent's send starts a summary of the batch, with or without evidence.
            let summarizes = restored.sdk_safe_stop.is_some();
            Self::recheck_parent_send_wake(
                &mut restored,
                summarizes,
                (sender, proof),
                &intents,
                &admissions,
                &runs,
            )?;
            restored.saved_children.fence(&intents, &admissions);
            route_model.restore_route_pins(&recipient.to_string(), &descriptor.route_pins);
            let execution = Self::prepare_restored_execution(recipient, parent, &intents)?;
            // The writer only upserts the already-read record; no storage read holds runs.
            let expected = restored.snapshot_revision.get().ok_or_else(|| {
                fail(RunRestoreFailure::SnapshotConsumeFailed(
                    "snapshot revision is unknown".into(),
                ))
            })?;
            let write = restored
                .provenance
                .write(record.clone(), expected)
                .map_err(|error| {
                    fail(RunRestoreFailure::SnapshotConsumeFailed(error.to_string()))
                })?;
            self.retry_published_retirement(recipient, runs.get(&recipient), store)
                .map_err(|error| {
                    fail(RunRestoreFailure::SnapshotConsumeFailed(error.to_string()))
                })?;
            let tools_applied = std::cell::Cell::new(false);
            let (_, saved) = self
                .admit_intent_with_snapshot(
                    recipient,
                    execution.publication().incarnation(),
                    parent,
                    role,
                    &queued.message.content,
                    &config,
                    false,
                    false,
                    Some(SnapshotAdmission {
                        write: &write,
                        predecessor: evidence,
                        stop_proof: Some(StopProof {
                            record: &bundle.record,
                            tools_applied: &tools_applied,
                        }),
                    }),
                )
                .map_err(|error| {
                    fail(RunRestoreFailure::SnapshotConsumeFailed(error.to_string()))
                })?;
            let saved = saved.expect("atomic restore admission returns a snapshot receipt");
            restored.snapshot_revision.commit(saved.snapshot_revision);
            restored.sdk_stop_proven = tools_applied.get();
            Self::install_restored_execution(
                recipient,
                parent,
                &mut intents,
                &mut admissions,
                &execution,
            );
            self.shared.run_ids.observe(recipient);
            if restored.sdk_finished.is_none() {
                queued.message.message_id = self.next_message_id();
            }
            restored.trigger = Some(queued.clone());
            let question_notice = queued.question_notice().cloned();
            self.register_restored(
                &mut runs,
                scratch_key,
                &intents,
                execution,
                (recipient, parent, role, config, sender),
                restored,
                &queued.message,
                durable_parent,
                true,
            )?;
            if let Some(notice) = question_notice {
                notice.observe();
            }
            return Ok(Some((
                queued.message.message_id.clone(),
                queued.message,
                DeliveryDisposition::Restored,
            )));
        }
    }
    /// Keep a subagent's message for its finished parent and wake the parent.
    /// A parent that came back meanwhile receives it directly.
    fn hold_queued_for_parent(
        &self,
        sender: RunId,
        recipient: RunId,
        mut queued: crate::mailbox::QueuedMessage,
    ) -> Result<Option<MessageDelivery>, RuntimeError> {
        let runs = lock_runs(&self.shared.runs);
        if queued.observed() {
            return Ok(None);
        }
        if runs.get(&recipient).is_some_and(is_live) {
            drop(runs);
            return self.try_live_queued_delivery(sender, recipient, queued);
        }
        queued.message.message_id = self.next_message_id();
        self.hold_queued_message(recipient, queued.clone());
        drop(runs);
        self.schedule_wake(recipient);
        Ok(Some((
            queued.message.message_id.clone(),
            queued.message,
            DeliveryDisposition::Held,
        )))
    }
}

/// Holds the gate of [`AgentRuntime::child_stop_gate`], if it gave one.
fn lock_child_gate(gate: Option<&std::sync::Mutex<()>>) -> Option<std::sync::MutexGuard<'_, ()>> {
    gate.map(|gate| {
        gate.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    })
}

impl AgentRuntime {
    /// The run's stop gate, which only the restore of an SDK child saved mid-run takes.
    fn child_stop_gate(
        &self,
        child: RunId,
        judged: ChildContinuation,
    ) -> Option<std::sync::Arc<std::sync::Mutex<()>>> {
        (judged == ChildContinuation::SdkCheckpoint).then(|| self.stop_restore_gate(child))
    }

    /// Judged again under the locks of the admission: the parent's send gave the restored run its
    /// wake, and a parent that is not that execution any more admits no summary by it. When the
    /// send would start one (`summarizes`) it is refused; otherwise the wake is dropped.
    fn recheck_parent_send_wake(
        restored: &mut RestoredState,
        summarizes: bool,
        (parent, proof): (RunId, Option<&cancellation::PublicationToken>),
        intents: &HashMap<RunId, cancellation::SpawnIntent>,
        admissions: &HashMap<RunId, admission::Admission>,
        runs: &HashMap<RunId, RunEntry>,
    ) -> Result<(), RuntimeError> {
        if restored.sdk_wake == Wake::ParentSend
            && let Some(token) = proof
            && !Self::parent_execution_current(parent, token, intents, admissions, runs)
        {
            if summarizes {
                return Err(RuntimeError::RunTerminated {
                    run_id: parent.to_string(),
                });
            }
            restored.sdk_wake = Wake::Other;
        }
        Ok(())
    }

    /// What the restart intent of the child saved mid-run proves of its saved `record`, with the
    /// incarnation of that intent. An intent that cannot be read proves nothing. The caller holds
    /// the restore gate and the run's stop gate.
    fn child_stop_evidence(
        &self,
        store: &RunStore,
        child: RunId,
        record: &storage::RunContextRecord,
    ) -> (Settlement, Option<String>) {
        match self.shared.quiesce.stop_evidence(child, store) {
            Ok(Some(intent)) => (
                crate::sdk_entry::settlement(&intent, record, false),
                Some(intent.incarnation),
            ),
            Ok(None) => (Settlement::Unproven, None),
            Err(reason) => {
                tracing::warn!(%child, %reason, "the stop evidence of the restored run cannot be read");
                (Settlement::Unproven, None)
            }
        }
    }

    fn next_message_id(&self) -> String {
        format!(
            "msg-{}",
            self.shared.next_message_id.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// Only the parent's own send, never a notice or a report it forwards, may continue a child
    /// whose SDK session ended with it.
    fn child_entry(
        &self,
        (parent, sender): (Option<RunId>, RunId),
        from_child: bool,
        queued: &crate::mailbox::QueuedMessage,
        proof: Option<&cancellation::PublicationToken>,
    ) -> ChildEntry {
        let parent_send = !from_child
            && parent == Some(sender)
            && matches!(
                queued.origin,
                crate::mailbox::completion::MessageOrigin::Explicit
            )
            && queued.message.sender_run_id == sender.to_string()
            && proof.is_some_and(|token| self.parent_is_current(sender, token));
        if parent_send {
            ChildEntry::ParentSend
        } else {
            ChildEntry::Other
        }
    }

    /// Marks the continuation of the finished child by `message` and plans its host summary: the
    /// last step that may refuse before the admission.
    fn plan_finished_child(
        &self,
        basis: crate::sdk_finished::Basis,
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        restored: &RestoredState,
        rejected: bool,
        message: &mut AgentMessage,
    ) -> Result<crate::sdk_finished::FinishedPlan, RuntimeError> {
        let fail = |reason| RuntimeError::RunRestoreFailed {
            run_id: record.run_id.clone(),
            reason,
        };
        if rejected {
            return Err(fail(RunRestoreFailure::UnsupportedConfig(
                crate::sdk_rejection::CONTINUATION_REFUSED.into(),
            )));
        }
        if restored.snapshot_revision.get().is_none() {
            return Err(fail(RunRestoreFailure::SnapshotConsumeFailed(
                "snapshot revision is unknown".into(),
            )));
        }
        // Assigned now: the mark records the text the loop will add to the history.
        if message.message_id.is_empty() {
            message.message_id = self.next_message_id();
        }
        let text = crate::agent_loop::format_agent_message(message);
        self.finished_child_plan(
            basis,
            record,
            descriptor,
            restored,
            &message.message_id,
            &text,
        )
    }

    /// The parent's execution and the child's registered end, judged again under the locks of
    /// the admission that continues the finished child.
    fn recheck_finished_child(
        (parent, token): (RunId, &cancellation::PublicationToken),
        child: RunId,
        intents: &HashMap<RunId, cancellation::SpawnIntent>,
        admissions: &HashMap<RunId, admission::Admission>,
        runs: &HashMap<RunId, RunEntry>,
    ) -> Result<(), RuntimeError> {
        if !Self::parent_execution_current(parent, token, intents, admissions, runs) {
            return Err(RuntimeError::RunTerminated {
                run_id: parent.to_string(),
            });
        }
        if let Some(entry) = runs.get(&child) {
            Self::finished_and_not_cancelled(entry).map_err(|reason| {
                RuntimeError::RunRestoreFailed {
                    run_id: child.to_string(),
                    reason,
                }
            })?;
        }
        Ok(())
    }

    fn parent_is_current(&self, parent: RunId, token: &cancellation::PublicationToken) -> bool {
        let intents = self
            .shared
            .spawn_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let admissions = self
            .shared
            .admissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runs = lock_runs(&self.shared.runs);
        Self::parent_execution_current(parent, token, &intents, &admissions, &runs)
    }

    /// What refuses a finished SDK child that its parent's send would continue with a host
    /// summary: the operator's stop, a cancellation (registered, tombstoned or saved, however the
    /// run ended), a paused recovery component, or an end that is not published yet.
    fn refuse_unfit_finished_child(
        &self,
        parent: RunId,
        child: RunId,
        store: &RunStore,
    ) -> Result<(), RunRestoreFailure> {
        if self.operator_stopped(child) {
            return Err(RunRestoreFailure::StoppedByOperator);
        }
        if let Some(entry) = lock_runs(&self.shared.runs).get(&child) {
            Self::finished_and_not_cancelled(entry)?;
        }
        {
            let intents = self
                .shared
                .spawn_intents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if [parent, child]
                .iter()
                .any(|run| intents.get(run).is_some_and(|intent| intent.cancelled))
            {
                return Err(RunRestoreFailure::Cancelled);
            }
            if intents
                .get(&child)
                .is_some_and(|intent| intent.paused_recovery.is_some())
            {
                return Err(RunRestoreFailure::UnsupportedConfig(
                    "run belongs to a paused recovery component".into(),
                ));
            }
        }
        let unreadable = |error: String| {
            RunRestoreFailure::UnsupportedConfig(format!(
                "the saved record of a cancellation cannot be read: {error}"
            ))
        };
        let saved = store
            .with_database(|db| db.resume_intent(&child.to_string()))
            .map_err(|error| unreadable(error.to_string()))?
            .map(ResumeIntent::decode)
            .transpose()
            .map_err(unreadable)?;
        if saved.is_some_and(|intent| intent.stop_reason == Some(StopReason::Cancelled)) {
            return Err(RunRestoreFailure::Cancelled);
        }
        Ok(())
    }

    /// The registered end of a finished child that may be continued: published (a closed mailbox
    /// alone comes before the end is saved and released) and not cancelled, even under a later
    /// Stop.
    fn finished_and_not_cancelled(entry: &RunEntry) -> Result<(), RunRestoreFailure> {
        if followup_cancelled(entry) {
            return Err(RunRestoreFailure::Cancelled);
        }
        if !matches!(
            *entry.phase_rx.borrow(),
            AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
        ) {
            return Err(RunRestoreFailure::UnsupportedConfig(
                crate::sdk_finished::RELEASING.into(),
            ));
        }
        Ok(())
    }
}

pub(super) fn is_live(entry: &RunEntry) -> bool {
    entry.archived_waiting.is_none()
        && !entry.mailbox.is_closed()
        && matches!(
            *entry.phase_rx.borrow(),
            AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting
        )
}
