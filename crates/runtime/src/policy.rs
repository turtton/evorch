//! ロールの capability boundary を実行ポリシーへ適用する (ADR 0002)。

use agents::{CapabilityDecision, Role, RoleCapabilities};
use config::agent_categories::CategoryId;
use providers::ToolSpec;

use crate::error::RuntimeError;

pub use crate::meta::META_OPS;
use crate::meta::MetaOp;

/// 名前がメタ操作かどうかを判定する。
pub fn is_meta_op(name: &str) -> bool {
    MetaOp::from_name(name).is_some()
}

/// Whether a run may be started with `role` under `parent` (ADR 0044 §2).
///
/// Orchestrator is root-only: schema, parser and every spawn path share this one
/// rule. A root start (`parent == None`) is unaffected.
///
/// # Errors
/// [`RuntimeError::OrchestratorChildDenied`] for an Orchestrator with a parent.
pub(crate) fn authorize_child_role(
    parent: Option<crate::RunId>,
    role: Role,
) -> Result<(), RuntimeError> {
    match parent {
        Some(parent) if role == Role::Orchestrator => Err(RuntimeError::OrchestratorChildDenied {
            parent: parent.to_string(),
        }),
        _ => Ok(()),
    }
}

/// ロールの capability boundary を実行時に強制するポリシー。
///
/// ADR 0002 の行列 ([`Role::capabilities`]) を消費し、ツール実行の可否判定と
/// モデルに見せるツール定義のフィルタリングを行う。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionPolicy {
    /// 強制対象のケイパビリティ集合。
    pub capabilities: RoleCapabilities,
    /// 判定結果に載せるロール名。
    pub role_name: String,
    pub escalation_approval: config::EscalationApproval,
    pub escalate_to_user_on_deny: bool,
    /// Set by [`ExecutionPolicy::for_run_config`] for a Planner with a dedicated scratch:
    /// the run writes nowhere else, so the allowed directories are read-only for it.
    pub scratch_confined: bool,
}

/// The runs that manage scheduled reminders: a root General Orchestrator (lane or not) or a
/// root conversation Worker that is not a lane's. `is_root` must come from the runtime's task
/// parent. Every other role and any child or special-purpose run is outside.
pub(crate) fn reminder_root_shape(role: &str, config: &crate::RunConfig, is_root: bool) -> bool {
    is_root
        && config.purpose == crate::RunPurpose::General
        && (role == Role::Orchestrator.name()
            || (role == Role::Worker.name()
                && config.conversation
                && config.category.as_deref() == Some(CategoryId::Conversation.as_str())
                && config.lane_scope.is_none()))
}

/// The reminder tools a build that offers them to a root conversation Worker adds to that
/// role's effective catalog; an older build sent a Worker without them. A restart accepts
/// exactly these as an addition a role grant explains, and no other. The Orchestrator has had
/// them since they existed, so it names none.
pub(crate) fn reminder_grants(role: Role) -> std::collections::BTreeSet<String> {
    if role == Role::Worker {
        [
            crate::scheduled_reminders::SCHEDULE,
            crate::scheduled_reminders::LIST,
            crate::scheduled_reminders::CANCEL,
        ]
        .map(str::to_owned)
        .into()
    } else {
        Default::default()
    }
}

impl ExecutionPolicy {
    pub(crate) fn with_plan_thread_binding(mut self, bound: bool) -> Self {
        if !bound {
            self.capabilities.allowed_tools.remove("plan_read");
            self.capabilities.allowed_tools.remove("plan_update");
        }
        self
    }

