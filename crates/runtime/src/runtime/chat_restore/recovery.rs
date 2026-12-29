//! Fence explicit recovery and host delivery against the original incarnation.
use super::*;
use crate::quiesce::{RecoveryClaimState, ResumeIntent};
use crate::sdk_entry::{self, Settlement};
use storage::recovery::restart::{ArchivedWaitingReceipt, ArchivedWaitingWake};

/// Why the claim gate refused a Continue.
pub(super) enum RecoveryContinueRefusal {
    Runtime(RuntimeError),
    /// An automatic wake met exactly one `Activated` claim naming the run's current
    /// incarnation and no `Prepared` one.
    ActivatedClaim,
}
/// Exactly one `Activated` claim names the run's current incarnation and no `Prepared` one
/// does: the one state an automatic wake is refused for and a human's chat Resume answers.
fn single_activated_match(evidence: &storage::recovery::RecoveryContinueEvidence) -> bool {
    let activated = evidence
        .matches
        .iter()
        .filter(|m| matches!(m.state, RecoveryClaimState::Activated))
        .count();
    let prepared = evidence
        .matches
        .iter()
        .any(|m| matches!(m.state, RecoveryClaimState::Prepared));
    activated == 1 && !prepared
}
impl AgentRuntime {
    /// Read-only: whether an automatic wake of `run` would meet exactly one `Activated`
    /// claim naming its current incarnation, the refusal the claim gate hands to the
    /// guided-refusal preflight. A claim row that cannot be read is not a match; the wake
    /// itself then reports it with the run's own diagnostic.
    pub(crate) fn wake_meets_activated_claim(&self, run: RunId) -> bool {
        let Ok(store) = self.delivery_store() else {
            return false;
        };
        store
            .with_database(|db| db.recovery_continue_evidence(&run.to_string()))
            .ok()
            .flatten()
            .is_some_and(|evidence| single_activated_match(&evidence))
    }
}
impl From<RuntimeError> for RecoveryContinueRefusal {
    fn from(error: RuntimeError) -> Self {
        Self::Runtime(error)
    }
}

pub(super) struct RecoveryContinue {
    pub(super) execution: Arc<ExecutionControl>,
    pub(super) intent: ResumeIntent,
    pub(super) fence: storage::resume_intent::RecoveryContinueFence,
}

impl RecoveryContinue {
    /// What the replaced intent proves for `record`, taken off it: its successor, admitted by the
    /// same transaction that saves the snapshot, carries no checkpoint, like the intent of an
    /// ordinary admission. Not for a retained wait, whose checkpoint its recovery reads.
    pub(super) fn take_stop_evidence(
        &mut self,
        record: &storage::RunContextRecord,
        waits_aborted: bool,
    ) -> Result<Settlement, RuntimeError> {
        let settlement = sdk_entry::settlement(&self.intent, record, waits_aborted);
        self.intent.checkpoint = None;
        self.fence.record.payload =
            serde_json::to_string(&self.intent).map_err(crate::quiesce::runtime::error)?;
        Ok(settlement)
    }
}

impl AgentRuntime {
    /// The stop evidence on the intent an ordinary admission will replace. An intent that cannot
    /// be read proves nothing and leaves the run to the judgement it had.
    pub(super) fn read_stop_evidence(
        &self,
        store: &crate::RunStore,
        run: RunId,
        record: &storage::RunContextRecord,
        waits_aborted: bool,
    ) -> Settlement {
        match self.shared.quiesce.stop_evidence(run, store) {
            Ok(Some(intent)) => sdk_entry::settlement(&intent, record, waits_aborted),
            Ok(None) => Settlement::Unproven,
            Err(reason) => {
                tracing::warn!(%run, %reason, "the stop evidence of the restored run cannot be read");
                Settlement::Unproven
            }
        }
    }

