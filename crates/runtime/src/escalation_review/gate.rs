use std::{
    future::Future,
    path::Path,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

#[cfg(test)]
use config::EscalationApproval;
use event_bus::event::{
    ESCALATION_VERDICT_YOLO, ESCALATION_VERDICT_YOLO_UNSANDBOXED, diagnostic_codes,
};
use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, EventBus};
use sandbox::approval::{ApprovalGate, ApprovalOutcome, ApprovalWaitKind};
use tools::{
    ToolExecutionContext,
    tools::shell_escalation::{
        EscalationDecision, FileAccessRequest, PinHost, PinnedDecision, ShellAccess,
        ShellEscalationGate,
    },
};

use super::{
    CONSECUTIVE_DENIAL_LIMIT, HarnessFacts, LinkAnchor, PullRequestInput, QuickModelReviewer,
    ReviewContext, ReviewError, ReviewVerdict, UnsyncedCause,
};
use crate::{
    RunId,
    pull_requests::PullRequestService,
    runtime::Shared,
    sandbox_settings::{EscalationSnapshot, ReviewRoute},
};

mod owned_repo;

const HUMAN_APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);

/// Identity of the in-memory evidence snapshot used for an automatic review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvidenceStamp {
    pub revision: u64,
    pub synced: bool,
    pub(crate) lane: Option<super::lane_brief::LaneStamp>,
}

/// The link and context snapshot used by an automatic review. A provider failure
/// after a snapshot was taken cannot reopen a stale call via human fallback.
/// Newer facts do not change the link; only its lifecycle does.
struct LinkWatch(Mutex<Option<Watched>>);

struct Watched {
    anchor: LinkAnchor,
    stamp: EvidenceStamp,
    /// The final-review item the review was given, when one was presented.
    final_reviews: Option<super::FinalReviewsWatch>,
}

impl Default for LinkWatch {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl LinkWatch {
    fn note(
        &self,
        anchor: LinkAnchor,
        stamp: EvidenceStamp,
        final_reviews: Option<super::FinalReviewsWatch>,
    ) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Watched {
            anchor,
            stamp,
            final_reviews,
        });
    }

    fn noted(&self) -> Option<Watched> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|watched| Watched {
                anchor: watched.anchor,
                stamp: watched.stamp,
                final_reviews: watched.final_reviews.clone(),
            })
    }
}

pub struct SandboxEscalationGate {
    settings: Arc<crate::sandbox_settings::ReviewSettings>,
    reviewer: Option<Arc<QuickModelReviewer>>,
    pub(super) bus: Arc<EventBus>,
    pub(super) human_timeout: Duration,
    runtime: Option<Weak<Shared>>,
    owned_repo: owned_repo::OwnedRepoPass,
}

impl SandboxEscalationGate {
    pub(crate) fn new(
        settings: Arc<crate::sandbox_settings::ReviewSettings>,
        reviewer: Option<Arc<QuickModelReviewer>>,
        bus: Arc<EventBus>,
    ) -> Self {
        Self {
            settings,
            reviewer,
            bus,
            human_timeout: HUMAN_APPROVAL_TIMEOUT,
            runtime: None,
            owned_repo: owned_repo::OwnedRepoPass::default(),
        }
    }

    pub(crate) fn with_runtime(mut self, runtime: Weak<Shared>) -> Self {
        self.runtime = Some(runtime);
        self
    }

    fn diagnose(&self, ctx: &ToolExecutionContext, severity: DiagnosticSeverity, verdict: &str) {
        self.bus.emit(Event::new(DiagnosticEvent {
            source: "sandbox".into(),
            severity,
            code: diagnostic_codes::ESCALATION_REVIEW.into(),
            detail: verdict.to_owned(),
            run_id: Some(ctx.run_id.clone()),
            thread_id: ctx.thread_id.clone(),
            call_id: ctx.call_id.clone(),
        }));
    }

