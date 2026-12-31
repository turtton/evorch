//! One ingress boundary for mutations addressed to the reserved workspace.
use serde_json::Value;
use workbench_protocol::{
    commands::{Command, CommandReply, CommandResult, ComposerRole, SendChat},
    conversation::{ConversationCommand, ConversationResult, StartSetup},
    envelope::Provenance,
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    namespaces::ExecutionCommand,
};
use workspace_state::{SetupThreadBinding, SidebarStore};

use super::{CommandHost, Seen};
use crate::setup;

impl CommandHost {
    pub(in crate::ingress) fn start_setup(
        &mut self,
        cmd: StartSetup,
        provenance: &Provenance,
        context: Option<&workbench_authority::IngressContext>,
    ) -> Result<CommandReply, WorkbenchError> {
        let sidebar = self
            .lane_sidebar_path
            .as_ref()
            .ok_or_else(setup::unavailable)?;
        let root = self
            .service
            .runtime()
            .setup_workspace()
            .ok_or_else(setup::workspace_path_unavailable)?
            .to_path_buf();
        setup::check_project(sidebar, &root)?;
        let project = setup::project();
        // Resolve before constructing a run (including a retried StartSetup).
        // The stored discriminator distinguishes refs that render identical bytes.
        let summary = cmd
            .summary_ref
            .as_ref()
            .map(|id| self.authorized_setup_summary(id, context))
            .transpose()?;
        let (text, summary_fingerprint) = if let Some((id, summary)) =
            cmd.summary_ref.as_ref().zip(summary.as_ref())
        {
            use sha2::{Digest, Sha256};
            (
                format!(
                    "{}\n\nDistinguish setup problems from possible product defects. Do not ask for credential values or raw logs.\n\n{}",
                    setup::START,
                    summary.text
                ),
                Some(format!("{:x}", Sha256::digest(id.as_str()))),
            )
        } else {
            (setup::START.into(), None)
        };
        let send = SendChat {
            project: project.clone(),
            thread: cmd.thread.clone(),
            submission_id: cmd.submission_id.clone(),
            composer_role: ComposerRole::Worker,
            text,
            skills: Vec::new(),
            attachments: Vec::new(),
            model_preference: Some(workbench_protocol::commands::ModelPreference {
                profile: cmd.provider.clone(),
                model: Some(cmd.model.clone()),
                speed: Default::default(),
                daybreak: Default::default(),
                reasoning_effort: None,
            }),
            fork_seed: None,
            thread_review: None,
        };
        let existing = setup::binding(sidebar, cmd.thread.as_str())?;
        let matching = existing.as_ref().is_some_and(|b| {
            b.submission_id == cmd.submission_id.as_str()
                && b.expected_revision == cmd.expected_revision.as_str()
                && b.provider == cmd.provider
                && b.model == cmd.model
                && b.summary_fingerprint == summary_fingerprint
        });
        let output = CommandResult::Conversation(ConversationResult::SetupStarted {
            project: project.clone(),
            thread: cmd.thread.clone(),
        });
        let status = self
            .submission_status(cmd.submission_id.as_str())
            .map_err(|_| setup::unavailable())?;
        if let Seen::Known {
            fingerprint,
            run_id,
            ..
        } = status
        {
            if !matching {
                return Err(setup::denied());
            }
            if let Some(summary) = &summary {
                summary.require_live()?;
            }
            let mut reply = super::duplicate_wire_reply(&send, &root, fingerprint, run_id)?;
            reply.result = Some(Box::new(output));
            return Ok(reply);
        }
        if !matches!(status, Seen::New) {
            return Err(setup::denied());
        }
        // Before the workspace is prepared and the thread registered.
        self.refuse_reserved(cmd.thread.as_str())?;
        let document = SidebarStore::new(sidebar)
            .read_unlocked()
            .map_err(|_| setup::unavailable())?;
        if !matching
            && (existing.is_some()
                || document
                    .sidebar
                    .threads
                    .iter()
                    .any(|t| t.id == workspace_state::ThreadId::new(cmd.thread.as_str()))
                || !self.begins_conversation(cmd.thread.as_str()))
        {
            return Err(setup::denied());
        }
        let settings = &self.areas.settings;
        // Before anything is created for the thread: a provider that is not set up refuses the
        // run at its admission, and the user is told so here instead of seeing a thread that
        // ends at once. Judged from what a new run on the provider would use, never from the
        // choice a saved run holds.
        if let Some(reason) = self.service.runtime().new_run_setup_problem(&cmd.provider) {
            return Err(WorkbenchError::new(
                ErrorCode::Conflict,
                reason,
                RetryAdvice::UserActionRequired,
            ));
        }
        let _settings_gate = settings.setup_start_gate(&cmd.expected_revision)?;
        let config_dir = sidebar.parent().ok_or_else(setup::unavailable)?;
        let config = setup::config_dir_load(config_dir)?;
        let bound = existing.unwrap_or_else(|| SetupThreadBinding {
            binding: uuid::Uuid::new_v4().to_string(),
            provider: cmd.provider,
            model: cmd.model,
            submission_id: cmd.submission_id.to_string(),
            expected_revision: cmd.expected_revision.as_str().into(),
            summary_fingerprint,
        });
        if self.projects.entries().into_iter().any(|(id, path)| {
            if id == project {
                path != root
            } else {
                path == root || path.canonicalize().is_ok_and(|p| p == root)
            }
        }) {
            return Err(setup::denied());
        }
        // run_config can create the workspace leaf. Check liveness both
        // before preparing it and before committing the thread registration.
        if let Some(summary) = &summary {
            summary.require_live()?;
        }
        setup::run_config(self.service.runtime(), sidebar, &config, &bound)?;
        if let Some(summary) = &summary {
            summary.require_live()?;
        }
        self.areas.workspace.register_setup_thread(
            &crate::areas::workspace::NewThread {
                project: &project,
                thread: &cmd.thread,
                title_hint: setup::TITLE,
                title_by_model: false,
                project_root: Some(root.clone()),
                orchestrator: false,
                fork: None,
                review: crate::areas::workspace::ReviewCreation::ProjectDefault,
                begun: false,
                lock_budget: None,
            },
            bound,
        )?;
        self.sync_projects()?;
        let mut reply = self.send_chat(&send, provenance, None)?;
        reply.result = Some(Box::new(output));
        Ok(reply)
    }

