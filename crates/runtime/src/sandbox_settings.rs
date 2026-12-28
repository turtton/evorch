use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::Ordering},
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

/// A (mode, "ask me when automatic review denies a call") pair.
pub(crate) type ReviewPair = (EscalationApproval, bool);

/// One coherent read of the review settings that apply to one target: a thread, or
/// the runtime as a whole for a run that never had a thread. `revision` counts the
/// changes of that target's effective pair, so a change that is undone later (User →
/// Off → User) still differs from what a pending decision started with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EscalationSnapshot {
    pub mode: EscalationApproval,
    pub fallback: bool,
    /// `None` is the thread-less target; `Some` indexes [`ReviewState::slots`].
    target: Option<usize>,
    revision: u64,
}

struct ReviewSlot {
    thread: String,
    generation: u64,
}

struct ReviewState {
    global: ReviewPair,
    /// Advances when `global` changes; the revision of the thread-less target.
    global_generation: u64,
    /// Saved per-thread overrides. A thread without an entry follows `global`.
    overrides: HashMap<String, ReviewPair>,
    /// Threads a decision was ever taken for, with their effective-pair generation.
    /// Only these can have a pending decision, so only these need a generation.
    slots: Vec<ReviewSlot>,
    slot_of: HashMap<String, usize>,
    /// The user's guidance for the `auto` reviewer that is in effect, if any.
    review_prompt: Option<Arc<str>>,
}

impl ReviewState {
    fn effective(&self, thread: Option<&str>) -> ReviewPair {
        thread
            .and_then(|thread| self.overrides.get(thread))
            .copied()
            .unwrap_or(self.global)
    }

    fn slot(&mut self, thread: &str) -> usize {
        if let Some(index) = self.slot_of.get(thread) {
            return *index;
        }
        let index = self.slots.len();
        self.slots.push(ReviewSlot {
            thread: thread.to_owned(),
            generation: 0,
        });
        self.slot_of.insert(thread.to_owned(), index);
        index
    }

    fn snapshot_of(&mut self, thread: Option<&str>) -> EscalationSnapshot {
        let (mode, fallback) = self.effective(thread);
        let (target, revision) = match thread {
            Some(thread) => {
                let index = self.slot(thread);
                (Some(index), self.slots[index].generation)
            }
            None => (None, self.global_generation),
        };
        EscalationSnapshot {
            mode,
            fallback,
            target,
            revision,
        }
    }
}

/// The global sandbox review settings and the per-thread overrides on top of them,
/// behind one mutex so a decision reads a thread's effective pair and its generation
/// together. The sidebar's edit revision is a different thing and never reaches here.
pub(crate) struct ReviewSettings {
    state: Mutex<ReviewState>,
}

impl ReviewSettings {
    pub(crate) fn new(approval: EscalationApproval, fallback: bool) -> Self {
        Self {
            state: Mutex::new(ReviewState {
                global: (approval, fallback),
                global_generation: 0,
                overrides: HashMap::new(),
                slots: Vec::new(),
                slot_of: HashMap::new(),
                review_prompt: None,
            }),
        }
    }

    /// Settings with no thread overrides, for a gate that is not built from a runtime.
    #[cfg(test)]
    pub(crate) fn fixed(approval: EscalationApproval, fallback: bool) -> Arc<Self> {
        Arc::new(Self::new(approval, fallback))
    }

    /// Poisons the lock, as a panic in another thread would.
    #[cfg(test)]
    pub(crate) fn poison(self: &Arc<Self>) {
        let settings = Arc::clone(self);
        let _ = std::thread::spawn(move || {
            let _guard = settings.state.lock();
            panic!("poisoning the review settings");
        })
        .join();
    }

