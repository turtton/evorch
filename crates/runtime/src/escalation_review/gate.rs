use std::{
    future::Future,
    path::Path,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use config::EscalationApproval;
use event_bus::event::{ESCALATION_VERDICT_YOLO, diagnostic_codes};
use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, EventBus};
use sandbox::approval::{ApprovalGate, ApprovalOutcome, ApprovalWaitKind};
use tools::{
    ToolExecutionContext,
    tools::shell_escalation::{
        EscalationDecision, FileAccessRequest, ShellAccess, ShellEscalationGate,
    },
};

use super::{
    CONSECUTIVE_DENIAL_LIMIT, HarnessFacts, LinkAnchor, PullRequestInput, QuickModelReviewer,
    ReviewContext, ReviewError, ReviewVerdict, review_context_with_facts,
};
use crate::{
    RunId, pull_requests::PullRequestService, runtime::Shared, sandbox_settings::ReviewRoute,
};

const HUMAN_APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);

/// Identity of the in-memory evidence snapshot used for an automatic review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvidenceStamp {
    pub revision: u64,
    pub synced: bool,
}

/// The pull request link an automatic review used, noted once the review has a verdict so the
/// final check can tell that the link changed while the review ran. Facts that are merely newer
/// do not change it: only the link's own lifecycle does.
#[derive(Default)]
struct LinkWatch(Mutex<Option<LinkAnchor>>);

