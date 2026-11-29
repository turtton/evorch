//! Fence explicit recovery and host delivery against the original incarnation.
use super::*;
use crate::quiesce::{RecoveryClaimState, ResumeIntent};
use storage::recovery::restart::{ArchivedWaitingReceipt, ArchivedWaitingWake};

pub(super) struct RecoveryContinue {
    pub(super) execution: Arc<ExecutionControl>,
    pub(super) intent: ResumeIntent,
    pub(super) fence: storage::resume_intent::RecoveryContinueFence,
}

impl AgentRuntime {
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
        );
        Ok(())
    }

    pub fn retained_waiting_family_with_unobserved_children(
        &self,
        family: &str,
    ) -> Vec<(RunId, ArchivedWaitingReceipt)> {
        // The retained graph has no running descendants. An idle root with
        // no pending child completion doesn't need a delivery task (or the
        // sidebar lease it takes). Its first Send can renew current authority.
        let runs = lock_runs(&self.shared.runs);
        let recipients = runs
            .values()
            .filter_map(|child| {
                (!child.completion_notice.observed()
                    && matches!(
                        *child.phase_rx.borrow(),
                        AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                    ))
                .then_some(child.parent)
                .flatten()
            })
            .collect::<std::collections::HashSet<_>>();
        runs.iter()
            .filter_map(|(run, entry)| {
                let receipt = entry.archived_waiting.as_ref()?;
                (recipients.contains(run)
                    && *entry.phase_rx.borrow() == AgentRunPhase::Waiting
                    && receipt
                        .thread
                        .lineage
                        .last()
                        .is_some_and(|key| key == family))
                .then(|| (*run, receipt.clone()))
            })
            .collect()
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
        authority: &RunConfig,
        input: Option<crate::quiesce::DurableInput>,
    ) -> Result<RecoveryContinue, RuntimeError> {
        let fail = crate::quiesce::runtime::error;
        let id = run.to_string();
        let ledger = store
            .handle
            .observe_thread_ledger()
            .ok_or_else(|| fail("archive ledger is not settled"))?;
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
            return Err(fail("archive waiting is not currently unarchived"));
        };
        if !receipt.thread.same_authority_scope(&unarchived)
            || unarchived.archive_revision <= receipt.thread.archive_revision
            || authority.project_root.as_deref()
                != Some(std::path::Path::new(&unarchived.project_root))
            || authority.lane_scope.is_some()
            || authority.team.is_some()
            || !ledger.is_current()
        {
            return Err(fail("archive waiting authority changed"));
        }
        let mut intent =
            ResumeIntent::decode(row.clone()).map_err(crate::quiesce::runtime::error)?;
        if !super::super::restart_transaction::archive_waiting_intent(&intent)
            || self.execution_snapshot(run)?.publication().incarnation() != row.incarnation
        {
            return Err(fail("archive waiting incarnation or checkpoint changed"));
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

    pub(super) fn prepare_recovery_continue(
        &self,
        store: &crate::RunStore,
        run: RunId,
        explicit: bool,
        input: Option<crate::quiesce::DurableInput>,
    ) -> Result<Option<RecoveryContinue>, RuntimeError> {
        let fail = |reason: &str| crate::quiesce::runtime::error(reason);
        let evidence = store
            .with_database(|db| {
                let Some(row) = db.resume_intent(&run.to_string())? else {
                    return Ok(None);
                };
                let revision = db
                    .resume_intent_revision(&run.to_string())?
                    .ok_or_else(|| storage::StorageError::Io("missing intent revision".into()))?;
                let claim = db.recovery_claims()?.into_iter().find(|claim| {
                    claim.members.iter().any(|m| {
                        m.run_id == run.to_string()
                            && match claim.state {
                                RecoveryClaimState::Prepared
                                | RecoveryClaimState::Released { .. } => {
                                    m.old_incarnation == row.incarnation
                                }
                                RecoveryClaimState::Activated => {
                                    m.new_incarnation == row.incarnation
                                }
                            }
                    })
                });
                Ok(claim.map(|claim| (row, revision, claim)))
            })
            .map_err(crate::quiesce::runtime::error)?;
        let Some((row, revision, claim)) = evidence else {
            return Ok(None);
        };
        if !explicit || matches!(claim.state, RecoveryClaimState::Prepared) {
            return Err(fail(
                "recovery claim requires explicit resolution before Continue",
            ));
        }
        if !self.shared.quiesce.running() {
            return Err(fail("manual recovery Continue requires a running runtime"));
        }
        if self
            .shared
            .spawn_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&run)
            .is_some_and(|i| i.paused_recovery.is_some())
        {
            return Err(fail(
                "release the paused recovery component before Continue",
            ));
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