    async fn human(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
        access: ShellAccess,
        operation: tools::tools::shell_escalation::ShellOperation,
    ) -> EscalationDecision {
        let kind = match access {
            ShellAccess::Host => "shell_escalation",
            ShellAccess::Network => "shell_network",
        };
        let call_id = ctx.call_id.as_deref().unwrap_or_default();
        match ApprovalGate::new(self.bus.clone(), self.human_timeout).request_for(sandbox::approval::ApprovalRequest {
            kind: match operation {
                tools::tools::shell_escalation::ShellOperation::Start => ApprovalWaitKind::ShellStart,
                tools::tools::shell_escalation::ShellOperation::StdinOrClose => ApprovalWaitKind::ShellStdinOrClose,
            },
            run_id: &ctx.run_id, thread_id: ctx.thread_id.as_deref(), tool_name: "shell", call_id,
            input: Some(serde_json::json!({"command":command, "justification":justification, "kind":kind})),
        }).await {
            ApprovalOutcome::Approved => EscalationDecision::Approve,
            ApprovalOutcome::Denied | ApprovalOutcome::Cancelled => EscalationDecision::Deny { reason: "shell escalation denied by user".into() },
            ApprovalOutcome::TimedOut => EscalationDecision::Deny { reason: "shell escalation approval timed out".into() },
            ApprovalOutcome::Shutdown(shutdown) => EscalationDecision::Shutdown(shutdown),
        }
    }

    async fn human_file_access(
        &self,
        ctx: &ToolExecutionContext,
        request: &FileAccessRequest,
    ) -> EscalationDecision {
        let call_id = ctx.call_id.as_deref().unwrap_or_default();
        let path = request
            .paths
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let mut input = serde_json::json!({
            "kind": "file_access",
            "tool": request.tool,
            "path": path,
            "access": if request.write { "write" } else { "read" },
            "justification": request.justification,
        });
        if let Some(change) = &request.change {
            input["change"] = change.clone().into();
        }
        match ApprovalGate::new(self.bus.clone(), self.human_timeout)
            .request_for(sandbox::approval::ApprovalRequest {
                kind: ApprovalWaitKind::FileOperation,
                run_id: &ctx.run_id,
                thread_id: ctx.thread_id.as_deref(),
                tool_name: &request.tool,
                call_id,
                input: Some(input),
            })
            .await
        {
            ApprovalOutcome::Approved => EscalationDecision::Approve,
            ApprovalOutcome::Denied | ApprovalOutcome::Cancelled => EscalationDecision::Deny {
                reason: "file access escalation denied by user".into(),
            },
            ApprovalOutcome::TimedOut => EscalationDecision::Deny {
                reason: "file access escalation approval timed out".into(),
            },
            ApprovalOutcome::Shutdown(shutdown) => EscalationDecision::Shutdown(shutdown),
        }
    }

    fn pull_request_service(&self) -> Option<PullRequestService> {
        self.runtime
            .as_ref()?
            .upgrade()?
            .pull_requests
            .get()
            .cloned()
    }

    /// The approver's view of this run: real user requests, approved rules and, when the thread
    /// tracks a pull request, the facts read just before. Synchronous: nothing is fetched here.
    /// `Ok(None)` only for a gate with no runtime attached. A connected runtime that is gone,
    /// or a run without context, is an error that names the missing premise.
    fn review_context_for(
        &self,
        ctx: &ToolExecutionContext,
        harness_facts: Option<HarnessFacts>,
        justification: Option<&str>,
    ) -> Result<Option<(ReviewContext, EvidenceStamp)>, ReviewError> {
        let Some(weak) = self.runtime.as_ref() else {
            return Ok(None);
        };
        let no_context = ReviewError::Unsynced(UnsyncedCause::NoContext);
        let runtime = crate::AgentRuntime::from_weak(weak).ok_or(no_context)?;
        let shared = &runtime.shared;
        let run_id = ctx.run_id.parse::<RunId>().map_err(|_| no_context)?;
        let rules = match shared.project_of(run_id) {
            Some(project) => project.rules.clone(),
            None => shared.rules(),
        };
        let (context, stamp) = runtime.escalation_review_context(
            run_id,
            rules.as_deref(),
            harness_facts,
            justification,
        )?;
        let sink = super::ManifestSink::new(
            self.bus.clone(),
            &ctx.run_id,
            ctx.thread_id.clone(),
            ctx.call_id.clone(),
        );
        Ok(Some((context.recorded_to(sink), stamp)))
    }