impl LinkWatch {
    fn note(&self, anchor: LinkAnchor) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(anchor);
    }

    fn noted(&self) -> Option<LinkAnchor> {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub struct SandboxEscalationGate {
    settings: Arc<Mutex<(EscalationApproval, bool)>>,
    reviewer: Option<Arc<QuickModelReviewer>>,
    pub(super) bus: Arc<EventBus>,
    pub(super) human_timeout: Duration,
    runtime: Option<Weak<Shared>>,
}

impl SandboxEscalationGate {
    pub const fn new(
        settings: Arc<Mutex<(EscalationApproval, bool)>>,
        reviewer: Option<Arc<QuickModelReviewer>>,
        bus: Arc<EventBus>,
    ) -> Self {
        Self {
            settings,
            reviewer,
            bus,
            human_timeout: HUMAN_APPROVAL_TIMEOUT,
            runtime: None,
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
    fn review_context_for(
        &self,
        ctx: &ToolExecutionContext,
        harness_facts: Option<HarnessFacts>,
    ) -> Option<(ReviewContext, EvidenceStamp)> {
        let shared = self.runtime.as_ref().and_then(Weak::upgrade)?;
        let run_id = ctx.run_id.parse::<crate::RunId>().ok()?;
        let run = shared
            .review_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&run_id)
            .cloned()?;
        let rules = match shared.project_of(run_id) {
            Some(project) => project.rules.clone(),
            None => shared.rules(),
        };
        let (context, stamp) =
            review_context_with_facts(run, rules.as_deref(), harness_facts).ok()?;
        let sink = super::ManifestSink::new(
            self.bus.clone(),
            &ctx.run_id,
            ctx.thread_id.clone(),
            ctx.call_id.clone(),
        );
        Some((context.recorded_to(sink), stamp))
    }

    fn current_stamp(&self, ctx: &ToolExecutionContext) -> Option<EvidenceStamp> {
        let shared = self.runtime.as_ref()?.upgrade()?;
        let run_id = ctx.run_id.parse::<crate::RunId>().ok()?;
        shared
            .review_runs
            .lock()
            .ok()?
            .get(&run_id)
            .map(|run| run.stamp())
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
    /// yolo approves without review or prompt.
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
        let settings = self.settings.lock().ok().map(|settings| *settings);
        let route = ReviewRoute::from_mode(settings.map(|(mode, _)| mode));
        if route == ReviewRoute::Unreviewed {
            // Neither reviewer nor user is consulted, nothing is pending that
            // settings or context could invalidate, and the denial breaker is
            // left untouched: this approval is not evidence of a valid review.
            self.diagnose(ctx, DiagnosticSeverity::Info, ESCALATION_VERDICT_YOLO);
            return EscalationDecision::Approve;
        }
        let starting_stamp = self.current_stamp(ctx);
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
                let fallback = settings.is_some_and(|(_, fallback)| fallback);
                if let Some(decision) = self.suspended_decision(ctx, label, &streak) {
                    // Neither the reviewer nor the user is asked, even with fallback.
                    decision
                } else {
                    self.review_automatically(
                        review,
                        |handoff| {
                            let streak = &streak;
                            async move {
                                // Admission is ordered against concurrent denials
                                // by suspension's mutex, not by dialog emission.
                                if let Some(decision) = self.suspended_decision(ctx, label, streak)
                                {
                                    return decision;
                                }
                                self.diagnose(ctx, DiagnosticSeverity::Info, &handoff);
                                human().await
                            }
                        },
                        fallback,
                        &mut reviewed_stamp,
                        &mut counted,
                    )
                    .await
                }
            }
        };
        if matches!(decision, EscalationDecision::Shutdown(_)) {
            return decision;
        }
        // Environmental invalidation neither counts a denial nor resets the
        // streak, regardless of the model's or human's final answer.
        let link_changed = match watch.noted() {
            Some(anchor) => {
                !anchor
                    .still_holds(self.pull_request_service().as_ref(), &ctx.run_id)
                    .await
            }
            None => false,
        };
        let current = self.settings.lock().ok().map(|settings| *settings);
        let current_stamp = self.current_stamp(ctx);
        // An initially unsynced snapshot still permits a human decision when
        // unchanged. Automatic review rejects unsynced evidence at its entry.
        let context_changed = link_changed
            || [starting_stamp, reviewed_stamp]
                .into_iter()
                .flatten()
                .any(|stamp| current_stamp != Some(stamp));
        let settings_changed = current.is_none() || current != settings;
        let decision = if context_changed || settings_changed {
            counted = None;
            if matches!(decision, EscalationDecision::Approve) {
                EscalationDecision::Deny {
                    reason: if context_changed {
                        "review context changed during review".into()
                    } else {
                        format!("{label} settings changed during review")
                    },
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
                (EscalationDecision::Approve, _) => shared
                    .escalation_denials
                    .record_approval(*run_id, *user_inputs),
                (
                    EscalationDecision::Deny { .. } | EscalationDecision::Suspended { .. },
                    Some(reason),
                ) => {
                    shared
                        .escalation_denials
                        .record_denial(*run_id, *user_inputs, reason);
                }
                // Environment failures, critical handoffs, and approvals voided
                // by a context change neither count nor reset.
                (EscalationDecision::Deny { .. } | EscalationDecision::Suspended { .. }, None) => {}
                (EscalationDecision::Shutdown(_), _) => {}
            }
        }
        match &decision {
            EscalationDecision::Approve => self.diagnose(ctx, DiagnosticSeverity::Info, "approved"),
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

    /// One automatic review: the reviewer's verdict, then the user when the
    /// model approved a critical action or declined with fallback enabled.
    /// `counted` receives the reviewer's denial reason. The human callback
    /// receives a diagnostic and rechecks suspension before opening a dialog.
    async fn review_automatically<R, RF, H, HF>(
        &self,
        review: R,
        human: H,
        fallback: bool,
        reviewed_stamp: &mut Option<EvidenceStamp>,
        counted: &mut Option<String>,
    ) -> EscalationDecision
    where
        R: FnOnce(Arc<QuickModelReviewer>) -> RF,
        RF: Future<Output = Result<(ReviewVerdict, Option<EvidenceStamp>), ReviewError>>,
        H: FnOnce(String) -> HF,
        HF: Future<Output = EscalationDecision>,
    {
        let verdict = match &self.reviewer {
            Some(reviewer) => review(Arc::clone(reviewer)).await,
            None => Err(ReviewError::Model),
        };
        if let Ok((_, stamp)) = &verdict {
            *reviewed_stamp = *stamp;
        }
        let (reason, requires_user) = match verdict {
            Ok((ReviewVerdict::Approve, _)) => (None, false),
            Ok((ReviewVerdict::RequiresUser { reason }, _)) => (Some(reason), true),
            Ok((ReviewVerdict::Deny { reason }, _)) => {
                *counted = Some(reason.clone());
                (Some(reason), false)
            }
            Err(error) => (Some(error.to_string()), false),
        };
        match reason {
            None => EscalationDecision::Approve,
            Some(reason) if requires_user => {
                human(format!("automatic review requires user approval: {reason}")).await
            }
            Some(reason) if fallback => {
                human(format!(
                    "automatic review declined; requesting user approval: {reason}"
                ))
                .await
            }
            Some(reason) => EscalationDecision::Deny { reason },
        }
    }
}

#[async_trait::async_trait]
impl ShellEscalationGate for SandboxEscalationGate {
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
                let snapshot = self.review_context_for(ctx, input.facts);
                if self.runtime.is_some() && snapshot.is_none() {
                    return Err(ReviewError::Unsynced);
                }
                let (context, stamp) = snapshot.map_or((None, None), |(context, stamp)| {
                    (Some(context), Some(stamp))
                });
                let verdict = reviewer
                    .review_execution_with_context(
                        &ctx.run_id,
                        command,
                        justification,
                        context,
                        execution,
                    )
                    .await;
                if verdict.is_ok() {
                    watch.note(input.anchor);
                }
                verdict.map(|verdict| (verdict, stamp))
            },
            || self.human(ctx, command, justification, access, execution.operation),
            watch,
        )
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
                let snapshot = self.review_context_for(ctx, input.facts);
                if self.runtime.is_some() && snapshot.is_none() {
                    return Err(ReviewError::Unsynced);
                }
                let (context, stamp) = snapshot.map_or((None, None), |(context, stamp)| {
                    (Some(context), Some(stamp))
                });
                let verdict = reviewer
                    .review_file_access(&ctx.run_id, request, context)
                    .await;
                if verdict.is_ok() {
                    watch.note(input.anchor);
                }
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
            Arc::new(Mutex::new((EscalationApproval::Auto, false))),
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
    async fn requires_user_verdict_asks_user_even_without_deny_fallback() {
        for approved in [false, true] {
            let (_runtime, gate, ctx, _run) = fixture();
            let asked = std::sync::atomic::AtomicBool::new(false);
            let decision = gate
                .arbitrate(
                    &ctx,
                    "test",
                    |_| async {
                        Ok((
                            ReviewVerdict::RequiresUser {
                                reason: "forced push".into(),
                            },
                            None,
                        ))
                    },
                    || async {
                        asked.store(true, std::sync::atomic::Ordering::SeqCst);
                        if approved {
                            EscalationDecision::Approve
                        } else {
                            EscalationDecision::Deny {
                                reason: "shell escalation denied by user".into(),
                            }
                        }
                    },
                )
                .await;
            assert!(asked.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(matches!(decision, EscalationDecision::Approve), approved);
        }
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
                let (_, stamp) = gate.review_context_for(&ctx, None).unwrap();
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
            };
            assert!(matches!(
                gate.decide_file_access(&ctx, &request).await,
                EscalationDecision::Deny { .. }
            ));
            let snapshot = crate::escalation_review::review_context(run, None);
            assert!(matches!(snapshot, Err(ReviewError::Unsynced)));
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
