//! Per-invocation network policy and review, before dispatch to the executor.
use super::*;
use crate::escalation_review::{
    EvidenceStamp, ManifestSink, PullRequestInput, QuickModelReviewer, ReviewContext, ReviewError,
    ReviewVerdict, UnsyncedCause,
};
use crate::network::WebCallReview;
use crate::sandbox_settings::{EscalationSnapshot, ReviewRoute, ReviewSettings};
use config::EscalationApproval;
use sandbox::approval::{ApprovalRequest, ApprovalWaitKind};

use tools::executor::BrowserUploadApproval;

struct Call<'a> {
    name: &'a str,
    id: &'a str,
    input: &'a Value,
}

impl LoopState {
    pub(super) async fn gate_network_tool(
        &mut self,
        name: &str,
        call_id: &str,
        input: &Value,
    ) -> NetworkGate {
        let Some(permissions) = self.shared.executor.tool_permissions(name) else {
            return NetworkGate::Proceed(None);
        };
        if !permissions.network {
            return NetworkGate::Proceed(None);
        }
        let call = Call {
            name,
            id: call_id,
            input,
        };
        let mcp_scope = self.shared.executor.requires_scope_gate(name);
        let decision = if mcp_scope {
            self.mcp_scope_decision(name)
        } else {
            judge_web_network_access(
                &self.policy.capabilities,
                &self.policy.role_name,
                name,
                self.shared
                    .executor
                    .classify_tool(name)
                    .unwrap_or(PolicyDecision::Deny),
                self.runtime()
                    .is_some_and(|runtime| runtime.web_tools_enabled()),
            )
        };
        match decision {
            NetworkAccessDecision::Allow => self.allow_network_call(&call, "tool_policy", ""),
            NetworkAccessDecision::Deny { reason } => {
                if mcp_scope {
                    self.emit_mcp_scope_denial(name, call_id, &reason);
                }
                self.reject_call(&call, "tool_policy", &reason)
            }
            NetworkAccessDecision::Ask { reason } => {
                let outcome = self
                    .request_network_approval(&call, input.clone(), mcp_scope)
                    .await;
                self.finish_network_approval(&call, &reason, mcp_scope, outcome)
            }
            NetworkAccessDecision::Review(kind) => self.gate_web_review(&call, kind).await,
        }
    }

    async fn gate_web_review(&mut self, call: &Call<'_>, kind: WebCallReview) -> NetworkGate {
        let runtime = self.runtime();
        let review_settings = runtime
            .as_ref()
            .map(|runtime| Arc::clone(&runtime.shared.sandbox_escalation));
        let snapshot = review_settings
            .as_ref()
            .and_then(|settings| settings.snapshot(self.thread_id.as_deref()));
        let replay_fetch = kind == WebCallReview::Fetch
            && runtime.as_ref().is_some_and(|runtime| {
                runtime
                    .shared
                    .thread_replay_web_fetch_review
                    .get()
                    .is_some()
            });
        let mode = snapshot.map(|snapshot| match snapshot.mode {
            EscalationApproval::Off if replay_fetch => EscalationApproval::Auto,
            mode => mode,
        });
        match ReviewRoute::from_mode(mode) {
            ReviewRoute::Deny => self.reject_call(
                call,
                "escalation_mode",
                if snapshot.is_none() {
                    "Web review settings unavailable"
                } else {
                    "Web call review is disabled by sandbox.escalation_approval=off"
                },
            ),
            ReviewRoute::Unreviewed => self
                .allow_network_call(call, "escalation_mode", "yolo: allowed without review")
                .with_web_review(snapshot, None),
            ReviewRoute::Reviewer => {
                let Some(settings) = review_settings else {
                    return self.reject_call(
                        call,
                        "escalation_mode",
                        "Web review settings unavailable",
                    );
                };
                self.review_web_automatically(call, kind, snapshot, settings)
                    .await
            }
            ReviewRoute::User => {
                let (approval_input, upload_approval) = if kind == WebCallReview::Upload {
                    match self.collect_upload(call).await {
                        Ok((upload, approval)) => (upload_confirmation(&upload), Some(approval)),
                        Err(result) => return result,
                    }
                } else {
                    (call.input.clone(), None)
                };
                if let Err(result) = self.check_web_settings(call, snapshot) {
                    return result;
                }
                let outcome = self
                    .request_network_approval(call, approval_input, false)
                    .await;
                if matches!(outcome, Ok(ApprovalOutcome::Approved))
                    && let Err(result) = self.check_web_settings(call, snapshot)
                {
                    return result;
                }
                self.finish_network_approval(call, "Web call requires approval", false, outcome)
                    .with_web_review(snapshot, upload_approval)
            }
        }
    }

