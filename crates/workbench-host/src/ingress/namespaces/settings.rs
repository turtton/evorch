//! Settings namespace adapter: translates the protocol's operations into the
//! `settings` area service (`self.areas.settings`). Every command is new work
//! for a planned restart: it writes the configuration file or recomposes the
//! models, so a preparing host refuses it, and one that was accepted finishes
//! before the host seals (bounded I/O, nothing waits for a person).
use config::agent_categories::CategoryId;
use workbench_protocol::commands::{CommandDisposition, CommandReply, CommandResult};
use workbench_protocol::envelope::Provenance;
use workbench_protocol::errors::WorkbenchError;
use workbench_protocol::namespaces::settings::{
    SettingsCommand, SettingsQuery, SettingsReply, SettingsResult,
};
use workbench_protocol::queries::{Query, QueryReply};

use crate::ingress::CommandHost;

impl CommandHost {
    pub(in crate::ingress) fn settings_command(
        &mut self,
        command: SettingsCommand,
        _provenance: &Provenance,
        verified: Option<crate::issue_submission::VerifiedLocal>,
        restart: crate::bootstrap::restart::HostCommandPermit,
    ) -> Result<CommandReply, WorkbenchError> {
        let project = match &command {
            SettingsCommand::SetProjectRoleProfile(set) => Some(set.project.clone()),
            SettingsCommand::SaveProjectDiscordSettings(save) => Some(save.project.clone()),
            SettingsCommand::SetProjectDiscordEnabled(set) => Some(set.project.clone()),
            _ => None,
        };
        if matches!(
            command,
            SettingsCommand::SaveProjectDiscordSettings(_)
                | SettingsCommand::SetProjectDiscordEnabled(_)
                | SettingsCommand::ResumeProjectDiscordWrites(_)
        ) && !verified
            .as_ref()
            .is_some_and(crate::issue_submission::VerifiedLocal::is_live)
        {
            // The Discord form names where messages are read from and replied to: only the
            // verified local human, over a connection that is still there, may write it.
            return Err(WorkbenchError::new(
                workbench_protocol::errors::ErrorCode::PermissionDenied,
                "Discord settings require a verified local human",
                workbench_protocol::errors::RetryAdvice::Never,
            ));
        }
        let submitted = if let Some(project) = project {
            // The root comes from the registered project, never from the client; a reserved
            // workspace is refused before this by the setup classification.
            let root = self.project_root(&project)?;
            self.areas
                .settings
                .submit_for_project(command, root, Some(restart), verified)?
        } else {
            self.areas
                .settings
                .submit(command, Some(restart), verified)?
        };
        let mut reply = CommandReply::with_result(CommandResult::Settings(
            SettingsResult::Operation(submitted.view),
        ));
        if submitted.already_applied {
            reply.disposition = CommandDisposition::AlreadyApplied;
        }
        Ok(reply)
    }