    pub(super) fn check_setup_command(&self, command: &Command) -> Result<(), WorkbenchError> {
        if matches!(
            command,
            Command::Conversation(ConversationCommand::StartSetup(_))
        ) {
            return Ok(());
        }
        let runtime = self.service.runtime();
        let Some(sidebar) = self.lane_sidebar_path.as_ref() else {
            return Ok(());
        };
        let json = serde_json::to_value(command).map_err(|_| setup::denied())?;
        let payload = json.pointer("/payload/payload").unwrap_or(&Value::Null);
        let mut targets = Targets::default();
        targets.collect(payload);
        let explicit_setup = targets.projects.contains(&setup::PROJECT);
        if runtime.setup_workspace().is_none()
            && !self
                .projects
                .entries()
                .iter()
                .any(|(id, _)| id.as_str() == setup::PROJECT)
        {
            // An embedded host without setup should not need a workspace
            // document to classify ordinary lane commands.
            return if explicit_setup {
                Err(setup::denied())
            } else {
                Ok(())
            };
        }
        let document = if targets.threads.is_empty() {
            None
        } else {
            Some(
                SidebarStore::new(sidebar)
                    .read_unlocked()
                    .map_err(|_| setup::unavailable())?,
            )
        };
        let reserved = explicit_setup
            || targets.paths.iter().any(|path| {
                runtime.setup_workspace().is_some_and(|root| {
                    let path = std::path::Path::new(path);
                    path == root || path.canonicalize().is_ok_and(|p| p == root)
                })
            })
            || document.as_ref().is_some_and(|d| {
                d.sidebar.threads.iter().any(|t| {
                    (t.setup.is_some()
                        || t.project_id == workspace_state::ProjectId::new(setup::PROJECT))
                        && targets
                            .threads
                            .iter()
                            .any(|id| t.id == workspace_state::ThreadId::new(*id))
                })
            })
            || (!targets.runs.is_empty()
                && runtime
                    .with_storage_reader(|db| {
                        for id in &targets.runs {
                            let Some(membership) = db.thread_of_run(id)? else {
                                continue;
                            };
                            if db.thread(&membership.thread_id)?.is_some_and(|row| {
                                row.project_id.as_deref() == Some(setup::PROJECT)
                                    || row.project_root.as_deref().is_some_and(|root| {
                                        Some(std::path::Path::new(root))
                                            == runtime.setup_workspace()
                                    })
                            }) {
                                return Ok(true);
                            }
                        }
                        Ok(false)
                    })
                    .map_err(|_| setup::unavailable())?
                    == Some(true));
        if !reserved {
            return Ok(());
        }
        if setup_operation(
            json["type"].as_str().unwrap_or(""),
            json["payload"]["type"].as_str().unwrap_or(""),
        ) != Some(true)
        {
            return Err(setup::denied());
        }
        match command {
            Command::Conversation(ConversationCommand::SendChat(send)) => {
                let bound =
                    setup::binding(sidebar, send.thread.as_str())?.ok_or_else(setup::denied)?;
                if send.project.as_str() != setup::PROJECT
                    || send.composer_role != ComposerRole::Worker
                    || send.fork_seed.is_some()
                    || !send.skills.is_empty()
                    || send.text.trim_start().starts_with("/goal")
                    || !inherits_selection(send.model_preference.as_ref(), &bound)
                {
                    return Err(setup::denied());
                }
            }
            Command::Conversation(ConversationCommand::ContinueChat(input)) => {
                let bound =
                    setup::binding(sidebar, input.thread.as_str())?.ok_or_else(setup::denied)?;
                if input.project.as_str() != setup::PROJECT
                    || input.composer_role != ComposerRole::Worker
                    || !inherits_selection(input.model_preference.as_ref(), &bound)
                {
                    return Err(setup::denied());
                }
            }
            Command::Conversation(ConversationCommand::BeginAttachment {
                project, thread, ..
            }) => {
                if project.as_str() != setup::PROJECT
                    || setup::binding(sidebar, thread.as_str())?.is_none()
                {
                    return Err(setup::denied());
                }
            }
            Command::Execution(ExecutionCommand::StopRun(input))
                if setup::binding(sidebar, input.thread.as_str())?.is_none() =>
            {
                return Err(setup::denied());
            }
            _ => {}
        }
        Ok(())
    }
}