    /// A category or name alone never grants the tools of an internal stage.
    /// `is_root` must come from the runtime's task parent, not model-supplied data.
    pub fn for_run_config(mut self, config: &crate::RunConfig, is_root: bool) -> Self {
        use crate::RunPurpose;
        let tools: &[&str] = match config.purpose {
            RunPurpose::Setup { .. }
                if is_root
                    && self.role_name == Role::Worker.name()
                    && crate::setup::valid_config(config, Role::Worker, None) =>
            {
                self.escalate_to_user_on_deny = false;
                &[crate::setup::PROPOSE]
            }
            RunPurpose::DiscordIntake { .. }
                if is_root
                    && self.role_name == Role::Orchestrator.name()
                    && crate::discord_intake::valid_config(config, Role::Orchestrator, None) =>
            {
                self.escalate_to_user_on_deny = false;
                &crate::discord_intake::INTAKE_TOOLS
            }
            RunPurpose::GithubIntake { .. }
                if is_root
                    && self.role_name == Role::Orchestrator.name()
                    && crate::github_intake::valid_config(config, Role::Orchestrator, None) =>
            {
                self.escalate_to_user_on_deny = false;
                &crate::github_intake::GITHUB_INTAKE_TOOLS
            }
            RunPurpose::General => {
                if is_root
                    && config.lane_scope.is_none()
                    && self.role_name == Role::Orchestrator.name()
                {
                    self.capabilities.allowed_tools.extend(
                        [
                            "lane_verify",
                            "lane_close",
                            "lane_set_policy",
                            "lane_detach",
                        ]
                        .map(str::to_owned),
                    );
                    // Instructions to a lane: a fixed part of the lead's schema, so the
                    // lane state can never add or remove them mid-run.
                    self.capabilities
                        .allowed_tools
                        .extend(["lane_send", "lane_revise_brief"].map(str::to_owned));
                }
                if is_root && self.role_name == Role::Orchestrator.name() {
                    let lane_tools: &[&str] = if config.lane_scope.is_some() {
                        // Run-local tool schemas are built once, never hot-swapped.
                        self.capabilities
                            .allowed_tools
                            .insert("lane_forward_question".into());
                        &["lane_report"]
                    } else {
                        &["lane_open", "lane_list", "lane_questions", "lane_answer"]
                    };
                    self.capabilities
                        .allowed_tools
                        .extend(lane_tools.iter().map(|s| (*s).to_owned()));
                }
                if is_root {
                    self.capabilities.allowed_tools.extend(
                        ["create_goal", "get_goal", "submit_goal_check"].map(str::to_owned),
                    );
                }
                // A fixed part of the schema of the roots named by `reminder_root_shape`. No
                // child sees them, and no run state adds or removes them.
                if reminder_root_shape(&self.role_name, config, is_root) {
                    self.capabilities.allowed_tools.extend(
                        [
                            crate::scheduled_reminders::SCHEDULE,
                            crate::scheduled_reminders::LIST,
                            crate::scheduled_reminders::CANCEL,
                        ]
                        .map(str::to_owned),
                    );
                }
                if config.conversation
                    && is_root
                    && matches!(self.role_name.as_str(), "Worker" | "Orchestrator")
                {
                    self.capabilities.allowed_tools.extend(
                        [
                            "plan_read",
                            "plan_update",
                            "present",
                            crate::artifacts::INSPECT_ARTIFACT,
                        ]
                        .map(str::to_owned),
                    );
                }
                if Role::from_name(&self.role_name)
                    .is_ok_and(|role| crate::artifacts::may_render(role, config, is_root))
                {
                    self.capabilities.allowed_tools.extend(
                        ["render_artifact", crate::artifacts::INSPECT_ARTIFACT].map(str::to_owned),
                    );
                }
                if config.conversation
                    && config.category.as_deref() == Some(CategoryId::Conversation.as_str())
                    && is_root
                    && self.role_name == Role::Worker.name()
                {
                    self.capabilities.allowed_tools.extend(
                        ["web_search", "web_fetch"]
                            .into_iter()
                            .chain(agents::BROWSER_TOOLS)
                            .map(str::to_owned),
                    );
                }
                if config.planner_scratch && self.role_name == Role::Planner.name() {
                    // Decided by the host when the run was created and restored from its
                    // saved value, so a catalog never gains tools on resume.
                    self.capabilities
                        .allowed_tools
                        .extend(["shell", "write", "edit"].map(str::to_owned));
                    self.scratch_confined = true;
                }
                return self;
            }
            RunPurpose::ThreadGoalReview { .. } if self.role_name == Role::Reviewer.name() => &[
                "read",
                "grep",
                "code_symbols",
                "git_diff",
                "web_search",
                "web_fetch",
                "submit_goal_review",
            ],
            RunPurpose::LaneVerification { .. } if self.role_name == Role::Reviewer.name() => &[
                "read",
                "grep",
                "code_symbols",
                "git_diff",
                "web_search",
                "web_fetch",
                "submit_lane_verification",
            ],
            RunPurpose::LessonExtract { .. }
                if config.learning_internal && self.role_name == Role::Worker.name() =>
            {
                &[
                    "inspect_learning_source",
                    "inspect_lesson_snapshot",
                    "inspect_file_snapshot",
                    "stack_lesson_candidate",
                ]
            }
            RunPurpose::LessonReview { .. }
                if config.learning_internal && self.role_name == Role::Reviewer.name() =>
            {
                &[
                    "inspect_learning_source",
                    "inspect_lesson_snapshot",
                    "inspect_file_snapshot",
                    "list_lesson_candidates",
                    "submit_lesson_review",
                ]
            }
            _ => &[],
        };
        self.capabilities = RoleCapabilities::new(tools.iter().copied(), false);
        self
    }

    pub fn with_image_generation(mut self, enabled: bool) -> Self {
        self.capabilities.allowed_tools.remove("generate_image");
        if enabled && self.capabilities.allowed_tools.contains("render_artifact") {
            self.capabilities
                .allowed_tools
                .insert("generate_image".into());
        }
        self
    }

    /// ロールからポリシーを構築する。
    pub fn for_role(role: Role) -> Self {
        Self {
            capabilities: role.capabilities(),
            role_name: role.name().to_owned(),
            escalation_approval: config::EscalationApproval::Auto,
            escalate_to_user_on_deny: false,
            scratch_confined: false,
        }
    }

    pub const fn with_escalation_approval(mut self, approval: config::EscalationApproval) -> Self {
        self.escalation_approval = approval;
        self
    }

    pub const fn with_escalate_to_user_on_deny(mut self, enabled: bool) -> Self {
        self.escalate_to_user_on_deny = enabled;
        self
    }

