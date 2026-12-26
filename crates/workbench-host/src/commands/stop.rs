//! Stopping a chat or one run of it.

use std::collections::HashMap;

use runtime::RunId;

use super::{CommandService, HostEvent, NoticeOutcome, RejectKind, StopExpectation};

/// A Stop that failed while a restart is being prepared may be half applied, so
/// the text says neither that nothing changed nor that the run stopped, and does
/// not suggest sending it again by itself.
const STOP_UNCONFIRMED: &str = "Stop could not be confirmed while a restart is being prepared. A stop that was already applied remains in effect. Check the target run and the restart status before stopping again.";

/// A Stop refused before it did anything: the root or the live subagents it was shown differ.
const STOP_TARGET_CHANGED: &str =
    "The run to stop changed since it was shown; nothing was stopped.";

fn stop_rejection(error: &runtime::RuntimeError) -> (RejectKind, String) {
    if matches!(error, runtime::RuntimeError::StopTargetChanged { .. }) {
        (
            RejectKind::StopTargetChanged,
            STOP_TARGET_CHANGED.to_owned(),
        )
    } else if cfg!(any(
        target_os = "linux",
        all(target_os = "macos", target_arch = "aarch64")
    )) && matches!(error, runtime::RuntimeError::RestartBusy)
    {
        (RejectKind::StopUnconfirmed, STOP_UNCONFIRMED.to_owned())
    } else {
        (
            RejectKind::Failed,
            format!(
                "Stop could not be confirmed; any applied stop remains in effect. Retry after resolving: {error}"
            ),
        )
    }
}

impl CommandService {
    pub(super) fn stop_run(&mut self, thread_id: String, run_id: String) -> Vec<HostEvent> {
        let Ok(target) = run_id.parse::<RunId>() else {
            return Self::run_not_active(thread_id);
        };
        // A Stop can be repeated after its run has left the live set. It needs the same root
        // as the first one.
        let stopping = self.runtime.graceful_stop_requested(target)
            && self.runtime.thread_of_live_run(target).as_deref() == Some(thread_id.as_str());
        // A lane the runtime started has a root no host binding names; its ledger does.
        // A binding to another root is never bypassed by the ledger.
        let held = match self.bindings.root_of(&thread_id) {
            Some(root) => Ok(self.root_holds(root, target, stopping)),
            None => self.lane_root_holds(&thread_id, target, stopping),
        };
        match held {
            Ok(true) => {}
            Ok(false) => return Self::run_not_active(thread_id),
            Err(error) => {
                return vec![HostEvent::ChatRejected {
                    kind: RejectKind::Failed,
                    thread_id,
                    reason: format!(
                        "The lane's root could not be confirmed, so nothing was stopped: {error}"
                    ),
                }];
            }
        }
        match self.stop_for_host(target, runtime::StopScope::SelfOnly) {
            Ok(()) => Vec::new(),
            Err(error) => {
                let (kind, reason) = stop_rejection(&error);
                vec![HostEvent::ChatRejected {
                    kind,
                    thread_id,
                    reason,
                }]
            }
        }
    }

    /// Whether `target` is a live descendant of `root`; for a run that is already `stopping`,
    /// whether it is `root` or any run below it.
    fn root_holds(&self, root: RunId, target: RunId, stopping: bool) -> bool {
        if self.runtime.live_descendants(root).contains(&target) {
            return true;
        }
        if !stopping {
            return false;
        }
        let parents: HashMap<_, _> = self
            .runtime
            .list_agents()
            .into_iter()
            .map(|run| (run.run_id, run.parent_run_id))
            .collect();
        std::iter::successors(Some(target), |run| parents.get(run).copied().flatten())
            .take(parents.len() + 1)
            .any(|run| run == root)
    }