    async fn review_web_automatically(
        &mut self,
        call: &Call<'_>,
        kind: WebCallReview,
        snapshot: Option<EscalationSnapshot>,
        settings: Arc<ReviewSettings>,
    ) -> NetworkGate {
        let upload = if kind == WebCallReview::Upload {
            match self.collect_upload(call).await {
                Ok(upload) => Some(upload),
                Err(result) => return result,
            }
        } else {
            None
        };
        // Stored facts only: a web or upload review never waits for gh or git.
        let service = self
            .runtime()
            .and_then(|runtime| runtime.shared.pull_requests.get().cloned());
        let run = self.task.run_id.to_string();
        let pull_requests = PullRequestInput::snapshot(service.as_ref(), &run).await;
        let (context, stamp) = match self.web_review_context(call, &run, &pull_requests) {
            Ok(snapshot) => snapshot,
            Err(error) => return self.reject_call(call, "auto_review", &error.to_string()),
        };
        let reviewer =
            QuickModelReviewer::new(Arc::clone(&self.shared.model)).with_review_settings(settings);
        let review = async {
            match &upload {
                Some((upload, _)) => {
                    reviewer
                        .review_upload(&run, upload.clone(), Some(context))
                        .await
                }
                None => {
                    reviewer
                        .review_web_request(&run, call.name, call.input, Some(context))
                        .await
                }
            }
        };
        let verdict = tokio::select! {
            biased;
            changed = self.channels.cancel_rx.changed() => {
                return self.interrupt_network_wait(call, "auto_review", changed.is_ok());
            }
            verdict = review => verdict,
        };
        let denial = match verdict {
            Ok(ReviewVerdict::Approve) => None,
            Ok(ReviewVerdict::Deny { reason }) => Some(reason),
            Err(error) => return self.reject_call(call, "auto_review", &error.to_string()),
        };
        let validate = async |state: &Self| {
            let link_holds = pull_requests
                .anchor
                .still_holds(service.as_ref(), &run)
                .await;
            state.check_web_evidence(call, stamp, link_holds)?;
            state.check_web_settings(call, snapshot)
        };
        if let Err(result) = validate(self).await {
            return result;
        }
        let decision = if let Some(reason) = denial {
            // Replay may review fetch while off, but cannot enter a human wait.
            if !snapshot.is_some_and(|settings| {
                settings.mode == EscalationApproval::Auto && settings.fallback
            }) {
                return self.reject_call(call, "auto_review", &reason);
            }
            self.audit_network_call(
                call,
                "deny",
                "auto_review",
                &format!("automatic review declined; requesting user approval: {reason}"),
            );
            let input = upload.as_ref().map_or_else(
                || call.input.clone(),
                |(input, _)| upload_confirmation(input),
            );
            let outcome = self.request_network_approval(call, input, false).await;
            if matches!(outcome, Ok(ApprovalOutcome::Approved))
                && let Err(result) = validate(self).await
            {
                return result;
            }
            if matches!(outcome, Err(NetworkGate::Reject(_))) {
                return self.reject_call(
                    call,
                    "user_review",
                    &format!("review was interrupted: {reason}"),
                );
            }
            self.finish_network_approval(call, &reason, false, outcome)
        } else {
            self.allow_network_call(call, "auto_review", "approved")
        };
        decision.with_web_review(snapshot, upload.map(|(_, approval)| approval))
    }

    fn web_review_context(
        &self,
        call: &Call<'_>,
        run_id: &str,
        facts: &PullRequestInput,
    ) -> Result<(ReviewContext, EvidenceStamp), ReviewError> {
        let runtime = self
            .runtime()
            .ok_or(ReviewError::Unsynced(UnsyncedCause::NoContext))?;
        let (context, stamp) = runtime.escalation_review_context(
            self.task.run_id,
            self.shared.rules.as_deref(),
            facts.facts.clone(),
            None,
        )?;
        let sink = ManifestSink::new(
            Arc::clone(&self.shared.bus),
            run_id,
            self.thread_id.clone(),
            Some(call.id.to_owned()),
        );
        Ok((context.recorded_to(sink), stamp))
    }