fn inherits_selection(
    given: Option<&workbench_protocol::commands::ModelPreference>,
    bound: &SetupThreadBinding,
) -> bool {
    given.is_none_or(|p| {
        p.profile == bound.provider
            && p.model.as_deref() == Some(bound.model.as_str())
            && p.reasoning_effort.is_none()
            && p.speed == Default::default()
            && p.daybreak == Default::default()
    })
}

fn setup_operation(namespace: &str, operation: &str) -> Option<bool> {
    match (namespace, operation) {
        (
            "conversation",
            "start_setup" | "send_chat" | "continue_chat" | "withdraw_follow_up"
            | "begin_attachment" | "append_attachment" | "finish_attachment" | "discard_attachment",
        )
        | ("execution", "stop_chat" | "stop_run")
        | ("workspace", "rename_thread" | "set_family_pinned") => Some(true),
        ("approvals", "decide_tool_approval") => Some(false),
        ("artifacts", "open_preview" | "bind_artifact_content") => Some(false),
        (
            "auth",
            "refresh_credentials"
            | "save_api_key"
            | "delete_credential"
            | "start_login"
            | "submit_login_input"
            | "cancel_login"
            | "store_project_discord_token"
            | "remove_project_discord_token"
            | "refresh_project_discord_credential"
            | "store_cloud_token"
            | "remove_cloud_token"
            | "refresh_cloud_credential",
        ) => Some(false),
        (
            "browser",
            "create_renderer_session"
            | "resume_renderer_session"
            | "close_renderer_session"
            | "resize_renderer_tab"
            | "set_renderer_streaming"
            | "set_renderer_frame_rate"
            | "renderer_cdp"
            | "settle_renderer_tab"
            | "take_renderer_notices"
            | "capture_renderer_tab"
            | "close_renderer_tab"
            | "grant_renderer_observer"
            | "subscribe_renderer_frames"
            | "unsubscribe_renderer_frames"
            | "bind_renderer_data"
            | "acknowledge_renderer_operation"
            | "subscribe_agent_frames"
            | "unsubscribe_agent_frames"
            | "bind_agent_data",
        ) => Some(false),
        (
            "conversation",
            "resolve_project"
            | "create_execution"
            | "branch_thread"
            | "create_goal"
            | "compact_chat"
            | "deliver_follow_ups_next_turn"
            | "schedule_reminder"
            | "cancel_reminder",
        ) => Some(false),
        (
            "evaluation",
            "start_evaluation_run" | "start_evaluation_report" | "cancel_evaluation_job",
        ) => Some(false),
        (
            "execution",
            "submit_goal"
            | "set_goal_review"
            | "set_goal_checks_paused"
            | "set_agent_web_tools_enabled"
            | "start_invocation"
            | "end_invocation"
            | "ask_btw"
            | "cancel_btw",
        ) => Some(false),
        (
            "improvement",
            "mark_improvement_reviewed"
            | "dismiss_improvement"
            | "triage_improvement"
            | "report_improvement"
            | "prepare_manual_issue"
            | "resolve_issue_submission"
            | "start_instruction_review"
            | "confirm_file_proposal"
            | "dismiss_file_proposal",
        ) => Some(false),
        // The setup assistant's own confirmation-only reports: the sole
        // improvement operations that may address the reserved scope. Each
        // is bound to the setup draft by the submission service.
        ("improvement", "prepare_setup_issue" | "confirm_issue_submission") => Some(true),
        ("lanes", "manage_lane" | "close_lane" | "resume_lane_deliveries") => Some(false),
        ("lifecycle", "restart" | "quarantine" | "owned_graphs" | "update") => Some(false),
        ("maintenance", "start_maintenance" | "cancel_maintenance") => Some(false),
        (
            "federation",
            "register_peer"
            | "open_remote_lane"
            | "send_remote_instruction"
            | "close_remote_lane"
            | "answer_remote_group",
        ) => Some(false),
        (
            "mcp",
            "refresh" | "save_override" | "set_enabled" | "preview_approval" | "confirm_approval"
            | "revoke_approval" | "test_connection" | "cancel_operation" | "save_secret"
            | "delete_secret",
        ) => Some(false),
        (
            "memory",
            "set_memory_favorite"
            | "clear_memory_favorite"
            | "validate_memory"
            | "promote_memory"
            | "reject_memory",
        ) => Some(false),
        (
            "pull_requests",
            "link_pull_request"
            | "unlink_pull_request"
            | "refresh_pull_request"
            | "confirm_pull_request_candidate"
            | "dismiss_pull_request_candidate"
            | "set_auto_fix"
            | "reset_auto_fix_budget"
            | "change_auto_fix_destination"
            | "request_manual_notice",
        ) => Some(false),
        ("questions", "answer_user_question_group") => Some(false),
        (
            "settings",
            "refresh_settings"
            | "save_document"
            | "save_provider"
            | "save_provider_request_limit"
            | "save_resident_session_limit"
            | "delete_provider"
            | "reload_models"
            | "save_feature_settings"
            | "fetch_provider_models"
            | "prepare_initial_routing"
            | "resolve_initial_routing"
            | "prepare_generated_routes"
            | "add_generated_routes"
            | "save_routing"
            | "delete_route"
            | "save_role_binding"
            | "create_role_profile"
            | "delete_role_profile"
            | "set_project_role_profile"
            | "save_project_discord_settings"
            | "set_project_discord_enabled"
            | "resume_project_discord_writes",
        ) => Some(false),
        (
            "workspace",
            "register_project"
            | "rename_project"
            | "set_project_trust"
            | "update_allowed_directory"
            | "set_thread_model_choice"
            | "set_family_archived"
            | "set_thread_extra_read_dirs"
            | "set_thread_sandbox_review"
            | "set_project_layout",
        ) => Some(false),
        _ => None,
    }
}