    /// ツール使用を認可する。
    ///
    /// # Errors
    /// capability boundary の外のツールは [`RuntimeError::CapabilityDenied`] を返す。
    pub fn authorize(&self, tool: &str) -> Result<(), RuntimeError> {
        match self.capabilities.check_tool(&self.role_name, tool) {
            CapabilityDecision::Allowed => Ok(()),
            CapabilityDecision::Denied {
                role_name,
                tool,
                reason,
            } => Err(RuntimeError::CapabilityDenied {
                role: role_name,
                tool,
                reason,
            }),
        }
    }

    /// モデルに見せるツール定義を境界内のものだけにフィルタする。
    ///
    /// モデルは許可されたツールのみを見る (model only sees allowed tools)。
    /// フィルタは入力の順序を保存する。
    pub fn filter_tool_specs(&self, specs: Vec<ToolSpec>) -> Vec<ToolSpec> {
        specs
            .into_iter()
            .filter(|spec| self.capabilities.allowed_tools.contains(&spec.name))
            .collect()
    }

    /// This role's access to the project's allowed directories (ADR 0032): read-write
    /// when it may change files through `write`, `edit`, `apply_patch` or `shell`,
    /// read-only otherwise. A run confined to its scratch is always read-only.
    pub fn allowed_access(&self) -> sandbox::PathAccess {
        if self.scratch_confined {
            return sandbox::PathAccess::ReadOnly;
        }
        if ["write", "edit", "apply_patch", "shell"]
            .iter()
            .any(|tool| self.capabilities.allowed_tools.contains(*tool))
        {
            sandbox::PathAccess::ReadWrite
        } else {
            sandbox::PathAccess::ReadOnly
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str) -> ToolSpec {
        ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: name.to_string(),
            description: format!("{name} ツール"),
            input_schema: serde_json::json!({ "type": "object" }),
        }
    }

    fn conversation_config() -> crate::RunConfig {
        crate::RunConfig {
            conversation: true,
            category: Some("conversation".into()),
            ..Default::default()
        }
    }

    fn scratch_config() -> crate::RunConfig {
        crate::RunConfig {
            planner_scratch: true,
            ..Default::default()
        }
    }

    // Given: a Planner, with and without the dedicated-scratch mark, and the other roles
    // When: the run policy is derived from the config
    // Then: the mark adds exactly shell, write and edit to the Planner, keeps the allowed
    //       directories read-only for it, and neither adds anything to another role nor
    //       reaches apply_patch, submit_plan or delegate
    #[test]
    fn scratch_mark_adds_only_shell_write_and_edit_to_a_planner() {
        let plain =
            ExecutionPolicy::for_role(Role::Planner).for_run_config(&Default::default(), false);
        assert_eq!(plain.capabilities, Role::Planner.capabilities());
        assert!(!plain.scratch_confined);
        for tool in ["shell", "write", "edit"] {
            assert!(plain.authorize(tool).is_err(), "{tool}");
        }

        let marked =
            ExecutionPolicy::for_role(Role::Planner).for_run_config(&scratch_config(), false);
        let added: std::collections::BTreeSet<_> = marked
            .capabilities
            .allowed_tools
            .difference(&plain.capabilities.allowed_tools)
            .cloned()
            .collect();
        assert_eq!(
            added,
            ["edit", "shell", "write"]
                .map(str::to_owned)
                .into_iter()
                .collect()
        );
        assert_eq!(
            marked.capabilities.can_delegate,
            plain.capabilities.can_delegate
        );
        for tool in ["apply_patch", "submit_plan", "delegate"] {
            assert!(marked.authorize(tool).is_err(), "{tool}");
        }
        assert!(marked.scratch_confined);
        assert_eq!(marked.allowed_access(), sandbox::PathAccess::ReadOnly);

        for role in [Role::Worker, Role::Reviewer, Role::Advisor, Role::Explorer] {
            let base = ExecutionPolicy::for_role(role).for_run_config(&Default::default(), false);
            let marked = ExecutionPolicy::for_role(role).for_run_config(&scratch_config(), false);
            assert_eq!(base, marked, "{}", role.name());
        }
    }

    // Given: the mark on a run of another purpose / When: its policy is derived / Then: the
    // mark grants nothing, as a category or name alone would not
    #[test]
    fn scratch_mark_grants_nothing_to_an_internal_purpose() {
        let config = crate::RunConfig {
            purpose: crate::RunPurpose::LessonExtract {
                source_run_id: crate::RunId::new(1),
            },
            ..scratch_config()
        };
        let policy = ExecutionPolicy::for_role(Role::Planner).for_run_config(&config, false);
        for tool in ["shell", "write", "edit"] {
            assert!(policy.authorize(tool).is_err(), "{tool}");
        }
        assert!(!policy.scratch_confined);
    }