    /// The run's own verification of the merge being reviewed, only for a direct call the run's
    /// loop is stopped on: not an escalated job's stdin, and not a `run_js` child call.
    fn run_verification(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        execution: &tools::tools::shell_escalation::ShellExecutionContext<'_>,
    ) -> Option<super::RunVerification> {
        if !matches!(
            execution.operation,
            tools::tools::shell_escalation::ShellOperation::Start
        ) || ctx.parent_call_id.is_some()
        {
            return None;
        }
        let shared = self.runtime.as_ref()?.upgrade()?;
        shared.run_verifications.item_for(
            ctx.run_id.parse::<RunId>().ok()?,
            ctx.call_id.as_deref()?,
            command,
            execution.cwd?,
            execution.access,
            std::time::Instant::now(),
        )
    }

    /// The final-review verdict lines for the same merge, when the run's own verification pins an
    /// explicit repository and the registered final Reviewers present a consistent set for it.
    fn final_reviews(
        &self,
        ctx: &ToolExecutionContext,
        run_verification: Option<&super::RunVerification>,
    ) -> Option<super::FinalReviewsSet> {
        let target = run_verification?.review_target()?;
        let runtime = self
            .runtime
            .as_ref()
            .and_then(crate::AgentRuntime::from_weak)?;
        let caller = ctx.run_id.parse::<RunId>().ok()?;
        let candidates = runtime.final_review_candidates(caller)?;
        super::final_reviews::select(
            candidates.parent,
            &candidates.thread,
            &target,
            candidates.sources,
        )
    }

    fn input_stamp(&self, ctx: &ToolExecutionContext) -> Option<EvidenceStamp> {
        let shared = self.runtime.as_ref()?.upgrade()?;
        let run_id = ctx.run_id.parse::<crate::RunId>().ok()?;
        shared
            .review_runs
            .lock()
            .ok()?
            .get(&run_id)
            .map(|run| run.stamp())
    }

    /// Read under the thread the run was bound to when it started (`ctx.thread_id`), never
    /// looked up again: a hand-off may since have removed the live binding.
    fn settings_snapshot(&self, ctx: &ToolExecutionContext) -> Option<EscalationSnapshot> {
        self.settings.snapshot(ctx.thread_id.as_deref())
    }