    pub(in crate::runtime) fn ensure_replay_allowed(&self, run: RunId) -> Result<(), RuntimeError> {
        let Some(store) = self.shared.run_store.get() else {
            return Ok(());
        };
        let fail = |reason| RuntimeError::RunRestoreFailed {
            run_id: run.to_string(),
            reason,
        };
        let (row, revision) = store
            .with_database(|db| {
                Ok((
                    db.resume_intent(&run.to_string())?,
                    db.resume_intent_revision(&run.to_string())?,
                ))
            })
            .map_err(|_| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::resume_intent_inspect(),
                ))
            })?;
        if let Some(row) = row
            && !storage::resume_intent::validate_replay(&row).map_err(|_| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::resume_intent_validation(),
                ))
            })?
        {
            let value: serde_json::Value = serde_json::from_str(&row.payload).map_err(|_| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::resume_intent_payload(),
                ))
            })?;
            if !storage::resume_intent::replay_secret_detected(&value).map_err(|_| {
                fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::resume_intent_secret(),
                ))
            })? {
                let retained = lock_runs(&self.shared.runs)
                    .get(&run)
                    .and_then(|entry| entry.archived_waiting.clone());
                let wake = if let Some(receipt) = retained {
                    let current = store
                        .with_database(|db| {
                            db.waiting_thread_identity(&receipt.thread.thread_id, &run.to_string())
                        })
                        .map_err(crate::quiesce::runtime::error)?;
                    match (current, store.handle.observe_thread_ledger()) {
                        (Some((unarchived, false)), Some(ledger)) => Some(ArchivedWaitingWake {
                            receipt,
                            unarchived,
                            ledger,
                        }),
                        _ => return Err(fail(RunRestoreFailure::ReplaySecretDetected)),
                    }
                } else {
                    None
                };
                let revoked = store
                    .handle
                    .revoke_unowned_resume_replay(storage::resume_intent::ReplayRevocation {
                        expected: row,
                        expected_revision: revision.ok_or(RuntimeError::RestartBusy)?,
                        wake,
                    })
                    .map_err(crate::quiesce::runtime::error)?;
                if revoked {
                    let current = store
                        .with_database(|db| db.resume_intent(&run.to_string()))
                        .map_err(crate::quiesce::runtime::error)?
                        .ok_or(RuntimeError::RestartBusy)?;
                    let intent =
                        ResumeIntent::decode(current).map_err(crate::quiesce::runtime::error)?;
                    self.shared.quiesce.adopt_unstarted([intent]);
                    let passive = {
                        let mut runs = lock_runs(&self.shared.runs);
                        runs.get_mut(&run).and_then(|entry| {
                            entry.archived_waiting.take().map(|_| {
                                entry.completion_relay = CompletionRelay::Automatic;
                                Arc::clone(&entry.execution)
                            })
                        })
                    };
                    if let Some(execution) = passive {
                        self.publish_terminal_relay(
                            run,
                            event_bus::LifecycleEvent::AgentRunStateChanged {
                                run_id: run.to_string(),
                                from: AgentRunPhase::Waiting,
                                to: AgentRunPhase::Error,
                                reason: Some(storage::resume_intent::REPLAY_SECRET_REASON.into()),
                                waiting: None,
                            },
                            Some(&execution),
                        );
                    }
                }
            }
            return Err(fail(RunRestoreFailure::ReplaySecretDetected));
        }
        Ok(())
    }

    pub(in crate::runtime) fn retire_archived_waiting(
        &self,
        run: RunId,
        execution: &Arc<ExecutionControl>,
        reason: crate::quiesce::StopReason,
    ) -> Result<(), RuntimeError> {
        // There is no run loop to finish the normal intent update. The Stop
        // restore gate pins the endpoint until its retirement is durable.
        self.invalidate_active_restart_capture("archived waiting was stopped");
        self.shared
            .quiesce
            .retire(
                run,
                &execution.publication().incarnation(),
                self.shared.run_store.get(),
                reason,
            )
            .map_err(|reason| RuntimeError::RestartStorage { reason })?;
        // Retiring the intent is what makes a cancel final for a lane's leaf.
        self.sync_lane_plan_of_root(run);
        let (interrupt, phase) = if reason == crate::quiesce::StopReason::Cancelled {
            (RunInterrupt::Cancel, AgentRunPhase::Error)
        } else {
            (RunInterrupt::Stop, AgentRunPhase::Stopped)
        };
        execution.clear_deferred_resume();
        execution.cancel_tx.send_replace(interrupt);
        execution.approvals.close();
        // This passive endpoint has no deferred resume or run task. Use the
        // caller's terminal dispatch guard, without entering the launch gate
        // in reverse order while the per-run restore gate is held.
        self.publish_terminal_relay(
            run,
            event_bus::LifecycleEvent::AgentRunStateChanged {
                run_id: run.to_string(),
                from: AgentRunPhase::Waiting,
                to: phase,
                reason: Some(match phase {
                    AgentRunPhase::Error => event_bus::CANCELLED_REASON.into(),
                    _ => "Stopped by operator".into(),
                }),
                waiting: None,
            },
            Some(execution),
        );
        Ok(())
    }

    pub fn is_retained_waiting(&self, run: RunId) -> bool {
        lock_runs(&self.shared.runs).get(&run).is_some_and(|entry| {
            entry.archived_waiting.is_some() && *entry.phase_rx.borrow() == AgentRunPhase::Waiting
        })
    }

    pub fn retained_waiting_family(&self, family: &str) -> Vec<(RunId, ArchivedWaitingReceipt)> {
        let runs = lock_runs(&self.shared.runs);
        runs.iter()
            .filter_map(|(run, entry)| {
                let receipt = entry.archived_waiting.as_ref()?;
                (*entry.phase_rx.borrow() == AgentRunPhase::Waiting
                    && receipt
                        .thread
                        .lineage
                        .last()
                        .is_some_and(|key| key == family))
                .then(|| (*run, receipt.clone()))
            })
            .collect()
    }

    pub fn observe_archived_waiting_ledger(&self) -> Option<storage::ThreadLedgerObservation> {
        self.shared.run_store.get()?.handle.observe_thread_ledger()
    }

    /// Memory-only recheck at host publication and under the restore gate.
    pub fn retained_endpoint_current(&self, run: RunId, incarnation: &str) -> bool {
        !self.operator_stopped(run)
            && lock_runs(&self.shared.runs).get(&run).is_some_and(|entry| {
                entry.archived_waiting.is_some()
                    && *entry.phase_rx.borrow() == AgentRunPhase::Waiting
                    && *entry.execution.cancel_tx.borrow() == RunInterrupt::None
                    && entry.execution.publication().incarnation() == incarnation
            })
    }

    pub fn retained_waiting_endpoint(
        &self,
        thread: &str,
    ) -> Option<(RunId, ArchivedWaitingReceipt, String)> {
        let runs = lock_runs(&self.shared.runs);
        runs.iter().find_map(|(run, entry)| {
            let receipt = entry.archived_waiting.as_ref()?;
            (receipt.thread.thread_id == thread).then(|| {
                (
                    *run,
                    receipt.clone(),
                    entry.execution.publication().incarnation(),
                )
            })
        })
    }

    pub fn retained_chat_root(&self, thread: &str) -> Option<RunId> {
        lock_runs(&self.shared.runs)
            .iter()
            .find_map(|(run, entry)| {
                entry
                    .archived_waiting
                    .as_ref()
                    .filter(|r| r.thread.thread_id == thread)
                    .map(|_| *run)
            })
    }

    pub(super) fn retained_child_completion(
        &self,
        root: RunId,
        waits: &[crate::quiesce::DurableWait],
    ) -> bool {
        use crate::mailbox::completion::MessageOrigin;
        let runs = lock_runs(&self.shared.runs);
        let terminal_child = |id: RunId| {
            runs.get(&id)
                .filter(|child| child.parent == Some(root))
                .filter(|child| {
                    matches!(
                        *child.phase_rx.borrow(),
                        AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                    )
                })
        };
        if waits.iter().any(|wait| {
            wait.targets.iter().any(|&child| {
                terminal_child(child).is_some_and(|entry| !entry.completion_notice.observed())
            })
        }) {
            return true;
        }
        let held = self
            .shared
            .held_messages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        held.get(&root).is_some_and(|queue| {
            queue.iter().any(|message| {
                matches!(&message.origin, MessageOrigin::CompletionNotice(notice)
                if notice.recipient == Some(root) && !notice.observed()
                && terminal_child(notice.child)
                    .is_some_and(|entry| Arc::ptr_eq(&entry.completion_notice, notice)))
            })
        })
    }

    pub(super) fn prepare_archived_waiting_continue(
        &self,
        store: &crate::RunStore,
        run: RunId,
        receipt: ArchivedWaitingReceipt,
        archive_revision: u64,
        authority: &RunConfig,
        input: Option<crate::quiesce::DurableInput>,
    ) -> Result<RecoveryContinue, RuntimeError> {
        let id = run.to_string();
        let ledger = store
            .handle
            .observe_thread_ledger()
            .ok_or(RuntimeError::RestartLedgerChanged)?;
        let (row, revision, thread) = store
            .with_database(|db| {
                Ok((
                    db.resume_intent(&id)?,
                    db.resume_intent_revision(&id)?,
                    db.waiting_thread_identity(&receipt.thread.thread_id, &id)?,
                ))
            })
            .map_err(crate::quiesce::runtime::error)?;
        let (Some(row), Some(revision), Some((unarchived, false))) = (row, revision, thread) else {
            return Err(RuntimeError::RestartBusy);
        };
        if !receipt.thread.same_authority_scope(&unarchived)
            || unarchived.archive_revision != archive_revision
            || unarchived.archive_revision <= receipt.thread.archive_revision
            || authority.project_root.as_deref()
                != Some(std::path::Path::new(&unarchived.project_root))
            || authority.lane_scope.is_some()
            || !ledger.is_current()
        {
            return Err(RuntimeError::RestartBusy);
        }
        let mut intent =
            ResumeIntent::decode(row.clone()).map_err(crate::quiesce::runtime::error)?;
        if !super::super::restart_transaction::archive_waiting_intent(&intent)
            || self.execution_snapshot(run)?.publication().incarnation() != row.incarnation
        {
            return Err(RuntimeError::RestartBusy);
        }
        let execution = ExecutionControl::new(false);
        intent.incarnation = execution.publication().incarnation();
        intent.initial_input = input;
        let fence = storage::resume_intent::RecoveryContinueFence {
            record: storage::resume_intent::ResumeIntentRecord {
                run_id: id,
                incarnation: intent.incarnation.clone(),
                payload: serde_json::to_string(&intent).map_err(crate::quiesce::runtime::error)?,
            },
            expected_incarnation: row.incarnation,
            expected_revision: revision,
            archived_waiting: Some(Box::new(ArchivedWaitingWake {
                receipt,
                unarchived,
                ledger,
            })),
        };
        Ok(RecoveryContinue {
            execution,
            intent,
            fence,
        })
    }

    pub(super) fn readback_retained_continue(
        &self,
        store: &crate::RunStore,
        fence: &storage::resume_intent::RecoveryContinueFence,
        previous_snapshot: u64,
    ) -> Result<u64, RuntimeError> {
        let id = &fence.record.run_id;
        // The unique successor incarnation and the revision written in that
        // same transaction are evidence of the original request, not a new CAS.
        let readback = store.with_database(|db| {
            let row = db.resume_intent(id)?;
            let revision = db
                .snapshot_bundle(id)
                .map_err(storage::StorageError::from)?
                .map(|bundle| bundle.snapshot_revision);
            Ok((row, revision))
        });
        match readback {
            Ok((Some(row), Some(revision)))
                if row == fence.record && Some(revision) == previous_snapshot.checked_add(1) =>
            {
                Ok(revision)
            }
            _ => Err(crate::quiesce::runtime::error(
                "retained Waiting delivery ACK could not be confirmed",
            )),
        }
    }

    /// The claim gate of a Continue. An explicit one follows the first matching claim (in
    /// `claim_id` order): only a prepared claim refuses it. An automatic wake is refused by
    /// any match; the one refusal a human's chat Resume answers, a single `Activated` match
    /// with no `Prepared` one, is returned as [`RecoveryContinueRefusal::ActivatedClaim`]
    /// for the caller's read-only preflight instead of as a text.
    pub(super) fn prepare_recovery_continue(
        &self,
        store: &crate::RunStore,
        run: RunId,
        explicit: bool,
        input: Option<crate::quiesce::DurableInput>,
    ) -> Result<Option<RecoveryContinue>, RecoveryContinueRefusal> {
        self.ensure_replay_allowed(run)?;
        let fail = |reason: &str| crate::quiesce::runtime::error(reason);
        let evidence = store
            .with_database(|db| db.recovery_continue_evidence(&run.to_string()))
            .map_err(|_| RuntimeError::RunRestoreFailed {
                run_id: run.to_string(),
                reason: RunRestoreFailure::CorruptContext(
                    CorruptContextError::resume_intent_inspect(),
                ),
            })?;
        let Some(evidence) = evidence else {
            return Ok(None);
        };
        let Some(first) = evidence.matches.first() else {
            return Ok(None);
        };
        let (row, revision) = (evidence.intent.clone(), evidence.revision);
        if !explicit && single_activated_match(&evidence) {
            ResumeIntent::decode(row.clone()).map_err(crate::quiesce::runtime::error)?;
            return Err(RecoveryContinueRefusal::ActivatedClaim);
        }
        if !explicit || matches!(first.state, RecoveryClaimState::Prepared) {
            return Err(fail("recovery claim requires explicit resolution before Continue").into());
        }
        if !self.shared.quiesce.running() {
            return Err(fail("manual recovery Continue requires a running runtime").into());
        }
        if self
            .shared
            .spawn_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&run)
            .is_some_and(|i| i.paused_recovery.is_some())
        {
            return Err(fail("release the paused recovery component before Continue").into());
        }
        let mut intent =
            ResumeIntent::decode(row.clone()).map_err(crate::quiesce::runtime::error)?;
        let execution = ExecutionControl::new(false);
        intent.incarnation = execution.publication().incarnation();
        intent.active = true;
        intent.resume_requested = false;
        intent.stop_reason = None;
        intent.initial_input = input;
        // A human is not asserting the lost tool's result. The history-only
        // conversion reports uncertainty/aborted waits without replaying effects.
        intent.tool_intent.clear();
        let fence = storage::resume_intent::RecoveryContinueFence {
            record: storage::resume_intent::ResumeIntentRecord {
                run_id: run.to_string(),
                incarnation: intent.incarnation.clone(),
                payload: serde_json::to_string(&intent).map_err(crate::quiesce::runtime::error)?,
            },
            expected_incarnation: row.incarnation,
            expected_revision: revision,
            archived_waiting: None,
        };
        Ok(Some(RecoveryContinue {
            execution,
            intent,
            fence,
        }))
    }
}