    /// `None` when the lock is poisoned: callers refuse rather than guess.
    fn state(&self) -> Option<std::sync::MutexGuard<'_, ReviewState>> {
        self.state.lock().ok()
    }

    /// The effective settings and generation of `thread` now.
    pub(crate) fn snapshot(&self, thread: Option<&str>) -> Option<EscalationSnapshot> {
        Some(self.state()?.snapshot_of(thread))
    }

    /// The same target as `expected`, read again.
    pub(crate) fn reread(&self, expected: EscalationSnapshot) -> Option<EscalationSnapshot> {
        let state = self.state()?;
        let (mode, fallback, revision) = match expected.target {
            Some(index) => {
                let slot = state.slots.get(index)?;
                let (mode, fallback) = state.effective(Some(&slot.thread));
                (mode, fallback, slot.generation)
            }
            None => {
                let (mode, fallback) = state.global;
                (mode, fallback, state.global_generation)
            }
        };
        Some(EscalationSnapshot {
            mode,
            fallback,
            target: expected.target,
            revision,
        })
    }

    pub(crate) fn effective(&self, thread: Option<&str>) -> Option<ReviewPair> {
        Some(self.state()?.effective(thread))
    }

    /// Replaces the global pair. Only threads that follow it see a change, and only
    /// when the pair differs.
    pub(crate) fn set_global(&self, next: ReviewPair) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.global == next {
            return;
        }
        state.global = next;
        state.global_generation += 1;
        let ReviewState {
            overrides, slots, ..
        } = &mut *state;
        for slot in slots.iter_mut() {
            if !overrides.contains_key(&slot.thread) {
                slot.generation += 1;
            }
        }
    }

    /// The guidance in effect. The outer `None` means the lock is poisoned: callers refuse
    /// rather than review without knowing it.
    pub(crate) fn review_prompt(&self) -> Option<Option<Arc<str>>> {
        Some(self.state()?.review_prompt.clone())
    }

    /// Puts `next` in effect. A different value advances the global generation and that of every
    /// slot, pinned or not, so a decision taken under the old guidance is refused at its
    /// recheck; an identical value changes nothing. Returns whether it changed.
    pub(crate) fn set_review_prompt(&self, next: Option<Arc<str>>) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.review_prompt == next {
            return false;
        }
        state.review_prompt = next;
        state.global_generation += 1;
        for slot in &mut state.slots {
            slot.generation += 1;
        }
        true
    }

    /// Sets (`Some`) or clears (`None`) the override of `thread`. The thread's
    /// generation advances only when its effective pair changes, so a same-value
    /// pin or reset never voids a pending approval.
    pub(crate) fn set_thread(&self, thread: &str, value: Option<ReviewPair>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = state.effective(Some(thread));
        match value {
            Some(value) => {
                state.overrides.insert(thread.to_owned(), value);
            }
            None => {
                state.overrides.remove(thread);
            }
        }
        if state.effective(Some(thread)) != before
            && let Some(index) = state.slot_of.get(thread).copied()
        {
            state.slots[index].generation += 1;
        }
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
        self.shared
            .sandbox_escalation
            .set_global((approval, escalate_to_user_on_deny));
    }

    /// Puts the required checks of `sandbox.merge_required_checks` in effect for the merge
    /// reviews of runs that observe `gh pr checks` from now on. Called at core start and after
    /// each successful shared configuration reload; it changes no request already sent.
    pub fn apply_merge_required_checks(&self, config: &config::Config) {
        self.shared
            .run_verifications
            .set_required_checks(&config.sandbox.merge_required_checks);
    }

    /// Pins (`Some`) or releases (`None`) the review settings of one thread. Runs of that
    /// thread, delegated children included, use the pinned pair; every other thread
    /// keeps following the global one. Only an effective change voids a pending approval.
    pub fn set_thread_sandbox_review(
        &self,
        thread: &str,
        value: Option<(config::EscalationApproval, bool)>,
    ) {
        self.shared.sandbox_escalation.set_thread(thread, value);
    }

    /// The pair `thread` is judged by now: its pin, else the global one. `None`
    /// means the global pair, for runs that never belonged to a thread.
    pub fn effective_sandbox_review(
        &self,
        thread: Option<&str>,
    ) -> Option<(config::EscalationApproval, bool)> {
        self.shared.sandbox_escalation.effective(thread)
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
        let settings = self.shared.sandbox_escalation.clone();
        std::sync::Arc::new(
            crate::escalation_review::SandboxEscalationGate::new(
                settings.clone(),
                Some(std::sync::Arc::new(
                    crate::escalation_review::QuickModelReviewer::new(self.shared.model.clone())
                        .with_review_settings(settings),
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

    pub(crate) fn escalation_snapshot_current(&self, expected: EscalationSnapshot) -> bool {
        self.shared.sandbox_escalation.reread(expected) == Some(expected)
    }

    /// Runs that have sent no request see the configured Web tools (see `web_tools_in_catalog`);
    /// calls from existing runs are gated too.
    pub fn set_web_tools_enabled(&self, enabled: bool) {
        self.shared
            .web_tools_enabled
            .store(enabled, Ordering::Release);
    }

    pub fn web_tools_enabled(&self) -> bool {
        self.shared.web_tools_enabled.load(Ordering::Acquire)
    }

    /// Whether a run's tool list may carry `web_search` and `web_fetch` (role and registration
    /// are checked separately). Once the run has sent a request, that request decides (the
    /// switch changed later neither adds nor removes them, in this process or after a restart);
    /// before, the current switch does.
    pub(crate) fn web_tools_in_catalog(
        &self,
        sent: Option<&crate::quiesce::ProviderInput>,
    ) -> bool {
        match sent {
            Some(input) => input
                .request
                .tools
                .iter()
                .any(|tool| matches!(tool.name.as_str(), "web_search" | "web_fetch")),
            None => self.web_tools_enabled(),
        }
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

    /// Replaces only the `run_js` switch and scopes, in one step; the limits stay as the core
    /// started with them. Only new runs see the change (see `run_js_in_catalog`).
    pub fn set_run_js_switch(&self, enabled: bool, scopes: Vec<String>) {
        let mut settings = self
            .shared
            .run_js
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        settings.enabled = enabled;
        settings.scopes = scopes;
    }

    /// Whether `run_js` is switched on and scoped to a run of `role` with `category`, on a
    /// platform that runs it. The role's capability is checked separately.
    pub fn run_js_offered_to(&self, role: Role, category: Option<&str>) -> bool {
        let settings = self
            .shared
            .run_js
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        run_js_offered(config::RUN_JS_PLATFORM_SUPPORTED, &settings, role, category)
    }

    /// Whether a run's tool list carries `run_js`. Once the run has sent a request, that
    /// request decides (a setting changed later neither adds nor removes the tool, in this
    /// process or after a restart; ADR 0039); before, the current switch and scopes do.
    pub(crate) fn run_js_in_catalog(
        &self,
        sent: Option<&crate::quiesce::ProviderInput>,
        role: Role,
        category: Option<&str>,
    ) -> bool {
        match sent {
            Some(input) => run_js_kept(config::RUN_JS_PLATFORM_SUPPORTED, input),
            None => self.run_js_offered_to(role, category),
        }
    }

    /// The raw `run_js` switch, whatever the scopes and the platform. Whether a run is
    /// offered the tool is `run_js_in_catalog` and `run_js_offered_to`.
    pub fn run_js_enabled(&self) -> bool {
        self.shared
            .run_js
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enabled
    }

    /// The policy under the global review settings.
    pub fn execution_policy(&self, role: Role) -> ExecutionPolicy {
        self.execution_policy_for_thread(role, None)
    }

    /// The policy of a run bound to `thread`, under that thread's effective review
    /// settings. An unreadable setting is `Off`, which refuses.
    pub fn execution_policy_for_thread(&self, role: Role, thread: Option<&str>) -> ExecutionPolicy {
        let (approval, fallback) = self
            .shared
            .sandbox_escalation
            .effective(thread)
            .unwrap_or((config::EscalationApproval::Off, false));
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

/// `run_js` is offered to a run when the platform runs it and the switch and scopes name the
/// run. A pure function of its inputs, so a platform that never runs it is testable anywhere.
pub(crate) fn run_js_offered(
    platform_supported: bool,
    settings: &config::RunJsConfig,
    role: Role,
    category: Option<&str>,
) -> bool {
    platform_supported && settings.offered_to(role.config_key(), category)
}

/// Whether a request already sent carried `run_js`, on a platform that runs it.
pub(crate) fn run_js_kept(platform_supported: bool, sent: &crate::quiesce::ProviderInput) -> bool {
    platform_supported
        && sent
            .request
            .tools
            .iter()
            .any(|tool| tool.name == tools::tools::run_js::NAME)
}

#[cfg(test)]
mod run_js_platform_tests {
    use super::*;

    fn settings(enabled: bool, scopes: &[&str]) -> config::RunJsConfig {
        config::RunJsConfig {
            enabled,
            scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn an_unsupported_platform_never_offers_run_js_whatever_the_settings_say() {
        let on = settings(true, &["worker", "reviewer", "explorer", "planner"]);
        for role in Role::ALL {
            for category in [None, Some("wide"), Some("plan-review")] {
                assert!(!run_js_offered(false, &on, role, category));
                assert_eq!(
                    run_js_offered(true, &on, role, category),
                    on.offered_to(role.config_key(), category)
                );
            }
        }
    }

    #[test]
    fn a_supported_platform_follows_the_switch_and_the_scopes() {
        let scoped = settings(true, &["worker:wide"]);
        assert!(run_js_offered(true, &scoped, Role::Worker, Some("wide")));
        assert!(!run_js_offered(
            true,
            &scoped,
            Role::Worker,
            Some("focused")
        ));
        assert!(!run_js_offered(
            true,
            &settings(false, &["worker"]),
            Role::Worker,
            Some("wide")
        ));
    }

    fn sent_with(names: &[&str]) -> crate::quiesce::ProviderInput {
        let tools = names
            .iter()
            .map(|name| providers::ToolSpec {
                name: (*name).to_owned(),
                description: String::new(),
                description_overridden: false,
                codex_nullable_closed_v1: false,
                input_schema: serde_json::json!({"type": "object"}),
            })
            .collect();
        crate::quiesce::ProviderInput {
            profile: "test".into(),
            protocol: model::ApiProtocol::OpenAiCompletions,
            edit_tool: config::EditToolConfig::Edit,
            affinity_key: "run".into(),
            replay: None,
            request: providers::ChatRequest {
                sdk_boundary: None,
                model: "test".into(),
                messages: Vec::new(),
                tools,
                tool_choice: None,
                temperature: None,
                max_tokens: None,
                reasoning_effort: None,
                service_tier: None,
                output_schema: None,
                observation: None,
                responses_replay: None,
                access_program: None,
            },
        }
    }

    #[test]
    fn a_sent_request_decides_whether_the_catalog_keeps_run_js() {
        let with = sent_with(&["shell", "run_js"]);
        let without = sent_with(&["shell"]);
        assert!(run_js_kept(true, &with));
        assert!(!run_js_kept(true, &without));
        assert!(!run_js_kept(false, &with));
    }
}