    #[test]
    fn only_roles_with_file_tools_or_shell_write_allowed_directories() {
        // Given / When / Then: Worker (write, edit, shell) and Reviewer (shell, no direct
        // edit tools) get read-write access; shell can change files.
        for role in [
            Role::Orchestrator,
            Role::Explorer,
            Role::Worker,
            Role::Reviewer,
            Role::WebResearcher,
            Role::Planner,
            Role::Advisor,
            Role::MultimodalLooker,
            Role::Evaluator,
        ] {
            assert_eq!(
                ExecutionPolicy::for_role(role).allowed_access(),
                if matches!(role, Role::Worker | Role::Reviewer) {
                    sandbox::PathAccess::ReadWrite
                } else {
                    sandbox::PathAccess::ReadOnly
                },
                "{}",
                role.name()
            );
        }
    }

    #[test]
    fn apply_patch_alone_grants_read_write_allowed_directories() {
        // Given: a boundary whose only file-changing tool is apply_patch.
        let mut policy = ExecutionPolicy::for_role(Role::Reviewer);
        policy.capabilities = RoleCapabilities::new(["read", "apply_patch"], false);

        // When / Then: apply_patch changes files like write and edit, so the
        // allowed directories become writable.
        assert_eq!(policy.allowed_access(), sandbox::PathAccess::ReadWrite);
    }

    #[test]
    fn only_worker_authorizes_apply_patch() {
        for role in [
            Role::Orchestrator,
            Role::Explorer,
            Role::Worker,
            Role::Reviewer,
            Role::WebResearcher,
            Role::Planner,
            Role::Advisor,
            Role::MultimodalLooker,
            Role::Evaluator,
        ] {
            let policy = ExecutionPolicy::for_role(role);
            let result = policy.authorize("apply_patch");
            if role == Role::Worker {
                assert_eq!(result, Ok(()));
                assert_eq!(
                    names(&policy.filter_tool_specs(vec![spec("apply_patch")])),
                    ["apply_patch"]
                );
            } else {
                let Err(RuntimeError::CapabilityDenied {
                    role: denied,
                    tool,
                    reason,
                }) = result
                else {
                    panic!("{} must not apply patches", role.name());
                };
                assert_eq!(denied, role.name());
                assert_eq!(tool, "apply_patch");
                assert!(!reason.is_empty());
                assert!(
                    policy
                        .filter_tool_specs(vec![spec("apply_patch")])
                        .is_empty()
                );
            }
        }
    }

    fn names(specs: &[ToolSpec]) -> Vec<&str> {
        specs.iter().map(|spec| spec.name.as_str()).collect()
    }

    fn standard_executor(policy: sandbox::ApprovalPolicy) -> tools::ToolExecutor {
        tools::ToolExecutor::with_standard_tools(
            std::sync::Arc::new(event_bus::EventBus::new(16)),
            std::sync::Arc::new(sandbox::DirectSandbox::new_unchecked()),
        )
        .with_policy(policy)
    }

    #[test]
    fn apply_patch_approval_is_its_own_fs_write_decision() {
        use sandbox::{ApprovalMode, ApprovalPolicy, PolicyDecision};
        // Given / When / Then: by default apply_patch writes files, so it asks.
        assert_eq!(
            standard_executor(ApprovalPolicy::standard(ApprovalMode::OnRequest))
                .classify_tool("apply_patch"),
            Some(PolicyDecision::Ask)
        );

        // Given: edit and write are allowed without asking.
        let edits_allowed = ApprovalPolicy::standard(ApprovalMode::OnRequest)
            .with_override("edit", PolicyDecision::AutoAllow)
            .with_override("write", PolicyDecision::AutoAllow);
        // When / Then: apply_patch does not inherit their overrides.
        let executor = standard_executor(edits_allowed.clone());
        assert_eq!(
            executor.classify_tool("edit"),
            Some(PolicyDecision::AutoAllow)
        );
        assert_eq!(
            executor.classify_tool("apply_patch"),
            Some(PolicyDecision::Ask)
        );

        // Given / When / Then: only an override naming apply_patch changes it.
        let executor =
            standard_executor(edits_allowed.with_override("apply_patch", PolicyDecision::Deny));
        assert_eq!(
            executor.classify_tool("apply_patch"),
            Some(PolicyDecision::Deny)
        );
        assert_eq!(
            executor.classify_tool("write"),
            Some(PolicyDecision::AutoAllow)
        );
    }

    #[test]
    fn conversation_root_adds_web_tools_without_changing_worker_baseline() {
        let baseline = ExecutionPolicy::for_role(Role::Worker)
            .with_escalation_approval(config::EscalationApproval::User)
            .with_escalate_to_user_on_deny(true);
        let policy = baseline
            .clone()
            .for_run_config(&conversation_config(), true);
        let mut expected = baseline.clone();
        expected.capabilities.allowed_tools.extend(
            [
                "web_search",
                "web_fetch",
                "plan_read",
                "plan_update",
                "present",
                "render_artifact",
                "inspect_artifact",
                "create_goal",
                "get_goal",
                "submit_goal_check",
                "schedule_reminder",
                "list_reminders",
                "cancel_reminder",
            ]
            .into_iter()
            .chain(agents::BROWSER_TOOLS)
            .map(str::to_owned),
        );
        assert_eq!(policy, expected);
        for tool in &expected.capabilities.allowed_tools {
            assert_eq!(policy.authorize(tool), Ok(()), "{tool}");
        }
        let specs: Vec<_> = expected
            .capabilities
            .allowed_tools
            .iter()
            .map(|name| spec(name))
            .collect();
        assert_eq!(policy.filter_tool_specs(specs.clone()), specs);
        for tool in [
            "delegate",
            "submit_lesson_review",
            "inspect_learning_source",
            "inspect_lesson_snapshot",
            "inspect_file_snapshot",
        ] {
            assert!(policy.authorize(tool).is_err(), "{tool}");
            assert!(policy.filter_tool_specs(vec![spec(tool)]).is_empty());
        }
    }