    async fn invalidation(
        &self,
        ctx: &ToolExecutionContext,
        settings: Option<EscalationSnapshot>,
        starting_stamp: Option<EvidenceStamp>,
        reviewed_stamp: Option<EvidenceStamp>,
        watch: &LinkWatch,
    ) -> Option<&'static str> {
        let watched = watch.noted();
        let link_changed = if let Some(watched) = &watched {
            !watched
                .anchor
                .still_holds(self.pull_request_service().as_ref(), &ctx.run_id)
                .await
        } else {
            false
        };
        let stamp = reviewed_stamp.or(watched.as_ref().map(|watched| watched.stamp));
        let review_changed = stamp.is_some_and(|expected| {
            self.runtime
                .as_ref()
                .and_then(crate::AgentRuntime::from_weak)
                .and_then(|runtime| runtime.current_review_stamp(ctx.run_id.parse().ok()?))
                != Some(expected)
        });
        let final_reviews_changed = watched
            .as_ref()
            .and_then(|watched| watched.final_reviews.as_ref())
            .is_some_and(|expected| {
                self.runtime
                    .as_ref()
                    .and_then(crate::AgentRuntime::from_weak)
                    .and_then(|runtime| {
                        runtime.final_review_watch(ctx.run_id.parse().ok()?, expected)
                    })
                    .is_none_or(|current| &current != expected)
            });
        if link_changed
            || review_changed
            || final_reviews_changed
            || starting_stamp.is_some_and(|stamp| self.input_stamp(ctx) != Some(stamp))
        {
            Some("review context changed during review")
        } else if settings.is_none_or(|expected| self.settings.reread(expected) != Some(expected)) {
            Some("settings changed during review")
        } else {
            None
        }
    }

    /// The run's breaker state: the shared streaks, the run, and how many real
    /// user inputs its lineage sees now. None outside a runtime.
    fn denial_streak(&self, ctx: &ToolExecutionContext) -> Option<(Arc<Shared>, RunId, usize)> {
        let shared = self.runtime.as_ref()?.upgrade()?;
        let run_id = ctx.run_id.parse::<RunId>().ok()?;
        let user_inputs = shared
            .review_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&run_id)?
            .visible_request_count();
        Some((shared, run_id, user_inputs))
    }

    /// Use the current generation for handoff admission; a newer generation
    /// may already have reached the limit while an older review was pending.
    /// `suspension` linearizes admission with `record_denial` under the same
    /// mutex. An admitted handoff may emit its dialog after a later denial
    /// reaches the limit; the mutex is never held while waiting for approval.
    fn suspended_decision(
        &self,
        ctx: &ToolExecutionContext,
        label: &str,
        streak: &Option<(Arc<Shared>, RunId, usize)>,
    ) -> Option<EscalationDecision> {
        let (shared, run_id, user_inputs) = streak.as_ref()?;
        let current_inputs = self
            .denial_streak(ctx)
            .map_or(*user_inputs, |(_, _, inputs)| inputs);
        let last = shared
            .escalation_denials
            .suspension(*run_id, current_inputs)?;
        Some(EscalationDecision::Suspended {
            reason: format!(
                "{label} refused without review: the automatic reviewer denied {CONSECUTIVE_DENIAL_LIMIT} consecutive requests in this run (last: {last}). Further requests are refused until the user sends new input to this conversation."
            ),
        })
    }

    /// Applies `sandbox.escalation_approval` identically for every escalation
    /// kind: off denies, user asks, auto reviews and may fall back to the user,
    /// yolo approves without review or prompt and runs the call unsandboxed
    /// ([`EscalationDecision::ApproveWithoutSandbox`]).
    /// Approval is void if the settings change while the decision is pending.
    /// After [`CONSECUTIVE_DENIAL_LIMIT`] consecutive reviewer denials, auto
    /// refuses without review until the user sends new input.
    #[cfg(test)]
    async fn arbitrate<R, RF, H, HF>(
        &self,
        ctx: &ToolExecutionContext,
        label: &str,
        review: R,
        human: H,
    ) -> EscalationDecision
    where
        R: FnOnce(Arc<QuickModelReviewer>) -> RF,
        RF: Future<Output = Result<(ReviewVerdict, Option<EvidenceStamp>), ReviewError>>,
        H: FnOnce() -> HF,
        HF: Future<Output = EscalationDecision>,
    {
        self.arbitrate_watching(ctx, label, review, human, &LinkWatch::default())
            .await
    }

    /// [`Self::arbitrate`], also voiding an approval whose review used a pull request link that
    /// `watch` shows has since changed. Like a change of the user's evidence it neither counts a
    /// denial nor resets the streak.
    async fn arbitrate_watching<R, RF, H, HF>(
        &self,
        ctx: &ToolExecutionContext,
        label: &str,
        review: R,
        human: H,
        watch: &LinkWatch,
    ) -> EscalationDecision
    where
        R: FnOnce(Arc<QuickModelReviewer>) -> RF,
        RF: Future<Output = Result<(ReviewVerdict, Option<EvidenceStamp>), ReviewError>>,
        H: FnOnce() -> HF,
        HF: Future<Output = EscalationDecision>,
    {
        let settings = self.settings_snapshot(ctx);
        let route = ReviewRoute::from_mode(settings.map(|settings| settings.mode));
        if route == ReviewRoute::Unreviewed {
            // Neither reviewer nor user is consulted, nothing is pending that
            // settings or context could invalidate, and the denial breaker is
            // left untouched: this approval is not evidence of a valid review.
            self.diagnose(ctx, DiagnosticSeverity::Info, ESCALATION_VERDICT_YOLO);
            return EscalationDecision::ApproveWithoutSandbox;
        }
        let starting_stamp = self.input_stamp(ctx);
        let mut reviewed_stamp = None;
        // Capture the input generation in every mode: a valid human approval
        // in User mode resets the same run-local streak as an Auto approval.
        let streak = self.denial_streak(ctx);
        // The reviewer's own denial reason, when the outcome hinges on it.
        let mut counted = None;
        let decision = match route {
            ReviewRoute::Deny => EscalationDecision::Deny {
                reason: if settings.is_none() {
                    format!("{label} settings unavailable")
                } else {
                    format!("{label} is disabled")
                },
            },
            ReviewRoute::Unreviewed => unreachable!("handled without a pending review"),
            ReviewRoute::User => human().await,
            ReviewRoute::Reviewer => {
                let fallback = settings.is_some_and(|settings| settings.fallback);
                if let Some(decision) = self.suspended_decision(ctx, label, &streak) {
                    // Neither the reviewer nor the user is asked, even with fallback.
                    decision
                } else {
                    let verdict = match &self.reviewer {
                        Some(reviewer) => review(Arc::clone(reviewer)).await,
                        None => Err(ReviewError::Model),
                    };
                    if let Ok((_, stamp)) = &verdict {
                        reviewed_stamp = *stamp;
                    }
                    let review_status = if verdict.is_err() {
                        "failed"
                    } else {
                        "declined"
                    };
                    let denial = match verdict {
                        Ok((ReviewVerdict::Approve, _)) => None,
                        Ok((ReviewVerdict::Deny { reason }, _)) => {
                            counted = Some(reason.clone());
                            Some(reason)
                        }
                        Err(error) => Some(error.to_string()),
                    };
                    match denial {
                        None => EscalationDecision::Approve,
                        Some(reason) if fallback => {
                            // Do not hand off an invalid snapshot or bypass the breaker.
                            if let Some(stale) = self
                                .invalidation(ctx, settings, starting_stamp, reviewed_stamp, watch)
                                .await
                            {
                                counted = None;
                                EscalationDecision::Deny {
                                    reason: format!("{stale}: {reason}"),
                                }
                            } else if let Some(decision) =
                                self.suspended_decision(ctx, label, &streak)
                            {
                                decision
                            } else {
                                self.diagnose(ctx, DiagnosticSeverity::Info, &format!(
                                    "automatic review {review_status}; requesting user approval: {reason}"
                                ));
                                match human().await {
                                    EscalationDecision::Deny {
                                        reason: human_reason,
                                    } => EscalationDecision::Deny {
                                        reason: format!(
                                            "{human_reason}; automatic review: {reason}"
                                        ),
                                    },
                                    other => other,
                                }
                            }
                        }
                        Some(reason) => EscalationDecision::Deny { reason },
                    }
                }
            }
        };
        if matches!(decision, EscalationDecision::Shutdown(_)) {
            return decision;
        }
        // Environmental invalidation neither counts a denial nor resets the
        // streak, regardless of the model's or human's final answer.
        let invalidation = self
            .invalidation(ctx, settings, starting_stamp, reviewed_stamp, watch)
            .await;
        let decision = if let Some(reason) = invalidation {
            let original = counted.take();
            if matches!(
                decision,
                EscalationDecision::Approve | EscalationDecision::ApproveWithoutSandbox
            ) {
                EscalationDecision::Deny {
                    reason: original.map_or_else(
                        || reason.to_owned(),
                        |original| format!("{reason}; automatic review: {original}"),
                    ),
                }
            } else {
                decision
            }
        } else {
            decision
        };
        if let Some((shared, run_id, user_inputs)) = &streak {
            // Observe input that arrived while this decision was pending. Old
            // completions cannot revive a generation, even before its next call.
            if let Some((_, _, current_inputs)) = self.denial_streak(ctx) {
                shared
                    .escalation_denials
                    .suspension(*run_id, current_inputs);
            }
            match (&decision, &counted) {
                // Only a valid final approval resets, in its starting generation.
                (EscalationDecision::Approve | EscalationDecision::ApproveWithoutSandbox, _) => {
                    shared
                        .escalation_denials
                        .record_approval(*run_id, *user_inputs)
                }
                (
                    EscalationDecision::Deny { .. } | EscalationDecision::Suspended { .. },
                    Some(reason),
                ) => {
                    shared
                        .escalation_denials
                        .record_denial(*run_id, *user_inputs, reason);
                }
                // Environment failures and approvals voided
                // by a context change neither count nor reset.
                (EscalationDecision::Deny { .. } | EscalationDecision::Suspended { .. }, None) => {}
                (EscalationDecision::Shutdown(_), _) => {}
            }
        }
        match &decision {
            EscalationDecision::Approve | EscalationDecision::ApproveWithoutSandbox => {
                self.diagnose(ctx, DiagnosticSeverity::Info, "approved")
            }
            EscalationDecision::Deny { reason } | EscalationDecision::Suspended { reason } => self
                .diagnose(
                    ctx,
                    DiagnosticSeverity::Warning,
                    &format!("denied: {reason}"),
                ),
            EscalationDecision::Shutdown(_) => {}
        }
        decision
    }
}

