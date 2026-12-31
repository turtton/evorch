use super::*;

#[cfg(test)]
mod tests;

pub(super) enum CompletionRelay {
    Automatic,
    /// A foreground tool owns presentation. Admission can outlive its call,
    /// so both the pending continuation and the entry share the same identity.
    Foreground(Arc<AtomicBool>),
    Suppressed,
    Relayed,
    RecoveredTerminal,
}

/// What the publication of a run's own end knows of its terminal snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TerminalSnapshot {
    /// Saved, or there is no run store to save it to: no history is missing.
    Settled,
    /// Saved, and the run's parent can ask it again (see
    /// [`AgentRuntime::sdk_followup_eligible`]): only then may a natural `Done` keep the SDK
    /// session's copy.
    Followup,
    /// Not saved: the run's SDK session record may be all that holds what it did since the last
    /// save, so it is kept.
    Unsaved,
}

/// What publishing a run's terminal phase does to its Claude Agent SDK session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SdkRunEnd {
    /// The session's process, slot and scratch go; its transcript copy stays for a follow-up.
    Finish,
    /// Everything of the run's session goes with the run.
    Release,
}

/// Only a natural, uncancelled `Done` of a child that can be asked again keeps its copy.
pub(super) fn sdk_run_end(
    to: AgentRunPhase,
    reason: Option<&str>,
    followup: bool,
    cancelled: bool,
) -> SdkRunEnd {
    if to == AgentRunPhase::Done && reason.is_none() && followup && !cancelled {
        SdkRunEnd::Finish
    } else {
        SdkRunEnd::Release
    }
}

fn release_reason_kind(reason: Option<&str>) -> &'static str {
    match reason {
        None => "none",
        Some(reason) if reason == event_bus::CANCELLED_REASON => "cancelled",
        Some(reason) if reason.contains("the sign-in is not a plan login") => "auth_refusal",
        Some(reason) if reason.contains("panicked:") => "panicked",
        Some(_) => "other",
    }
}

impl CompletionRelay {
    fn automatic(&self) -> bool {
        match self {
            Self::Automatic => true,
            Self::Foreground(active) => !active.load(Ordering::Acquire),
            _ => false,
        }
    }

    pub(super) fn may_relay(&self) -> bool {
        matches!(self, Self::Automatic | Self::Foreground(_))
    }
}

/// The caller's lease, distinct from the child's relay state. Dropping a result
/// or exiting the batch without presenting one gives the relay responsibility.
pub(crate) struct ForegroundCompletion {
    runtime: WeakAgentRuntime,
    child: RunId,
    parent: RunId,
    active: Option<Arc<AtomicBool>>,
}

impl std::fmt::Debug for ForegroundCompletion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForegroundCompletion")
            .field("child", &self.child)
            .field("parent", &self.parent)
            .finish_non_exhaustive()
    }
}

impl ForegroundCompletion {
    /// The durable delegate calls, not the retiring loop, own the next decision.
    pub(crate) fn retire(mut self) {
        self.active.take();
    }
}

impl Drop for ForegroundCompletion {
    fn drop(&mut self) {
        if let (Some(runtime), Some(active)) = (self.runtime.upgrade(), self.active.take()) {
            runtime.release_foreground_completion(self.parent, self.child, &active);
        }
    }
}

impl AgentRuntime {
    pub(crate) fn spawn_lane_reviewer(
        &self,
        parent: RunId,
        run_id: RunId,
        prompt: String,
        config: RunConfig,
    ) {
        self.spawn_run_with_handoff(
            run_id,
            Some(parent),
            Role::Reviewer,
            prompt,
            config,
            RunContinuation::Fresh,
            None,
        );
    }
    pub(crate) fn spawn_goal_reviewer(
        &self,
        parent: RunId,
        run_id: RunId,
        prompt: String,
        config: RunConfig,
    ) {
        self.spawn_run_with_handoff(
            run_id,
            Some(parent),
            Role::Reviewer,
            prompt,
            config,
            RunContinuation::Awaited,
            None,
        );
    }
    #[cfg(test)]
    pub(crate) fn delegate_awaited_child(
        &self,
        parent: RunId,
        task: (Role, String, RunConfig),
    ) -> Result<(RunId, ForegroundCompletion), RuntimeError> {
        self.delegate_awaited_child_with(parent, task, |_| Ok(()))
    }