    #[test]
    fn conversation_web_tools_require_authority_category_and_root() {
        let baseline = ExecutionPolicy::for_role(Role::Worker);
        assert!(!crate::RunConfig::default().conversation);
        for (config, is_root) in [
            (conversation_config(), false),
            (
                crate::RunConfig {
                    conversation: false,
                    ..conversation_config()
                },
                true,
            ),
            (
                crate::RunConfig {
                    category: None,
                    ..conversation_config()
                },
                true,
            ),
            (
                crate::RunConfig {
                    category: Some("quick".into()),
                    ..conversation_config()
                },
                true,
            ),
        ] {
            let policy = baseline.clone().for_run_config(&config, is_root);
            let mut expected = baseline.clone();
            if is_root {
                expected
                    .capabilities
                    .allowed_tools
                    .extend(["create_goal", "get_goal", "submit_goal_check"].map(str::to_owned));
            }
            if config.conversation && is_root {
                expected.capabilities.allowed_tools.extend(
                    ["plan_read", "plan_update", "present", "inspect_artifact"].map(str::to_owned),
                );
            }
            assert_eq!(policy, expected);
            for tool in ["web_search", "web_fetch"] {
                assert!(matches!(
                    policy.authorize(tool),
                    Err(RuntimeError::CapabilityDenied { .. })
                ));
                assert!(policy.filter_tool_specs(vec![spec(tool)]).is_empty());
            }
        }
    }

    #[test]
    fn conversation_does_not_add_authority_to_other_roles() {
        for role in [
            Role::Orchestrator,
            Role::Explorer,
            Role::Reviewer,
            Role::WebResearcher,
            Role::Planner,
            Role::Advisor,
            Role::MultimodalLooker,
            Role::Evaluator,
        ] {
            let baseline = ExecutionPolicy::for_role(role);
            let policy = baseline
                .clone()
                .for_run_config(&conversation_config(), true);
            let mut expected = baseline.clone();
            expected
                .capabilities
                .allowed_tools
                .extend(["create_goal", "get_goal", "submit_goal_check"].map(str::to_owned));
            if role == Role::Orchestrator {
                expected.capabilities.allowed_tools.extend(
                    [
                        "plan_read",
                        "plan_update",
                        "present",
                        "inspect_artifact",
                        "lane_open",
                        "lane_list",
                        "lane_questions",
                        "lane_answer",
                        "lane_verify",
                        "lane_close",
                        "lane_set_policy",
                        "lane_detach",
                        "lane_send",
                        "lane_revise_brief",
                        "schedule_reminder",
                        "list_reminders",
                        "cancel_reminder",
                    ]
                    .map(str::to_owned),
                );
            }
            assert_eq!(policy, expected);
            // Orchestrator already allows fetch and WebResearcher already allows both.
            for tool in ["web_search", "web_fetch"] {
                assert_eq!(policy.authorize(tool), baseline.authorize(tool));
                assert_eq!(
                    policy.filter_tool_specs(vec![spec(tool)]),
                    baseline.filter_tool_specs(vec![spec(tool)])
                );
            }
        }
    }

    #[test]
    fn render_artifact_requires_visual_worker_or_conversation_root_worker() {
        let visual = crate::RunConfig {
            category: Some("visual".into()),
            ..Default::default()
        };
        let cases = [
            (Role::Worker, visual.clone(), false, true),
            (Role::Worker, visual.clone(), true, true),
            (Role::Worker, conversation_config(), true, true),
            // A delegated child never inherits the conversation category's authority.
            (Role::Worker, conversation_config(), false, false),
            (
                Role::Worker,
                crate::RunConfig {
                    category: Some("quick".into()),
                    ..Default::default()
                },
                false,
                false,
            ),
            (Role::Worker, crate::RunConfig::default(), true, false),
            (
                Role::Worker,
                crate::RunConfig {
                    purpose: crate::RunPurpose::LessonExtract {
                        source_run_id: crate::RunId::new(1),
                    },
                    learning_internal: true,
                    ..visual.clone()
                },
                false,
                false,
            ),
            (Role::Orchestrator, conversation_config(), true, false),
            (Role::Reviewer, visual.clone(), false, false),
            (Role::MultimodalLooker, visual, false, false),
        ];
        for (role, config, is_root, allowed) in cases {
            let policy = ExecutionPolicy::for_role(role).for_run_config(&config, is_root);
            assert_eq!(
                policy.authorize("render_artifact").is_ok(),
                allowed,
                "{role:?} {:?} root={is_root}",
                config.category
            );
        }
    }