#[async_trait::async_trait]
impl ShellEscalationGate for SandboxEscalationGate {
    fn runs_without_sandbox(&self, ctx: &ToolExecutionContext) -> bool {
        let yolo = self
            .settings_snapshot(ctx)
            .is_some_and(|settings| settings.mode == config::EscalationApproval::Yolo);
        if yolo {
            self.diagnose(
                ctx,
                DiagnosticSeverity::Info,
                ESCALATION_VERDICT_YOLO_UNSANDBOXED,
            );
        }
        yolo
    }

    async fn decide(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
    ) -> EscalationDecision {
        self.decide_scoped_with_cwd(ctx, command, justification, None, ShellAccess::Host)
            .await
    }

    async fn decide_with_cwd(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
        cwd: Option<&Path>,
    ) -> EscalationDecision {
        self.decide_scoped_with_cwd(ctx, command, justification, cwd, ShellAccess::Host)
            .await
    }

    async fn decide_scoped_with_cwd(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
        cwd: Option<&Path>,
        access: ShellAccess,
    ) -> EscalationDecision {
        self.decide_execution(
            ctx,
            command,
            justification,
            tools::tools::shell_escalation::ShellExecutionContext {
                cwd,
                workspace_root: None,
                access,
                operation: tools::tools::shell_escalation::ShellOperation::Start,
            },
        )
        .await
    }

