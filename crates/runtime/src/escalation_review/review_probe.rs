//! Runs one Auto review request through the real gate with a recording reviewer model.
use std::sync::Arc;

use tools::tools::shell_escalation::{EscalationDecision, ShellEscalationGate};

use super::support::{ScriptedModel, text_response};
use super::{QuickModelReviewer, SandboxEscalationGate};
use crate::{AgentRuntime, RunId};

const APPROVAL: &str =
    r#"{"approve":true,"reason":"requested","risk_level":"low","scope_match":"full"}"#;

pub(crate) struct ReviewProbe {
    pub(crate) decision: EscalationDecision,
    /// The reviewer model's requests: empty when review was refused before the model.
    pub(crate) requests: Vec<Vec<providers::Message>>,
}

impl ReviewProbe {
    /// An Auto gate without fallback, on `runtime`, reviews one shell request of `run`.
    pub(crate) async fn auto(runtime: &AgentRuntime, run: RunId) -> Self {
        let reviewer = Arc::new(ScriptedModel::new([Ok(text_response(
            APPROVAL,
            providers::FinishReason::Stop,
        ))]));
        let gate = SandboxEscalationGate::new(
            crate::sandbox_settings::ReviewSettings::fixed(config::EscalationApproval::Auto, false),
            Some(Arc::new(QuickModelReviewer::new(reviewer.clone()))),
            runtime.shared.bus.clone(),
        )
        .with_runtime(Arc::downgrade(&runtime.shared));
        let ctx = tools::ToolExecutionContext {
            run_id: run.to_string(),
            thread_id: None,
            call_id: Some("call-review".into()),
            ..Default::default()
        };
        let decision = gate.decide(&ctx, "pwd", "inspect the notes").await;
        Self {
            decision,
            requests: reviewer.observed().await,
        }
    }

    pub(crate) fn approved(&self) -> bool {
        matches!(self.decision, EscalationDecision::Approve)
    }

    /// The refusal reason, or an empty string for any other decision.
    pub(crate) fn denial(&self) -> String {
        match &self.decision {
            EscalationDecision::Deny { reason } => reason.clone(),
            _ => String::new(),
        }
    }

    pub(crate) fn outcome(&self) -> String {
        if self.approved() {
            "approved".into()
        } else {
            format!("denied: {}", self.denial())
        }
    }

    /// The JSON the reviewer model was given.
    pub(crate) fn payload(&self) -> serde_json::Value {
        let [providers::ContentBlock::Text { text }] = self.requests[0][1].content.as_slice()
        else {
            panic!("expected one JSON payload");
        };
        serde_json::from_str(text).expect("review payload is JSON")
    }
}