    /// Starts a foreground child, calling `before` with the reserved run ID before the child
    /// is started. An error from `before` ends the call with nothing registered.
    pub(crate) fn delegate_awaited_child_with(
        &self,
        parent: RunId,
        task: (Role, String, RunConfig),
        before: impl FnOnce(RunId) -> Result<(), RuntimeError>,
    ) -> Result<(RunId, ForegroundCompletion), RuntimeError> {
        let (role, prompt, config) = task;
        crate::policy::authorize_child_role(Some(parent), role)?;
        let run_id = self.reserve_child_run_id(parent)?;
        before(run_id)?;
        let active = Arc::new(AtomicBool::new(true));
        let child = self.spawn_run_with_handoff(
            run_id,
            Some(parent),
            role,
            prompt,
            config,
            RunContinuation::Foreground(active.clone()),
            None,
        );
        Ok((child, self.foreground_completion(parent, child, active)))
    }

    fn foreground_completion(
        &self,
        parent: RunId,
        child: RunId,
        active: Arc<AtomicBool>,
    ) -> ForegroundCompletion {
        ForegroundCompletion {
            runtime: self.downgrade(),
            parent,
            child,
            active: Some(active),
        }
    }

    pub(crate) fn bind_recovered_delegate(
        &self,
        parent: RunId,
        child: RunId,
    ) -> Option<ForegroundCompletion> {
        let mut runs = lock_runs(&self.shared.runs);
        let entry = runs.get_mut(&child)?;
        // Restored live executions already relay normally. Only a passive
        // terminal endpoint may still need the restored call to hand it off.
        if entry.parent != Some(parent)
            || !matches!(entry.completion_relay, CompletionRelay::RecoveredTerminal)
            || entry.completion_notice.observed()
        {
            return None;
        }
        let active = Arc::new(AtomicBool::new(true));
        entry.completion_relay = CompletionRelay::Foreground(active.clone());
        Some(self.foreground_completion(parent, child, active))
    }

    fn release_foreground_completion(&self, parent: RunId, child: RunId, active: &Arc<AtomicBool>) {
        let mut runs = lock_runs(&self.shared.runs);
        if !active.swap(false, Ordering::AcqRel) {
            return;
        }
        let Some(entry) = runs.get_mut(&child) else {
            // Registration, if it succeeds, sees the disarmed token.
            return;
        };
        if entry.parent != Some(parent)
            || !matches!(&entry.completion_relay, CompletionRelay::Foreground(current) if Arc::ptr_eq(active, current))
        {
            return;
        }
        if entry.completion_notice.observed() {
            entry.completion_relay = CompletionRelay::Suppressed;
            return;
        }
        let phase = *entry.phase_rx.borrow();
        let Some(content) = terminal_content(entry, phase, entry.terminal_reason.as_deref()) else {
            entry.completion_relay = CompletionRelay::Automatic;
            return;
        };
        entry.completion_relay = CompletionRelay::Relayed;
        let notice = entry.completion_notice.clone();
        #[cfg(test)]
        let execution = entry.execution.clone();
        if self.has_queued_completion(&runs, parent, &notice) {
            return;
        }
        // The child's terminal tail may already be consumed. The immediate
        // delivery and any derived wake need their own lease, not a new phase.
        if let Ok(guard) = self.shared.dispatch_tails.register_required_terminal() {
            guard.enter(|| {
                #[cfg(test)]
                self.execution_hook(
                    cancellation::HookPoint::ForegroundCompletionDispatch,
                    &execution,
                );
                self.deliver_completion(&runs, parent, notice, content);
            });
        }
    }