    async fn decide_execution(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
        execution: tools::tools::shell_escalation::ShellExecutionContext<'_>,
    ) -> EscalationDecision {
        let access = execution.access;
        let watch = &LinkWatch::default();
        self.arbitrate_watching(
            ctx,
            "shell escalation",
            |reviewer| async move {
                // Before the context is built, and holding no lock: a fetch may be awaited.
                let input =
                    PullRequestInput::refreshed(self.pull_request_service().as_ref(), &ctx.run_id)
                        .await;
                let snapshot = self.review_context_for(ctx, input.facts, Some(justification))?;
                let run_verification = self.run_verification(ctx, command, &execution);
                let final_reviews = self.final_reviews(ctx, run_verification.as_ref());
                let (context, stamp) = snapshot.map_or((None, None), |(context, stamp)| {
                    (
                        Some(
                            context
                                .with_run_verification(run_verification)
                                .with_evorch_final_reviews(
                                    final_reviews.as_ref().map(|set| set.item.clone()),
                                ),
                        ),
                        Some(stamp),
                    )
                });
                if let Some(stamp) = stamp {
                    watch.note(input.anchor, stamp, final_reviews.map(|set| set.watch));
                }
                let verdict = reviewer
                    .review_execution_with_context(
                        &ctx.run_id,
                        command,
                        justification,
                        context,
                        execution,
                    )
                    .await;
                verdict.map(|verdict| (verdict, stamp))
            },
            || self.human(ctx, command, justification, access, execution.operation),
            watch,
        )
        .await
    }