    #[test]
    fn code_symbols_follows_grep_in_review_runs_but_not_in_learning_runs() {
        let source = crate::RunId::new(1);
        for (role, purpose, allowed) in [
            (
                Role::Reviewer,
                crate::RunPurpose::ThreadGoalReview {
                    root_run_id: source,
                    epoch: 1,
                },
                true,
            ),
            (
                Role::Reviewer,
                crate::RunPurpose::LaneVerification {
                    verification_id: event_bus::lane::VerificationId([0; 16]),
                    lead_root: source,
                },
                true,
            ),
            (
                Role::Worker,
                crate::RunPurpose::LessonExtract {
                    source_run_id: source,
                },
                false,
            ),
            (
                Role::Reviewer,
                crate::RunPurpose::LessonReview {
                    source_run_id: source,
                    extraction_run_id: crate::RunId::new(2),
                },
                false,
            ),
        ] {
            let config = crate::RunConfig {
                purpose,
                learning_internal: true,
                ..Default::default()
            };
            let policy = ExecutionPolicy::for_role(role).for_run_config(&config, true);
            assert_eq!(
                policy.authorize("code_symbols").is_ok(),
                allowed,
                "{role:?} {purpose:?}"
            );
            assert_eq!(policy.authorize("grep").is_ok(), allowed, "{role:?}");
        }
    }
    #[test]
    fn present_is_limited_to_conversation_roots() {
        let visual_child = crate::RunConfig {
            category: Some("visual".into()),
            ..Default::default()
        };
        for (role, config, is_root, allowed) in [
            (Role::Worker, conversation_config(), true, true),
            (
                Role::Orchestrator,
                crate::RunConfig {
                    conversation: true,
                    ..Default::default()
                },
                true,
                true,
            ),
            (Role::Worker, conversation_config(), false, false),
            (Role::Worker, visual_child, false, false),
            (Role::Orchestrator, crate::RunConfig::default(), true, false),
            (Role::Reviewer, conversation_config(), true, false),
        ] {
            let policy = ExecutionPolicy::for_role(role).for_run_config(&config, is_root);
            assert_eq!(
                policy.authorize("present").is_ok(),
                allowed,
                "{role:?} root={is_root}"
            );
        }
    }

    #[test]
    fn inspect_artifact_goes_to_those_who_render_or_present() {
        let visual = crate::RunConfig {
            category: Some("visual".into()),
            ..Default::default()
        };
        let orchestrator_conversation = crate::RunConfig {
            conversation: true,
            ..Default::default()
        };
        for (role, config, is_root, allowed) in [
            (Role::Worker, visual.clone(), false, true),
            (Role::Worker, conversation_config(), true, true),
            (Role::Orchestrator, orchestrator_conversation, true, true),
            (Role::Worker, conversation_config(), false, false),
            (Role::Worker, crate::RunConfig::default(), true, false),
            (Role::Orchestrator, crate::RunConfig::default(), true, false),
            (Role::Reviewer, visual, false, false),
            (Role::WebResearcher, conversation_config(), true, false),
        ] {
            let policy = ExecutionPolicy::for_role(role).for_run_config(&config, is_root);
            assert_eq!(
                policy.authorize("inspect_artifact").is_ok(),
                allowed,
                "{role:?} {:?} root={is_root}",
                config.category
            );
        }
    }

    #[test]
    fn conversation_never_expands_learning_stage_tools() {
        for (role, purpose) in [
            (
                Role::Worker,
                crate::RunPurpose::LessonExtract {
                    source_run_id: crate::RunId::new(1),
                },
            ),
            (
                Role::Reviewer,
                crate::RunPurpose::LessonReview {
                    source_run_id: crate::RunId::new(1),
                    extraction_run_id: crate::RunId::new(2),
                },
            ),
        ] {
            for learning_internal in [false, true] {
                let config = crate::RunConfig {
                    purpose,
                    learning_internal,
                    ..conversation_config()
                };
                let policy = ExecutionPolicy::for_role(role).for_run_config(&config, true);
                let ordinary = crate::RunConfig {
                    conversation: false,
                    category: None,
                    ..config
                };
                assert_eq!(
                    policy,
                    ExecutionPolicy::for_role(role).for_run_config(&ordinary, true)
                );
                for tool in ["web_search", "web_fetch"] {
                    assert!(policy.authorize(tool).is_err());
                }
            }
        }
    }