    fn check_web_evidence(
        &self,
        call: &Call<'_>,
        stamp: EvidenceStamp,
        link_holds: bool,
    ) -> Result<(), NetworkGate> {
        // Read after the async link check, including after a human approval.
        let current = self
            .runtime()
            .and_then(|runtime| runtime.current_review_stamp(self.task.run_id));
        if link_holds && current == Some(stamp) && stamp.synced {
            Ok(())
        } else {
            Err(self.reject_call(call, "auto_review", "review context changed during review"))
        }
    }

    fn check_web_settings(
        &self,
        call: &Call<'_>,
        expected: Option<EscalationSnapshot>,
    ) -> Result<(), NetworkGate> {
        if expected.is_some() && web_dispatch_current(self.runtime().as_ref(), expected) {
            Ok(())
        } else {
            Err(self.reject_call(
                call,
                "escalation_mode",
                "Web review settings changed during review",
            ))
        }
    }

    async fn collect_upload(
        &mut self,
        call: &Call<'_>,
    ) -> Result<(Value, BrowserUploadApproval), NetworkGate> {
        let run = self.task.run_id.to_string();
        let executor = Arc::clone(&self.shared.executor);
        tokio::select! {
            biased;
            changed = self.channels.cancel_rx.changed() => Err(self.interrupt_network_wait(call, "upload_validation", changed.is_ok())),
            upload = executor.browser_upload_review(&run, call.id, call.input) => {
                upload.map_err(|reason| self.reject_call(call, "upload_validation", &reason))
            }
        }
    }

    async fn request_network_approval(
        &mut self,
        call: &Call<'_>,
        input: Value,
        mcp_scope: bool,
    ) -> Result<ApprovalOutcome, NetworkGate> {
        let gate = ApprovalGate::new(Arc::clone(&self.shared.bus), WEB_APPROVAL_TIMEOUT);
        let run = self.task.run_id.to_string();
        let kind = if mcp_scope {
            ApprovalWaitKind::McpScope
        } else {
            ApprovalWaitKind::NetworkScope
        };
        tokio::select! {
            biased;
            changed = self.channels.cancel_rx.changed() => Err(self.interrupt_network_wait(call, "user_review", changed.is_ok())),
            outcome = gate.request_for(ApprovalRequest {
                kind, run_id: &run, thread_id: self.thread_id.as_deref(), tool_name: call.name,
                call_id: call.id, input: Some(input),
            }) => Ok(outcome),
        }
    }

    fn finish_network_approval(
        &self,
        call: &Call<'_>,
        reason: &str,
        mcp_scope: bool,
        outcome: Result<ApprovalOutcome, NetworkGate>,
    ) -> NetworkGate {
        match outcome {
            Err(result) => result,
            Ok(ApprovalOutcome::Shutdown(proof)) => NetworkGate::Shutdown(proof),
            Ok(ApprovalOutcome::Approved) => {
                self.allow_network_call(call, "user_review", "approved")
            }
            Ok(
                outcome @ (ApprovalOutcome::Denied
                | ApprovalOutcome::TimedOut
                | ApprovalOutcome::Cancelled),
            ) => {
                if mcp_scope {
                    self.emit_mcp_scope_denial(call.name, call.id, reason);
                }
                let status = if matches!(outcome, ApprovalOutcome::TimedOut) {
                    "timed out"
                } else {
                    "denied"
                };
                self.reject_call(call, "user_review", &format!("approval {status}: {reason}"))
            }
        }
    }

    fn interrupt_network_wait(
        &mut self,
        call: &Call<'_>,
        reviewer: &str,
        changed: bool,
    ) -> NetworkGate {
        if changed && let Some(kind) = self.interrupted() {
            self.finish_interrupted(kind);
            NetworkGate::Cancelled
        } else {
            self.reject_call(call, reviewer, "review was interrupted")
        }
    }

    fn allow_network_call(&self, call: &Call<'_>, reviewer: &str, reason: &str) -> NetworkGate {
        self.audit_network_call(call, "allow", reviewer, reason);
        NetworkGate::Proceed(None)
    }