    async fn decide_pinned_execution(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
        execution: tools::tools::shell_escalation::ShellExecutionContext<'_>,
        host: PinHost<'_>,
    ) -> PinnedDecision {
        self.pinned_decision(ctx, command, justification, execution, host)
            .await
    }

    async fn decide_file_access(
        &self,
        ctx: &ToolExecutionContext,
        request: &FileAccessRequest,
    ) -> EscalationDecision {
        let watch = &LinkWatch::default();
        self.arbitrate_watching(
            ctx,
            "file access escalation",
            |reviewer| async move {
                let input =
                    PullRequestInput::refreshed(self.pull_request_service().as_ref(), &ctx.run_id)
                        .await;
                let snapshot =
                    self.review_context_for(ctx, input.facts, Some(&request.justification))?;
                let (context, stamp) = snapshot.map_or((None, None), |(context, stamp)| {
                    (Some(context), Some(stamp))
                });
                if let Some(stamp) = stamp {
                    watch.note(input.anchor, stamp, None);
                }
                let verdict = reviewer
                    .review_file_access(&ctx.run_id, request, context)
                    .await;
                verdict.map(|verdict| (verdict, stamp))
            },
            || self.human_file_access(ctx, request),
            watch,
        )
        .await
    }
}

#[cfg(test)]
#[path = "breaker_tests.rs"]
mod breaker_tests;

#[cfg(test)]
mod evidence_tests {
    use super::*;
    use crate::escalation_review::{ReviewRunContext, support::ScriptedModel};