#[derive(Default)]
struct Targets<'a> {
    projects: Vec<&'a str>,
    threads: Vec<&'a str>,
    runs: Vec<&'a str>,
    paths: Vec<&'a str>,
}

impl<'a> Targets<'a> {
    fn collect(&mut self, node: &'a Value) {
        match node {
            Value::Object(fields) => {
                for (key, val) in fields {
                    let dest = match key.as_str() {
                        "project" | "project_id" => Some(&mut self.projects),
                        "thread" | "thread_id" | "thread_ids" | "threads" | "source_thread"
                        | "destination_thread" | "target_thread" | "lead_thread"
                        | "lead_thread_id" | "family" | "key" | "parent_thread" | "also_for"
                        | "destination" => Some(&mut self.threads),
                        "run"
                        | "run_id"
                        | "run_ids"
                        | "source_run"
                        | "source_run_id"
                        | "root_run"
                        | "root_run_id"
                        | "expected_lead_root_run_id"
                        | "owner_run"
                        | "owned_run"
                        | "runs"
                        | "coordinator_run"
                        | "root"
                            if key != "root"
                                || val.as_str().is_some_and(|v| !v.starts_with('/')) =>
                        {
                            Some(&mut self.runs)
                        }
                        "root" | "project_root" | "repo_root" | "path" => Some(&mut self.paths),
                        _ => None,
                    };
                    if let Some(dest) = dest {
                        dest.extend(val.as_str());
                        if let Some(items) = val.as_array() {
                            dest.extend(items.iter().filter_map(Value::as_str));
                        }
                    }
                    self.collect(val);
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.collect(item);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_has_an_explicit_setup_decision() {
        for namespace in workbench_protocol::namespaces::NAMESPACES {
            for operation in namespace.commands {
                assert!(
                    setup_operation(namespace.name, operation).is_some(),
                    "{}.{}",
                    namespace.name,
                    operation
                );
            }
        }
        assert_eq!(setup_operation("workspace", "made_up_command"), None);
    }

    #[test]
    fn only_setup_issue_prepare_and_confirm_may_address_the_reserved_scope_of_improvement() {
        for operation in workbench_protocol::namespaces::improvement::COMMAND_OPERATIONS {
            let allowed = matches!(
                *operation,
                "prepare_setup_issue" | "confirm_issue_submission"
            );
            assert_eq!(
                setup_operation("improvement", operation),
                Some(allowed),
                "{operation}"
            );
        }
    }
}
