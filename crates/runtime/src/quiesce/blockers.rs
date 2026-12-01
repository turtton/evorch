//! Temporary safety exclusions are not storage-health failures.
use super::*;
use sandbox::approval::ApprovalSnapshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartBlockerKind {
    InFlightAdmission,
    AcceptedResumePending,
    AwaitingSafePoint,
    ShellRunning,
    ShellResultUnobserved,
    UnconfirmedRunJs,
    UnfinishedToolBatch,
    ApprovalPending,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestartBlocker {
    pub run: RunId,
    pub incarnation: String,
    pub generation: u64,
    pub kind: RestartBlockerKind,
    pub uninterruptible_tool: Option<UninterruptibleTool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UninterruptibleTool {
    pub call_id: String,
    pub job_id: Option<Box<str>>,
    pub tool_name: String,
}

impl UninterruptibleTool {
    fn new(id: Option<&str>, name: &str, job_id: Option<&str>) -> Self {
        fn bounded(text: &str) -> Option<&str> {
            (text.len() <= 128 && !text.chars().any(char::is_control)).then_some(text)
        }
        Self {
            call_id: id.and_then(bounded).unwrap_or_default().to_owned(),
            job_id: job_id.and_then(bounded).map(Into::into),
            tool_name: bounded(name).unwrap_or_default().to_owned(),
        }
    }

    pub fn reason(&self) -> &'static str {
        if self.tool_name == "shell" {
            "not eligible for forced interruption: teardown of all shell descendants cannot be confirmed"
        } else {
            "not eligible for forced interruption: teardown cannot be confirmed"
        }
    }
}

impl Coordinator {
    pub(crate) fn block(&self, run: RunId, incarnation: &str, kind: RestartBlockerKind) {
        self.block_with(run, incarnation, kind, None);
    }

    pub(crate) fn block_uninterruptible(
        &self,
        run: RunId,
        incarnation: &str,
        kind: RestartBlockerKind,
        id: Option<&str>,
        name: &str,
        job_id: Option<&str>,
    ) {
        self.block_with(
            run,
            incarnation,
            kind,
            Some(UninterruptibleTool::new(id, name, job_id)),
        );
    }

    fn block_with(
        &self,
        run: RunId,
        incarnation: &str,
        kind: RestartBlockerKind,
        uninterruptible_tool: Option<UninterruptibleTool>,
    ) {
        let mut inner = self.lock();
        if !inner.requested
            || !inner
                .intents
                .get(&run)
                .is_some_and(|i| i.active && i.incarnation == incarnation)
        {
            return;
        }
        let blocker = RestartBlocker {
            run,
            incarnation: incarnation.into(),
            generation: inner.generation,
            kind,
            uninterruptible_tool,
        };
        if inner.blockers.get(&run) == Some(&blocker) {
            return;
        }
        inner.acks.remove(&run);
        inner.blockers.insert(run, blocker);
        if inner.phase == QuiesceState::Checkpointed {
            inner.phase = QuiesceState::WaitingForSafePoints;
        }
        self.changed();
    }

    pub(crate) fn clear_blocker(&self, run: RunId, incarnation: &str) {
        let mut inner = self.lock();
        if inner
            .blockers
            .get(&run)
            .is_some_and(|b| b.incarnation == incarnation)
        {
            inner.blockers.remove(&run);
            self.changed();
        }
    }
}

impl crate::AgentRuntime {
    pub fn pending_approvals(&self) -> Vec<ApprovalSnapshot> {
        use sandbox::approval::{ApprovalRegistry, PAGE_MAX};
        let Some(registry) = ApprovalRegistry::existing(self.event_bus().as_ref()) else {
            return Vec::new();
        };
        let mut pending: Vec<ApprovalSnapshot> = Vec::new();
        loop {
            let page = registry.list_pending(pending.last().map(|a| a.attempt), PAGE_MAX);
            let last = page.len() < PAGE_MAX;
            pending.extend(page);
            if last {
                return pending;
            }
        }
    }

    /// Only bounded identities and categories, never tool arguments or output.
    pub fn restart_blockers(&self) -> Vec<RestartBlocker> {
        let approvals: std::collections::BTreeSet<String> = self
            .pending_approvals()
            .into_iter()
            .map(|approval| approval.run_id)
            .collect();
        let accepted = self.accepted_chat_resumes();
        let inner = self.shared.quiesce.lock();
        if !inner.requested {
            return Vec::new();
        }
        let blockers: Vec<_> = inner
            .intents
            .values()
            .filter_map(|intent| {
                let run = intent.run_id;
                if accepted.contains_key(&run)
                    || !intent.active
                    || inner.unstarted.contains(&run)
                    || intent.wait == ResumeWait::AdmissionQueued
                {
                    return None;
                }
                let acknowledged =
                    inner
                        .acks
                        .get(&run)
                        .is_some_and(|(generation, incarnation, revision)| {
                            *generation == inner.generation
                                && *incarnation == intent.incarnation
                                && *revision == *inner.revisions.get(&run).unwrap_or(&0)
                        });
                if acknowledged {
                    return None;
                }
                let mut blocker = inner
                    .blockers
                    .get(&run)
                    .filter(|b| {
                        b.generation == inner.generation && b.incarnation == intent.incarnation
                    })
                    .cloned()
                    .unwrap_or_else(|| RestartBlocker {
                        run,
                        incarnation: intent.incarnation.clone(),
                        generation: inner.generation,
                        uninterruptible_tool: None,
                        kind: if intent.wait == ResumeWait::Admission {
                            RestartBlockerKind::InFlightAdmission
                        } else {
                            RestartBlockerKind::AwaitingSafePoint
                        },
                    });
                if approvals.contains(&run.to_string()) {
                    blocker.kind = RestartBlockerKind::ApprovalPending;
                }
                Some(blocker)
            })
            .chain(accepted.iter().map(|(run, incarnation)| RestartBlocker {
                run: *run,
                incarnation: incarnation.clone(),
                generation: inner.generation,
                kind: RestartBlockerKind::AcceptedResumePending,
                uninterruptible_tool: None,
            }))
            .collect();
        drop(inner);
        blockers
            .into_iter()
            .flat_map(|mut blocker| {
                // A yielded shell can hold up the same run as a later tool.
                // Keep both causes, with the actionable shell first; a plain
                // safe-point wait has no extra cause to retain.
                let concurrent_tool = blocker.kind == RestartBlockerKind::UnfinishedToolBatch
                    && blocker
                        .uninterruptible_tool
                        .as_ref()
                        .is_some_and(|tool| tool.tool_name != "shell");
                if !(concurrent_tool || blocker.kind == RestartBlockerKind::AwaitingSafePoint) {
                    return [Some(blocker), None];
                }
                let Some(job) = self.running_restart_shell_job(blocker.run) else {
                    return [Some(blocker), None];
                };
                let concurrent = concurrent_tool.then(|| blocker.clone());
                blocker.kind = RestartBlockerKind::ShellRunning;
                blocker.uninterruptible_tool = Some(UninterruptibleTool::new(
                    job.call_id.as_deref(),
                    "shell",
                    Some(job.identity.id()),
                ));
                [Some(blocker), concurrent]
            })
            .flatten()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::UninterruptibleTool;

    #[test]
    fn a_job_handle_is_not_reported_as_a_call_id_and_no_id_is_rewritten() {
        let missing = UninterruptibleTool::new(None, "shell", Some("job-6"));
        assert_eq!(missing.call_id, "");
        assert_eq!(missing.job_id.as_deref(), Some("job-6"));
        let with_call = UninterruptibleTool::new(Some("call-1"), "shell", Some("job-6"));
        assert_eq!(with_call.call_id, "call-1");
        let invalid = UninterruptibleTool::new(Some("call\n1"), "shell", Some(&"x".repeat(129)));
        assert_eq!(invalid.call_id, "");
        assert!(invalid.job_id.is_none());
    }
}