    fn fixture() -> (
        crate::AgentRuntime,
        SandboxEscalationGate,
        ToolExecutionContext,
        ReviewRunContext,
    ) {
        let bus = Arc::new(EventBus::new(32));
        let model = Arc::new(ScriptedModel::new([]));
        let runtime = crate::AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus.clone())),
            model.clone(),
        );
        let id = runtime.reserve_run_id();
        let run = ReviewRunContext::empty(&id.to_string());
        runtime
            .shared
            .review_runs
            .lock()
            .unwrap()
            .insert(id, run.clone());
        let gate = SandboxEscalationGate::new(
            crate::sandbox_settings::ReviewSettings::fixed(config::EscalationApproval::Auto, false),
            Some(Arc::new(QuickModelReviewer::new(model))),
            bus,
        )
        .with_runtime(Arc::downgrade(&runtime.shared));
        (
            runtime,
            gate,
            ToolExecutionContext {
                run_id: id.to_string(),
                thread_id: None,
                call_id: None,
                ..Default::default()
            },
            run,
        )
    }

    #[tokio::test]
    async fn approve_is_rejected_when_host_input_changes_review_snapshot() {
        let (_runtime, gate, ctx, run) = fixture();
        run.add_user_request(&ctx.run_id, "initial request");
        let entered = tokio::sync::Notify::new();
        let changed = tokio::sync::Notify::new();
        let review = gate.arbitrate(
            &ctx,
            "test",
            |_| async {
                let (_, stamp) = gate.review_context_for(&ctx, None, None).unwrap().unwrap();
                entered.notify_one();
                changed.notified().await;
                Ok((ReviewVerdict::Approve, Some(stamp)))
            },
            || async { panic!("no fallback") },
        );
        let input = async {
            entered.notified().await;
            run.add_user_request(&ctx.run_id, "new constraints");
            changed.notify_one();
        };
        let (decision, ()) = tokio::join!(review, input);
        assert!(
            matches!(decision, EscalationDecision::Deny { reason } if reason == "review context changed during review")
        );
    }

    #[tokio::test]
    async fn unsynced_denials_name_the_missing_premise_for_shell_and_file_before_the_model() {
        for cause in [
            UnsyncedCause::NoContext,
            UnsyncedCause::ResyncFailed,
            UnsyncedCause::LaneBrief,
        ] {
            let (runtime, gate, ctx, run) = fixture();
            run.add_user_request(&ctx.run_id, "read docs");
            let id: RunId = ctx.run_id.parse().unwrap();
            match cause {
                UnsyncedCause::NoContext => {
                    runtime.shared.review_runs.lock().unwrap().remove(&id);
                }
                UnsyncedCause::ResyncFailed => run.mark_unsynced(),
                UnsyncedCause::LaneBrief => {
                    let broken = ReviewRunContext::empty("not-a-run-id");
                    broken.add_user_request(&ctx.run_id, "read docs");
                    runtime
                        .shared
                        .review_runs
                        .lock()
                        .unwrap()
                        .insert(id, broken);
                }
            }
            let expected = ReviewError::Unsynced(cause).to_string();
            let request = FileAccessRequest {
                tool: "read".into(),
                paths: vec!["/outside".into()],
                write: false,
                justification: "docs".into(),
                change: None,
                read_range: None,
                search: None,
            };
            // The scripted reviewer has no reply: reaching it would give another reason.
            assert!(
                matches!(gate.decide(&ctx, "pwd", "inspect").await,
                    EscalationDecision::Deny { reason } if reason == expected),
                "{cause:?}"
            );
            assert!(
                matches!(gate.decide_file_access(&ctx, &request).await,
                    EscalationDecision::Deny { reason } if reason == expected),
                "{cause:?}"
            );
        }
    }

    #[tokio::test]
    async fn unsynced_evidence_denies_shell_file_and_web_with_or_without_requests() {
        for populated in [false, true] {
            let (_runtime, gate, ctx, run) = fixture();
            if populated {
                run.add_user_request(&ctx.run_id, "read docs");
            }
            run.mark_unsynced();
            assert!(matches!(
                gate.decide(&ctx, "pwd", "inspect").await,
                EscalationDecision::Deny { .. }
            ));
            let request = FileAccessRequest {
                tool: "read".into(),
                paths: vec!["/outside".into()],
                write: false,
                justification: "docs".into(),
                change: None,
                read_range: None,
                search: None,
            };
            assert!(matches!(
                gate.decide_file_access(&ctx, &request).await,
                EscalationDecision::Deny { .. }
            ));
            let snapshot = crate::escalation_review::review_context(run, None);
            assert!(matches!(
                snapshot,
                Err(ReviewError::Unsynced(UnsyncedCause::ResyncFailed))
            ));
            let context = snapshot.ok().map(|(context, _)| context);
            let verdict = gate
                .reviewer
                .as_ref()
                .unwrap()
                .review_web_fetch(
                    &ctx.run_id,
                    &serde_json::json!({"url":"https://example.com"}),
                    context,
                )
                .await
                .unwrap();
            assert!(matches!(verdict, ReviewVerdict::Deny { .. }));
        }
    }
}