    // Given: Orchestrator のポリシーと read/edit/shell/grep のツール定義
    // When: filter_tool_specs に渡す
    // Then: mutation 系 (edit/shell) が除去され、read/grep だけが順序を保って残る
    #[test]
    fn orchestrator_policy_filters_out_mutation_tool_specs() {
        let policy = ExecutionPolicy::for_role(Role::Orchestrator);
        let specs = vec![
            spec("read"),
            spec("write"),
            spec("edit"),
            spec("shell"),
            spec("grep"),
        ];

        let filtered = policy.filter_tool_specs(specs);

        let names: Vec<&str> = filtered.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["read", "grep"]);
    }

    // Given: Worker のポリシー (read/edit/grep/shell/git_diff を許可)
    // When: edit を authorize する
    // Then: 許可される
    #[test]
    fn worker_authorize_edit_is_allowed() {
        let policy = ExecutionPolicy::for_role(Role::Worker);

        assert_eq!(policy.authorize("edit"), Ok(()));
        assert_eq!(policy.authorize("write"), Ok(()));
        assert_eq!(policy.authorize("apply_patch"), Ok(()));
    }

    // Given: Explorer のポリシー (read/grep のみ)
    // When: edit を authorize する
    // Then: CapabilityDenied (role/tool/reason) で拒否される
    #[test]
    fn explorer_authorize_edit_is_denied() {
        let policy = ExecutionPolicy::for_role(Role::Explorer);

        let Err(RuntimeError::CapabilityDenied { role, tool, reason }) = policy.authorize("edit")
        else {
            panic!("Explorer の edit は拒否されるべき");
        };

        assert_eq!(role, "Explorer");
        assert_eq!(tool, "edit");
        assert!(!reason.is_empty());
    }

    // Given: Orchestrator のポリシー (委譲系・メッセージ系メタ操作を許可)
    // When: delegate 系と send/wait/inbox のメタ操作名を authorize する
    // Then: capability 集合に含まれるため許可される
    #[test]
    fn orchestrator_authorizes_delegation_and_messaging_meta_ops() {
        let policy = ExecutionPolicy::for_role(Role::Orchestrator);

        for op in [
            "delegate",
            "send_message",
            "send",
            "inbox",
            "wait",
            "cancel",
        ] {
            assert_eq!(
                policy.authorize(op),
                Ok(()),
                "meta-op {op} は Orchestrator に許可されるべき"
            );
        }
    }

    // Given: Worker のポリシー (委譲不可)
    // When: delegate を authorize する
    // Then: CapabilityDenied で拒否される
    #[test]
    fn worker_authorize_delegate_is_denied() {
        let policy = ExecutionPolicy::for_role(Role::Worker);

        assert!(matches!(
            policy.authorize("delegate"),
            Err(RuntimeError::CapabilityDenied { .. })
        ));
    }

    // Given: Worker と各非 Worker ロールのポリシー
    // When: handoff_to_lane を authorize する
    // Then: Worker のみ許可され、他ロールは CapabilityDenied になる
    #[test]
    fn worker_authorizes_escalate_and_other_roles_deny_it() {
        assert_eq!(
            ExecutionPolicy::for_role(Role::Worker).authorize("handoff_to_lane"),
            Ok(())
        );

        for role in [
            Role::Orchestrator,
            Role::Explorer,
            Role::Reviewer,
            Role::WebResearcher,
        ] {
            assert!(matches!(
                ExecutionPolicy::for_role(role).authorize("handoff_to_lane"),
                Err(RuntimeError::CapabilityDenied { .. })
            ));
        }
    }

    // Given: Worker のポリシーと read/edit/shell/delegate のツール定義
    // When: filter_tool_specs に渡す
    // Then: 境界内 3 つ (read/edit/shell) が残り、境界外の delegate は除去される
    #[test]
    fn worker_policy_keeps_boundary_tools_and_drops_others() {
        let policy = ExecutionPolicy::for_role(Role::Worker);
        let specs = vec![
            spec("read"),
            spec("write"),
            spec("edit"),
            spec("shell"),
            spec("delegate"),
        ];

        let filtered = policy.filter_tool_specs(specs);

        let names: Vec<&str> = filtered.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["read", "write", "edit", "shell"]);
    }

    // Given: META_OPS の正規集合
    // When: is_meta_op を全要素と境界外の名前に適用する
    // Then: 全操作が true、通常ツール・空文字は false
    #[test]
    fn meta_ops_membership_is_exhaustive() {
        for &op in META_OPS {
            assert!(is_meta_op(op), "{op} は meta-op であるべき");
        }
        assert!(!is_meta_op("edit"));
        assert!(!is_meta_op("write"));
        assert!(!is_meta_op("read"));
        assert!(!is_meta_op(""));
    }

    #[test]
    fn orchestrator_authorizes_skill_load() {
        let policy = ExecutionPolicy::for_role(Role::Orchestrator);

        assert_eq!(policy.authorize("skill_load"), Ok(()));
    }

    #[test]
    fn worker_authorizes_skill_load() {
        let policy = ExecutionPolicy::for_role(Role::Worker);

        assert_eq!(policy.authorize("skill_load"), Ok(()));
    }

    #[test]
    fn explorer_denies_skill_load() {
        let policy = ExecutionPolicy::for_role(Role::Explorer);

        assert!(matches!(
            policy.authorize("skill_load"),
            Err(RuntimeError::CapabilityDenied { .. })
        ));
    }

    #[test]
    fn reviewer_denies_skill_load() {
        let policy = ExecutionPolicy::for_role(Role::Reviewer);

        assert!(matches!(
            policy.authorize("skill_load"),
            Err(RuntimeError::CapabilityDenied { .. })
        ));
    }

    // Given: Reviewer ロール
    // When: for_role で構築する
    // Then: role_name と capabilities がロール定義どおりになる
    #[test]
    fn for_role_carries_role_name_and_capabilities() {
        let policy = ExecutionPolicy::for_role(Role::Reviewer);

        assert_eq!(policy.role_name, "Reviewer");
        assert_eq!(policy.capabilities, Role::Reviewer.capabilities());
    }
}