    fn has_queued_completion(
        &self,
        runs: &HashMap<RunId, RunEntry>,
        parent: RunId,
        notice: &crate::mailbox::CompletionNotice,
    ) -> bool {
        runs.get(&parent)
            .is_some_and(|entry| entry.mailbox.has_completion(notice))
            || self
                .shared
                .held_messages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&parent)
                .is_some_and(|queue| {
                    queue
                        .iter()
                        .any(|message| message.matches_completion(notice))
                })
    }

    /// Bridge intent retirement to relay publication, including natural exit.
    pub(crate) fn prepare_terminal_dispatch(&self, run_id: RunId) {
        if let Ok(execution) = self.execution_snapshot(run_id) {
            execution.prepare_terminal_dispatch(&self.shared.dispatch_tails);
        }
    }

    #[cfg(test)]
    pub(crate) fn publish_terminal(
        &self,
        run_id: RunId,
        event: LifecycleEvent,
    ) -> Option<crate::quiesce::dispatch::DispatchGuard> {
        self.publish_terminal_with(run_id, event, TerminalSnapshot::Settled)
    }

    #[cfg(test)]
    pub(crate) fn terminal_snapshots_of(&self, run: RunId) -> Vec<TerminalSnapshot> {
        self.shared
            .terminal_snapshots
            .lock()
            .unwrap()
            .iter()
            .filter(|(recorded, _)| *recorded == run)
            .map(|(_, snapshot)| *snapshot)
            .collect()
    }

    pub(crate) fn publish_terminal_with(
        &self,
        run_id: RunId,
        event: LifecycleEvent,
        snapshot: TerminalSnapshot,
    ) -> Option<crate::quiesce::dispatch::DispatchGuard> {
        #[cfg(test)]
        self.shared
            .terminal_snapshots
            .lock()
            .unwrap()
            .push((run_id, snapshot));
        // Registered BEFORE phase publication: runtime.wait may return inside relay.
        let dispatch = match self.execution_snapshot(run_id) {
            Ok(execution) => execution.take_terminal_dispatch(&self.shared.dispatch_tails),
            Err(_) => self.shared.dispatch_tails.register_required_terminal().ok(),
        };
        #[cfg(test)]
        if let Ok(execution) = self.execution_snapshot(run_id) {
            self.execution_hook(cancellation::HookPoint::TerminalRegistered, &execution);
        }
        #[cfg(feature = "recovery-test-support")]
        if let (Some(probe), Some(guard)) = (self.shared.terminal_probe.get(), &dispatch) {
            probe(
                run_id,
                restart_test_support::TerminalTailLease {
                    _guard: guard.clone(),
                },
            );
        }
        let publish = || {
            self.publish_terminal_relay_with(run_id, event, None, Some(snapshot));
            self.resume_deferred_chat(run_id);
        };
        if let Some(guard) = &dispatch {
            guard.enter(publish);
        } else {
            publish();
        }
        // The run task retains this through postterminal learning/panic teardown.
        dispatch
    }

    pub(super) fn publish_terminal_relay(
        &self,
        run_id: RunId,
        event: LifecycleEvent,
        retired: Option<&Arc<ExecutionControl>>,
    ) {
        // These publish an end without a terminal save of their own, so what an earlier one
        // found stands.
        self.publish_terminal_relay_with(run_id, event, retired, None);
    }

    fn publish_terminal_relay_with(
        &self,
        run_id: RunId,
        event: LifecycleEvent,
        retired: Option<&Arc<ExecutionControl>>,
        snapshot: Option<TerminalSnapshot>,
    ) {
        let LifecycleEvent::AgentRunStateChanged { to, ref reason, .. } = event else {
            return;
        };
        if !matches!(
            to,
            AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
        ) {
            return;
        }
        self.complete_lane_reviewer(run_id, to);
        // A finished run asks for nothing more; drop its denial streak.
        self.shared.escalation_denials.clear(run_id);
        self.shared.run_verifications.clear(run_id);
        let keep_sdk_record = || {
            if let Some(snapshot) = snapshot {
                providers::provider::keep_agent_sdk_record(
                    &run_id.to_string(),
                    snapshot == TerminalSnapshot::Unsaved,
                );
            }
        };
        let mut runs = lock_runs(&self.shared.runs);
        let Some(child) = runs.get_mut(&run_id) else {
            tracing::warn!(%run_id, ?to, "publishing terminal event for run missing from registry");
            tracing::debug!(
                target: super::RELEASE_RUN_LOG_TARGET,
                %run_id,
                to = ?to,
                reason_kind = release_reason_kind(reason.as_deref()),
                "releasing Claude Agent SDK run"
            );
            keep_sdk_record();
            providers::provider::release_agent_sdk_run(&run_id.to_string());
            // Preserve the normal bus mutation fence and same-ID registration lock.
            self.shared.bus.emit(Event::new(event));
            return;
        };
        if let Some(execution) = retired {
            // The restore gate pins the ACKed execution; clear the receipt
            // under the same runs lock as terminal phase publication.
            if !Arc::ptr_eq(execution, &child.execution) {
                return;
            }
            child.archived_waiting = None;
        }
        // The run is over: its SDK session and process group go with it, and so does its
        // transcript copy unless the run can be asked again. Decided under the runs lock, which
        // a cancellation also takes (see `cancelled_done_targets`).
        let end = sdk_run_end(
            to,
            reason.as_deref(),
            snapshot == Some(TerminalSnapshot::Followup),
            child_renewal::followup_cancelled(child),
        );
        tracing::debug!(
            target: super::RELEASE_RUN_LOG_TARGET,
            %run_id,
            to = ?to,
            reason_kind = release_reason_kind(reason.as_deref()),
            ?end,
            "releasing Claude Agent SDK run"
        );
        keep_sdk_record();
        match end {
            SdkRunEnd::Finish => providers::provider::finish_agent_sdk_run(&run_id.to_string()),
            SdkRunEnd::Release => providers::provider::release_agent_sdk_run(&run_id.to_string()),
        }
        let relay = child.completion_relay.automatic();
        let content =
            relay.then(|| terminal_content(child, to, reason.as_deref()).expect("terminal phase"));
        child.terminal_reason = reason.clone();
        // Finalization is complete. Keep cancellation before Error for observers
        // that stop at the terminal phase; the runs lock still fences restarts.
        if relay && to == AgentRunPhase::Error && reason.as_deref() == Some("cancelled") {
            self.shared
                .bus
                .emit(Event::new(LifecycleEvent::BackgroundTaskCancelled {
                    task_id: run_id.to_string(),
                }));
        }
        child.phase_tx.send_replace(to);
        self.shared
            .turn_version
            .send_modify(|v| *v = v.wrapping_add(1));
        self.shared.bus.emit(Event::new(event));
        let Some(content) = content else { return };
        child.completion_relay = CompletionRelay::Relayed;
        // Serialize the legacy notification with terminal publication so a
        // same-ID restart cannot overtake completion of its previous incarnation.
        let legacy = match to {
            AgentRunPhase::Done => Some(LifecycleEvent::BackgroundTaskCompleted {
                task_id: run_id.to_string(),
            }),
            _ => None,
        };
        if let Some(event) = legacy {
            self.shared.bus.emit(Event::new(event));
        }
        let notice = child.completion_notice.clone();
        let Some(parent) = child.parent else { return };
        self.deliver_completion(&runs, parent, notice, content);
    }

    fn deliver_completion(
        &self,
        runs: &HashMap<RunId, RunEntry>,
        parent: RunId,
        notice: Arc<crate::mailbox::CompletionNotice>,
        content: String,
    ) {
        let Some(recipient) = runs.get(&parent) else {
            return;
        };
        let run_id = notice.child;
        let parent_phase = *recipient.phase_rx.borrow();
        let parent_cancelled = matches!(
            *recipient.execution.cancel_tx.borrow(),
            RunInterrupt::Cancel
        ) || recipient.terminal_reason.as_deref()
            == Some(event_bus::CANCELLED_REASON);
        // A completion can travel straight into the parent's transcript, without
        // the ToolResult presentation filter. All destinations need the safe body.
        if parent_cancelled || notice.observed() {
            return;
        }
        let body =
            tools::result::redact_agent_text(&secret_guard::SecretRedactor::from_env(), &content);
        let message = AgentMessage {
            message_id: format!(
                "msg-{}",
                self.shared.next_message_id.fetch_add(1, Ordering::Relaxed)
            ),
            sender_run_id: run_id.to_string(),
            recipient_run_id: parent.to_string(),
            kind: AgentMessageKind::Send,
            content: body.text,
            reply_to: None,
        };
        // A finished or stopped parent keeps the report and is woken for it;
        // a cancelled parent was discarded with its subtree.
        let hold = |runtime: &Self| {
            runtime.hold_queued_message(
                parent,
                crate::mailbox::QueuedMessage::completion(message.clone(), notice.clone()),
            );
            runtime.schedule_wake(parent);
        };
        let disposition = match parent_phase {
            AgentRunPhase::Stopped | AgentRunPhase::Done | AgentRunPhase::Error => {
                hold(self);
                return;
            }
            AgentRunPhase::Waiting => DeliveryDisposition::Wake,
            AgentRunPhase::Pending | AgentRunPhase::Running => DeliveryDisposition::Aside,
        };
        match recipient
            .mailbox
            .try_push_completion(message.clone(), notice.clone())
        {
            Ok(()) => {
                self.shared
                    .sent
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(
                        message.message_id.clone(),
                        SentRecord {
                            sender: run_id,
                            recipient: parent,
                        },
                    );
                self.shared
                    .bus
                    .emit(Event::new(AgentMessageEvent::Delivered {
                        message,
                        disposition,
                    }));
            }
            Err(PushError::Full) => {
                unreachable!("completion notices do not consume ordinary mailbox slots")
            }
            // The parent is finishing; keep the report for when it continues.
            Err(PushError::Closed) => hold(self),
        }
    }
}

fn terminal_content(
    entry: &RunEntry,
    phase: AgentRunPhase,
    reason: Option<&str>,
) -> Option<String> {
    Some(match phase {
        AgentRunPhase::Done => entry
            .result_rx
            .borrow()
            .clone()
            .unwrap_or_else(|| "completed without final output".into()),
        AgentRunPhase::Error => match reason {
            Some("cancelled") => "cancelled".into(),
            Some(reason) => format!("failed: {reason}"),
            None => "failed".into(),
        },
        AgentRunPhase::Stopped => "stopped".into(),
        _ => return None,
    })
}
