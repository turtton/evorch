use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use config::EscalationApproval;

use crate::{AgentRuntime, ExecutionPolicy, Role};

/// A per-call review route, not a grant to override independent policies.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewRoute {
    Deny,
    Unreviewed,
    User,
    Reviewer,
}

impl ReviewRoute {
    pub(crate) fn from_mode(mode: Option<EscalationApproval>) -> Self {
        match mode {
            None | Some(EscalationApproval::Off) => Self::Deny,
            Some(EscalationApproval::Yolo) => Self::Unreviewed,
            Some(EscalationApproval::User) => Self::User,
            Some(EscalationApproval::Auto) => Self::Reviewer,
        }
    }
}

/// One coherent read of the global sandbox review settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EscalationSnapshot {
    pub mode: EscalationApproval,
    pub fallback: bool,
    revision: u64,
}

impl EscalationSnapshot {
    pub(crate) fn read(
        settings: &Mutex<(EscalationApproval, bool)>,
        revision: Option<&AtomicU64>,
    ) -> Option<Self> {
        let settings = settings.lock().ok()?;
        Some(Self {
            mode: settings.0,
            fallback: settings.1,
            revision: revision.map_or(0, |revision| revision.load(Ordering::Relaxed)),
        })
    }
}

pub(crate) enum ShellCpuBinding {
    RunProject(Arc<sandbox::ShellCpuBudget>),
    FixedProject(sandbox::ShellCpuPlacement),
}

impl AgentRuntime {
    /// Product-only budget; replacing live sandbox settings cannot replace it.
    #[must_use]
    pub fn with_shell_cpu_budget(self, budget: Arc<sandbox::ShellCpuBudget>) -> Self {
        let _ = self
            .shared
            .shell_cpu_budget
            .set(ShellCpuBinding::RunProject(budget));
        self
    }

    /// Eval replays run inside temporary clones. Their shell quota follows
    /// the source project, so replay iterations cannot each get a new budget.
    #[must_use]
    pub fn with_replay_shell_cpu(self, placement: sandbox::ShellCpuPlacement) -> Self {
        let _ = self
            .shared
            .shell_cpu_budget
            .set(ShellCpuBinding::FixedProject(placement));
        self
    }

    pub(crate) fn shell_cpu_placement(
        &self,
        project: Option<&Path>,
    ) -> Option<sandbox::ShellCpuPlacement> {
        self.shared
            .shell_cpu_budget
            .get()
            .map(|binding| match binding {
                ShellCpuBinding::RunProject(budget) => budget.for_project(project),
                ShellCpuBinding::FixedProject(placement) => placement.clone(),
            })
    }

    pub fn set_sandbox_escalation(
        &self,
        approval: config::EscalationApproval,
        escalate_to_user_on_deny: bool,
    ) {
        let mut settings = self
            .shared
            .sandbox_escalation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = (approval, escalate_to_user_on_deny);
        if *settings != next {
            *settings = next;
            self.shared
                .sandbox_escalation_revision
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Add `env` to every shell command of this runtime's runs, including the
    /// executors runs build for their own sandbox. Sandbox-forced variables
    /// (`HOME`, `TMPDIR`, `CARGO_HOME`, `RUSTUP_HOME` under bwrap) still win.
    /// The first value set wins.
    #[must_use]
    pub fn with_shell_environment(self, env: Vec<(String, String)>) -> Self {
        if self.shared.shell_environment.set(env).is_ok() {
            self.configure_shell_environment(
                &self
                    .shared
                    .executor
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
        }
        self
    }

    pub(crate) fn configure_shell_environment(&self, executor: &tools::ToolExecutor) {
        if let Some(env) = self.shared.shell_environment.get() {
            executor.set_shell_environment(env.clone());
        }
    }

    /// Escalated shells keep the run's `TMPDIR` when it has a thread scratch.
    pub(crate) fn configure_shell_escalation(
        &self,
        executor: &tools::ToolExecutor,
        scratch: Option<&std::path::Path>,
    ) {
        executor.set_shell_escalation(
            self.shell_escalation_gate(),
            scratch.map_or_else(sandbox::composition::unsandboxed, |dir| {
                sandbox::composition::unsandboxed_with_tmpdir(dir.to_path_buf())
            }),
        );
    }

    pub fn shell_escalation_gate(
        &self,
    ) -> std::sync::Arc<crate::escalation_review::SandboxEscalationGate> {
        std::sync::Arc::new(
            crate::escalation_review::SandboxEscalationGate::new(
                self.shared.sandbox_escalation.clone(),
                Some(std::sync::Arc::new(
                    crate::escalation_review::QuickModelReviewer::new(self.shared.model.clone()),
                )),
                self.shared.bus.clone(),
            )
            .with_runtime(std::sync::Arc::downgrade(&self.shared)),
        )
    }

    /// Internal to the thread-replay runner. Only fetch may take the automatic
    /// review route when the runtime otherwise runs with escalation off.
    #[doc(hidden)]
    #[must_use]
    pub fn with_thread_replay_web_fetch_review(self) -> Self {
        let _ = self.shared.thread_replay_web_fetch_review.set(());
        self
    }

    pub(crate) fn escalation_snapshot(&self) -> Option<EscalationSnapshot> {
        EscalationSnapshot::read(
            &self.shared.sandbox_escalation,
            Some(&self.shared.sandbox_escalation_revision),
        )
    }

    /// New runs see the configured Web tools; calls from existing runs are gated too.
    pub fn set_web_tools_enabled(&self, enabled: bool) {
        self.shared
            .web_tools_enabled
            .store(enabled, Ordering::Release);
    }

    pub fn web_tools_enabled(&self) -> bool {
        self.shared.web_tools_enabled.load(Ordering::Acquire)
    }

    /// Sets the `run_js` switch, scopes and limits (ADR 0039). Only new calls see the
    /// change; it never alters a request that has already been sent.
    pub fn set_run_js_settings(&self, settings: config::RunJsConfig) {
        *self
            .shared
            .run_js
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = settings;
    }

    /// The current `run_js` switch and limits.
    pub fn run_js_settings(&self) -> config::RunJsConfig {
        self.shared
            .run_js
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Whether `run_js` is switched on and scoped to a run of `role` with
    /// `category`. The role's capability is checked separately.
    pub fn run_js_offered_to(&self, role: Role, category: Option<&str>) -> bool {
        self.shared
            .run_js
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .offered_to(role.config_key(), category)
    }

    /// Whether the `run_js` switch is on, whatever the scopes.
    pub fn run_js_enabled(&self) -> bool {
        self.shared
            .run_js
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enabled
    }

    pub fn execution_policy(&self, role: Role) -> ExecutionPolicy {
        let (approval, fallback) = self
            .shared
            .sandbox_escalation
            .lock()
            .map_or((config::EscalationApproval::Off, false), |settings| {
                *settings
            });
        ExecutionPolicy::for_role(role)
            .with_escalation_approval(approval)
            .with_escalate_to_user_on_deny(fallback)
    }

    /// Enables role-specific production sandboxes for shared-workspace runs.
    pub fn with_sandbox_root(self, root: PathBuf) -> Self {
        *self
            .shared
            .sandbox_root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(root);
        self
    }
}