    pub(in crate::ingress) fn settings_query(
        &self,
        _query: &Query,
        query: &SettingsQuery,
    ) -> Result<QueryReply, WorkbenchError> {
        let settings = &self.areas.settings;
        Ok(QueryReply::Settings(match query {
            SettingsQuery::ModelChoices { project } => {
                use workbench_protocol::namespaces::settings::{
                    ModelProfileChoice, ProjectModelChoices, ProviderKind, RoleModelChoice,
                };
                let root = self.project_root(project)?;
                let model = self.service.runtime().project_model_snapshot(&root);
                let role = |role, category: Option<&str>| {
                    let attributes = model.selected_attributes_for_invocation(
                        &runtime::AgentInvocationContext {
                            category: category.map(str::to_owned),
                            ..Default::default()
                        },
                        role,
                    );
                    RoleModelChoice {
                        model: model.selected_model(role, category),
                        reasoning_effort: model.selected_reasoning_effort(role, category),
                        speed: crate::model_attributes::speed_to_wire(attributes.speed),
                        daybreak: crate::model_attributes::daybreak_to_wire(attributes.daybreak),
                    }
                };
                // Match chat startup: the conversation category belongs only to Worker.
                let worker = role(
                    runtime::Role::Worker,
                    Some(CategoryId::Conversation.as_str()),
                );
                let orchestrator = role(runtime::Role::Orchestrator, None);
                let profiles = model
                    .available_profiles()
                    .into_iter()
                    .map(|p| ModelProfileChoice {
                        effort_levels: if p.provider_type
                            == model::ProviderType::AnthropicSubscription
                        {
                            crate::areas::settings::claude_subscription_effort_levels(
                                &p.models,
                                p.default_model.as_deref(),
                                &p.effort_levels,
                            )
                        } else {
                            p.effort_levels
                        },
                        name: p.name,
                        provider_type: match p.provider_type {
                            model::ProviderType::Anthropic => ProviderKind::Anthropic,
                            model::ProviderType::AnthropicSubscription => {
                                ProviderKind::AnthropicSubscription
                            }
                            model::ProviderType::OpenAi => ProviderKind::Openai,
                            model::ProviderType::OpenAiCodex => ProviderKind::OpenaiCodex,
                            model::ProviderType::GithubCopilot => ProviderKind::GithubCopilot,
                            model::ProviderType::Openrouter => ProviderKind::Openrouter,
                            model::ProviderType::OpenAiCompatible => ProviderKind::OpenaiCompatible,
                            model::ProviderType::KimiSubscription => ProviderKind::KimiSubscription,
                            model::ProviderType::Cursor => ProviderKind::Cursor,
                            model::ProviderType::OpenCodeGo => ProviderKind::OpencodeGo,
                            model::ProviderType::Neuralwatt => ProviderKind::Neuralwatt,
                        },
                        models: p.models,
                        default_model: p.default_model,
                        attributes: crate::model_attributes::reach(
                            routing::protocol_config(p.api_protocol),
                            p.provider_type == model::ProviderType::OpenAiCompatible,
                            p.supports_fast,
                        ),
                    })
                    .collect();
                SettingsReply::ModelChoices(ProjectModelChoices {
                    project: project.clone(),
                    profiles,
                    worker,
                    orchestrator,
                })
            }
            SettingsQuery::GetSettingsSnapshot {} => {
                SettingsReply::Settings(Box::new(settings.snapshot()?))
            }
            SettingsQuery::GetBindingSettings { profile } => SettingsReply::BindingSettings(
                Box::new(settings.binding_settings(profile.as_deref())?),
            ),
            SettingsQuery::GetFeatureSettings {} => {
                SettingsReply::FeatureSettings(Box::new(settings.feature_settings()?))
            }
            SettingsQuery::GetProjectRoleProfile { project } => {
                let root = self.project_root(project)?;
                SettingsReply::ProjectRoleProfile(
                    workbench_protocol::namespaces::settings::ProjectRoleProfileReply {
                        project: project.clone(),
                        view: settings.project_role_profile(&root),
                    },
                )
            }
            SettingsQuery::GetProjectDiscordStatus { project } => {
                // Only a registered project has a status; the root is never asked of the client.
                self.project_root(project)?;
                SettingsReply::ProjectDiscordStatus(settings.project_discord_status(project))
            }
            SettingsQuery::GetProjectDiscordSettings { project } => {
                let root = self.project_root(project)?;
                SettingsReply::ProjectDiscordSettings(Box::new(
                    workbench_protocol::namespaces::settings::ProjectDiscordSettingsReply {
                        project: project.clone(),
                        view: settings.project_discord_settings(&root),
                    },
                ))
            }
            SettingsQuery::GetSettingsOperation { operation_id } => {
                SettingsReply::Operation(settings.operation(operation_id)?)
            }
            SettingsQuery::GetProviderModels { operation_id } => {
                SettingsReply::ProviderModels(settings.provider_models(operation_id)?)
            }
            SettingsQuery::GetRouteAppendReport { operation_id } => {
                SettingsReply::RouteAppendReport(Box::new(
                    settings.route_append_report(operation_id)?,
                ))
            }
            SettingsQuery::GetGeneratedRoutePreview { operation_id } => {
                SettingsReply::GeneratedRoutePreview(Box::new(
                    settings.generated_route_preview(operation_id)?,
                ))
            }
            SettingsQuery::GetInitialRoutingPreview { operation_id } => {
                SettingsReply::InitialRoutingPreview(
                    settings.initial_routing_preview(operation_id)?,
                )
            }
            SettingsQuery::ListSettingsOperations {} => SettingsReply::Operations {
                operations: settings.operations()?,
            },
        }))
    }
}

impl CommandHost {
    /// Every settings command writes or recomposes: new work.
    pub(in crate::ingress) fn settings_command_access(
        _command: &SettingsCommand,
    ) -> crate::bootstrap::restart::CommandAccess {
        crate::bootstrap::restart::CommandAccess::NewWork
    }
}
