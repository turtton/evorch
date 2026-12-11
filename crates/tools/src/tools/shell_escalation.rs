//! 呼び出し単位の隔離解除を審査する境界。

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use sandbox::Sandbox;

use crate::ToolExecutionContext;

/// Shell command access requested for one reviewed invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellAccess {
    Host,
    Network,
}

#[derive(Debug, Clone, Copy)]
pub enum ShellOperation {
    Start,
    StdinOrClose,
}

/// The same resolved paths/access used by the shell invocation. No environment data.
#[derive(Debug, Clone, Copy)]
pub struct ShellExecutionContext<'a> {
    pub cwd: Option<&'a Path>,
    pub workspace_root: Option<&'a Path>,
    pub access: ShellAccess,
    pub operation: ShellOperation,
}

macro_rules! denial_guidance {
    () => {
        "Respect the stated refusal. Do not obtain a denied effect through any workaround or indirect execution, including by rewording the request, switching tools, or delegating it. Use a safer in-scope alternative that avoids that effect. Once the stated reason no longer applies, you may submit a fresh call for review. If the only stated reason is that automatic review failed or timed out, or that context or settings changed during review or before dispatch, resubmit the same call at most once; if it is refused again for the same reason, do not repeat it: consult or report the blocker. The gate checks user evidence; a new call does not override a user's refusal, disabled access, or a safety restriction. If blocked, consult via ask_user (a root run asks the user; a subagent asks its parent), handoff_to_lane when available, or report the blocker in your result."
    };
}

/// Appended only to agent-facing results, never audit or diagnostic reasons.
/// A resubmission is a new review, not an approval or an automatic retry.
pub const DENIAL_GUIDANCE: &str = denial_guidance!();

/// Suspension reviews nothing until new user input arrives; sandbox work continues.
pub const SUSPENSION_GUIDANCE: &str =
    concat!(denial_guidance!(), " Work inside the sandbox can continue.");

/// 明示的な隔離解除の審査結果。拒否理由にはエージェント向けガイダンスを含めない。
pub enum EscalationDecision {
    Approve,
    Deny {
        reason: String,
    },
    /// Automatic review is suspended for the current user-input generation.
    Suspended {
        reason: String,
    },
    Shutdown(sandbox::approval::ApprovalShutdown),
}

impl EscalationDecision {
    /// Keep agent-only instructions separate from the auditable reason.
    pub fn denial(&self) -> Option<(&str, &'static str)> {
        match self {
            Self::Approve | Self::Shutdown(_) => None,
            Self::Deny { reason } => Some((reason, DENIAL_GUIDANCE)),
            Self::Suspended { reason } => Some((reason, SUSPENSION_GUIDANCE)),
        }
    }
}

/// One direct file-tool call that needs paths outside the sandbox boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAccessRequest {
    pub tool: String,
    /// Canonicalized where the path exists, so links cannot hide the target.
    pub paths: Vec<PathBuf>,
    pub write: bool,
    pub justification: String,
    /// Bounded content (write) or replacement (edit) shown to the reviewer.
    pub change: Option<String>,
    /// The line window a `read` call will apply, resolved by the same code
    /// the tool runs; `None` for every other tool.
    pub read_range: Option<crate::tools::read::ReadRange>,
    /// What a search tool looks for besides its path, bounded: `grep`'s
    /// `pattern`, or `code_symbols`' `name` (null when the call outlines a
    /// file); `None` for every other tool.
    pub search: Option<serde_json::Value>,
}

/// 内部エラーも `Deny` に変換する fail-closed な審査インターフェース。
///
/// Shared by shell sandbox escalation and file-tool boundary escalation, so
/// both follow the same `sandbox.escalation_approval` settings.
#[async_trait::async_trait]
pub trait ShellEscalationGate: Send + Sync {
    /// Gates without a file-access review deny every request.
    async fn decide_file_access(
        &self,
        _ctx: &ToolExecutionContext,
        _request: &FileAccessRequest,
    ) -> EscalationDecision {
        EscalationDecision::Deny {
            reason: "file access escalation is unavailable".into(),
        }
    }

    async fn decide(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
    ) -> EscalationDecision;

    /// Supplies the resolved working directory when the reviewer can use it.
    async fn decide_with_cwd(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
        _cwd: Option<&Path>,
    ) -> EscalationDecision {
        self.decide(ctx, command, justification).await
    }

    async fn decide_execution(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
        execution: ShellExecutionContext<'_>,
    ) -> EscalationDecision {
        self.decide_scoped_with_cwd(ctx, command, justification, execution.cwd, execution.access)
            .await
    }

    async fn decide_scoped_with_cwd(
        &self,
        ctx: &ToolExecutionContext,
        command: &str,
        justification: &str,
        cwd: Option<&Path>,
        _access: ShellAccess,
    ) -> EscalationDecision {
        self.decide_with_cwd(ctx, command, justification, cwd).await
    }
}

#[derive(Clone)]
pub(crate) struct ShellEscalation {
    pub gate: Arc<dyn ShellEscalationGate>,
    pub unsandboxed: Arc<dyn Sandbox>,
}