#[cfg(test)]
mod lane_management_exposure_tests {
    use super::*;
    #[test]
    fn management_catalog_depends_only_on_role_root_and_immutable_scope() {
        for role in [
            Role::Orchestrator,
            Role::Worker,
            Role::Reviewer,
            Role::Planner,
        ] {
            for root in [false, true] {
                for lane in [None, Some(event_bus::LaneScope::Lane)] {
                    let config = crate::RunConfig {
                        lane_scope: lane,
                        ..Default::default()
                    };
                    let policy = ExecutionPolicy::for_role(role).for_run_config(&config, root);
                    for name in [
                        "lane_set_policy",
                        "lane_detach",
                        "lane_send",
                        "lane_revise_brief",
                    ] {
                        assert_eq!(
                            policy.authorize(name).is_ok(),
                            role == Role::Orchestrator && root && lane.is_none()
                        );
                    }
                    assert!(policy.authorize("lane_reattach").is_err());
                }
            }
        }
    }
}

#[cfg(test)]
mod scheduled_reminder_exposure_tests {
    use super::*;
    use crate::RunPurpose;

    const TOOLS: [&str; 3] = ["schedule_reminder", "list_reminders", "cancel_reminder"];

    #[test]
    fn only_a_general_root_orchestrator_or_conversation_worker_has_the_reminder_tools() {
        let all_roles = [
            Role::Orchestrator,
            Role::Explorer,
            Role::Worker,
            Role::Reviewer,
            Role::WebResearcher,
            Role::Planner,
            Role::Advisor,
            Role::MultimodalLooker,
            Role::Evaluator,
        ];
        let conversation_category = CategoryId::Conversation.to_string();
        for role in all_roles {
            for root in [false, true] {
                for lane in [None, Some(event_bus::LaneScope::Lane)] {
                    for conversation in [false, true] {
                        for category in [None, Some(conversation_category.clone())] {
                            let config = crate::RunConfig {
                                lane_scope: lane,
                                conversation,
                                category: category.clone(),
                                ..Default::default()
                            };
                            let policy =
                                ExecutionPolicy::for_role(role).for_run_config(&config, root);
                            // An Orchestrator root qualifies lane or not; a Worker root only as
                            // a lane-less conversation Worker.
                            let expected = root
                                && (role == Role::Orchestrator
                                    || (role == Role::Worker
                                        && lane.is_none()
                                        && conversation
                                        && category.is_some()));
                            for name in TOOLS {
                                assert_eq!(
                                    policy.authorize(name).is_ok(),
                                    expected,
                                    "{} root={root} lane={lane:?} conversation={conversation} category={category:?} {name}",
                                    role.name()
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn no_other_run_purpose_gets_them() {
        for purpose in [
            RunPurpose::Setup {
                binding: uuid::Uuid::nil(),
            },
            RunPurpose::ThreadGoalReview {
                root_run_id: crate::RunId::new(1),
                epoch: 0,
            },
            RunPurpose::LessonExtract {
                source_run_id: crate::RunId::new(1),
            },
        ] {
            let config = crate::RunConfig {
                purpose,
                conversation: true,
                category: Some(CategoryId::Conversation.to_string()),
                ..Default::default()
            };
            for role in [Role::Orchestrator, Role::Worker, Role::Reviewer] {
                let policy = ExecutionPolicy::for_role(role).for_run_config(&config, true);
                for name in TOOLS {
                    assert!(policy.authorize(name).is_err(), "{} {name}", role.name());
                }
            }
        }
    }

    #[test]
    fn the_specs_keep_one_fixed_order_in_a_root_catalog_and_no_child_has_them() {
        let specs: Vec<_> = crate::META_OPS
            .iter()
            .map(|name| crate::meta::tool_spec(name))
            .collect();
        let worker = crate::RunConfig {
            conversation: true,
            category: Some(CategoryId::Conversation.to_string()),
            ..Default::default()
        };
        for (role, config) in [
            (Role::Orchestrator, crate::RunConfig::default()),
            (Role::Worker, worker),
        ] {
            let policy = ExecutionPolicy::for_role(role).for_run_config(&config, true);
            let names: Vec<_> = policy
                .filter_tool_specs(specs.clone())
                .into_iter()
                .map(|spec| spec.name)
                .collect();
            let at = names.iter().position(|n| n == TOOLS[0]).unwrap();
            assert_eq!(&names[at..at + 3], TOOLS, "{}", role.name());
            let child = ExecutionPolicy::for_role(role).for_run_config(&config, false);
            assert!(
                child
                    .filter_tool_specs(specs.clone())
                    .iter()
                    .all(|spec| !TOOLS.contains(&spec.name.as_str())),
                "{}",
                role.name()
            );
        }
    }
}