    /// Keep audit/diagnostic reasons bare and add agent guidance only at the
    /// rejection boundary, including policy and stale-context denials.
    fn reject_call(&self, call: &Call<'_>, reviewer: &str, reason: &str) -> NetworkGate {
        self.audit_network_call(call, "deny", reviewer, reason);
        NetworkGate::Reject(Box::new(ToolResult::error(format!(
            "{reason}\n{}",
            crate::escalation_review::DENIAL_GUIDANCE
        ))))
    }

    fn audit_network_call(&self, call: &Call<'_>, decision: &str, reviewer: &str, reason: &str) {
        emit_network_audit(
            &self.shared.bus,
            &self.task.run_id.to_string(),
            call,
            decision,
            reviewer,
            reason,
        );
    }
}

impl NetworkGate {
    fn with_web_review(
        self,
        settings: Option<EscalationSnapshot>,
        upload: Option<BrowserUploadApproval>,
    ) -> Self {
        match (self, settings) {
            (Self::Proceed(None), Some(settings)) => {
                Self::Proceed(Some(Box::new(WebDispatch { settings, upload })))
            }
            (result, _) => result,
        }
    }
}

pub(super) fn web_dispatch_current(
    runtime: Option<&crate::AgentRuntime>,
    settings: Option<EscalationSnapshot>,
) -> bool {
    runtime.is_some_and(|runtime| {
        runtime.web_tools_enabled()
            && settings.is_none_or(|expected| runtime.escalation_snapshot_current(expected))
    })
}

/// The destination checks of one `web_fetch` or `web_search` dispatch: only yolo relaxes
/// them. A reviewed call follows the snapshot it was allowed under; a call allowed by tool
/// policy or by the user reads the thread's settings now, after any approval wait.
/// Unreadable settings keep the checks.
pub(super) fn web_destination_checks(
    runtime: Option<&crate::AgentRuntime>,
    thread: Option<&str>,
    reviewed: Option<EscalationSnapshot>,
) -> tools::DestinationChecks {
    let mode = match reviewed {
        Some(snapshot) => Some(snapshot.mode),
        None => runtime
            .and_then(|runtime| runtime.effective_sandbox_review(thread))
            .map(|(mode, _)| mode),
    };
    if mode == Some(EscalationApproval::Yolo) {
        tools::DestinationChecks::LimitsOnly
    } else {
        tools::DestinationChecks::Enforced
    }
}

pub(super) fn stale_web_dispatch(
    bus: &event_bus::EventBus,
    run_id: &str,
    name: &str,
    id: &str,
    input: &Value,
) -> ToolResult {
    let reason = "Web review settings changed before dispatch";
    emit_network_audit(
        bus,
        run_id,
        &Call { name, id, input },
        "deny",
        "escalation_mode",
        reason,
    );
    ToolResult::error(format!(
        "{reason}\n{}",
        crate::escalation_review::DENIAL_GUIDANCE
    ))
}

fn emit_network_audit(
    bus: &event_bus::EventBus,
    run_id: &str,
    call: &Call<'_>,
    decision: &str,
    reviewer: &str,
    reason: &str,
) {
    let detail = serde_json::json!({
        "tool": call.name,
        "input": call.input,
        "decision": decision,
        "reviewer": reviewer,
        "reason": reason,
    })
    .to_string();
    bus.emit(Event::new(DiagnosticEvent {
        source: "network_access".into(),
        severity: if decision == "allow" {
            DiagnosticSeverity::Info
        } else {
            DiagnosticSeverity::Warning
        },
        code: diagnostic_codes::TOOL_CALL_ACCESS.into(),
        detail,
        run_id: Some(run_id.into()),
        thread_id: None,
        call_id: Some(call.id.into()),
    }));
}

/// Display metadata only; do not include file contents or a full frame URL.
fn upload_confirmation(upload: &Value) -> Value {
    let files: Vec<_> = upload["files"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|file| {
            let name = file["path"]
                .as_str()
                .and_then(|path| std::path::Path::new(path).file_name())
                .and_then(std::ffi::OsStr::to_str);
            serde_json::json!({"file_name": name, "bytes": file["bytes"]})
        })
        .collect();
    serde_json::json!({"frame_origin": upload["form_origin"], "files": files})
}