    /// [`Self::root_holds`] for the root the lane ledger names for `thread_id`, a run the
    /// runtime confirms as that thread's lane root. Reads only: nothing is bound.
    fn lane_root_holds(
        &self,
        thread_id: &str,
        target: RunId,
        stopping: bool,
    ) -> Result<bool, runtime::lanes::LaneError> {
        match self.runtime.lane_continuation_root(thread_id) {
            Ok(Some(root)) => Ok(self.runtime.is_lane_root(thread_id, root)
                && self.root_holds(root, target, stopping)),
            Ok(None) => Ok(false),
            // A lane without a root yet has no run below it.
            Err(error) if error.code == "lane_starting" => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn run_not_active(thread_id: String) -> Vec<HostEvent> {
        vec![HostEvent::ChatNotice {
            outcome: NoticeOutcome::NotApplied,
            thread_id,
            text: "The agent is no longer active in this conversation".into(),
        }]
    }

    /// The operator's Stop of a conversation. The root and the scope the client showed must be
    /// what the core holds now (see `StopExpectation`); otherwise nothing is done.
    pub(super) fn stop_chat(
        &mut self,
        thread_id: String,
        expected_root: String,
        expected: StopExpectation,
    ) -> Vec<HostEvent> {
        let bound = self.chat_root(&thread_id);
        let run_id = if matches!(expected, StopExpectation::AutomaticWakeFailure(_)) {
            // The runtime's binding must name this thread whether or not the host binds a
            // root (a lane delivery after a restart wakes a root the host has not bound yet);
            // a host binding to another root is refused, never bypassed.
            match expected_root.parse::<RunId>() {
                Ok(root)
                    if bound.is_none_or(|bound| bound == root)
                        && self.runtime.thread_of_live_run(root).as_deref()
                            == Some(thread_id.as_str()) =>
                {
                    root
                }
                _ => return Self::stop_target_changed(thread_id),
            }
        } else {
            match bound {
                Some(root) if root.to_string() == expected_root => root,
                _ => return Self::stop_target_changed(thread_id),
            }
        };
        let stop_marked = self.bindings.stop_marked.contains(&thread_id);
        let inspected = self.runtime.inspect_agent(run_id);
        let result = match expected {
            StopExpectation::RootOnly => {
                let active = match &inspected {
                    Ok(run) => matches!(
                        run.phase,
                        event_bus::AgentRunPhase::Pending
                            | event_bus::AgentRunPhase::Running
                            | event_bus::AgentRunPhase::Waiting
                    ),
                    // Admission-pending runs have no inspection yet. stop validates
                    // the ID against admissions before accepting this first press.
                    Err(runtime::RuntimeError::UnknownRun { .. }) => true,
                    Err(error) => {
                        return vec![HostEvent::ChatRejected {
                            kind: RejectKind::Failed,
                            thread_id,
                            reason: error.to_string(),
                        }];
                    }
                };
                if stop_marked || !active {
                    return Self::stop_target_changed(thread_id);
                }
                self.stop_for_host(run_id, runtime::StopScope::SelfOnly)
                    .map(|()| runtime::StopScope::SelfOnly)
            }
            StopExpectation::Subagents(shown) => {
                let Ok(mut shown) = shown
                    .iter()
                    .map(|run| run.parse::<RunId>())
                    .collect::<Result<Vec<_>, _>>()
                else {
                    return Self::stop_target_changed(thread_id);
                };
                shown.sort_unstable();
                let subtree = stop_marked
                    || matches!(
                        &inspected,
                        Ok(run) if run.phase == event_bus::AgentRunPhase::Stopped
                            && !self.runtime.live_descendants(run_id).is_empty()
                    );
                if !subtree {
                    return Self::stop_target_changed(thread_id);
                }
                // The runtime compares the set on the enumeration this Stop acts on.
                self.runtime
                    .stop_subtree_observed(run_id, &shown)
                    .map(|()| runtime::StopScope::Subtree)
            }
            StopExpectation::AutomaticWakeFailure(shown) => {
                // Read only: a refusal here has touched nothing, a restart preparation included.
                if self.runtime.automatic_wake_failure(run_id).as_deref() != Some(shown.as_str()) {
                    return Self::stop_target_changed(thread_id);
                }
                // The very call RootOnly makes.
                self.stop_for_host(run_id, runtime::StopScope::SelfOnly)
                    .map(|()| runtime::StopScope::SelfOnly)
            }
        };
        match result {
            Ok(scope) => self.chat_stopped(thread_id, run_id, scope),
            Err(error) => {
                let (kind, reason) = stop_rejection(&error);
                vec![HostEvent::ChatRejected {
                    kind,
                    thread_id,
                    reason,
                }]
            }
        }
    }

    /// The setup protection's Stop of a thread whose setup authority was lost. It is not a
    /// screen action, so it states no shown target and cannot be reached from the wire.
    pub(super) fn stop_chat_for_setup(&mut self, thread_id: String) -> Vec<HostEvent> {
        let Some(run_id) = self.chat_root(&thread_id) else {
            return vec![HostEvent::ChatNotice {
                outcome: NoticeOutcome::NotApplied,
                thread_id,
                text: "No chat run to stop".into(),
            }];
        };
        let scope = if self.bindings.stop_marked.contains(&thread_id) {
            runtime::StopScope::Subtree
        } else {
            match self.runtime.inspect_agent(run_id) {
                Ok(run) => match run.phase {
                    event_bus::AgentRunPhase::Pending
                    | event_bus::AgentRunPhase::Running
                    | event_bus::AgentRunPhase::Waiting => runtime::StopScope::SelfOnly,
                    event_bus::AgentRunPhase::Stopped
                        if !self.runtime.live_descendants(run_id).is_empty() =>
                    {
                        runtime::StopScope::Subtree
                    }
                    _ if self.runtime.graceful_stop_requested(run_id) => {
                        runtime::StopScope::SelfOnly
                    }
                    _ => {
                        return vec![HostEvent::ChatNotice {
                            outcome: NoticeOutcome::NotApplied,
                            thread_id,
                            text: "Already stopped; use the Continue button with an empty composer or send a message to resume"
                                .into(),
                        }];
                    }
                },
                // Admission-pending runs have no inspection yet. stop validates
                // the ID against admissions before accepting this first press.
                Err(runtime::RuntimeError::UnknownRun { .. }) => runtime::StopScope::SelfOnly,
                Err(error) => {
                    return vec![HostEvent::ChatRejected {
                        kind: RejectKind::Failed,
                        thread_id,
                        reason: error.to_string(),
                    }];
                }
            }
        };
        if let Err(error) = self.stop_for_host(run_id, scope) {
            let (kind, reason) = stop_rejection(&error);
            return vec![HostEvent::ChatRejected {
                kind,
                thread_id,
                reason,
            }];
        }
        self.chat_stopped(thread_id, run_id, scope)
    }

    fn chat_root(&self, thread_id: &str) -> Option<RunId> {
        self.bindings
            .chat_runs
            .get(thread_id)
            .or_else(|| self.bindings.goal_runs.get(thread_id))
            .copied()
            .or_else(|| self.runtime.retained_chat_root(thread_id))
    }

    fn stop_target_changed(thread_id: String) -> Vec<HostEvent> {
        vec![HostEvent::ChatRejected {
            kind: RejectKind::StopTargetChanged,
            thread_id,
            reason: STOP_TARGET_CHANGED.into(),
        }]
    }

    /// The bookkeeping of a Stop the runtime accepted.
    fn chat_stopped(
        &mut self,
        thread_id: String,
        run_id: RunId,
        scope: runtime::StopScope,
    ) -> Vec<HostEvent> {
        match scope {
            runtime::StopScope::SelfOnly => {
                self.bindings.stop_marked.insert(thread_id.clone());
            }
            runtime::StopScope::Subtree => {
                self.bindings.stop_marked.remove(&thread_id);
            }
        }
        self.bindings.stopped_by_us.insert(thread_id.clone());
        let running_children = self.running_children(&thread_id).unwrap_or(0);
        vec![HostEvent::ChatStopped {
            thread_id,
            run_id: run_id.to_string(),
            running_children,
        }]
    }
}

#[cfg(test)]
mod tests;
