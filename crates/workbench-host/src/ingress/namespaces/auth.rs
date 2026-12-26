//! Auth namespace adapter: translates the protocol's operations into the
//! `auth` area service (`self.areas.auth`).
//!
//! A planned restart treats the commands by what they are: a pasted login
//! input continues a login that exists (accepted until the safe point), a
//! cancellation always goes through, everything else is new work.
use workbench_protocol::commands::{CommandDisposition, CommandReply, CommandResult};
use workbench_protocol::envelope::Provenance;
use workbench_protocol::errors::WorkbenchError;
use workbench_protocol::namespaces::auth::{AuthCommand, AuthQuery, AuthReply, AuthResult};
use workbench_protocol::queries::{Query, QueryReply};

use crate::areas::auth::Submitted;
use crate::ingress::CommandHost;

impl CommandHost {
    pub(in crate::ingress) fn auth_command(
        &mut self,
        command: AuthCommand,
        _provenance: &Provenance,
        verified: Option<crate::issue_submission::VerifiedLocal>,
        restart: crate::bootstrap::restart::HostCommandPermit,
    ) -> Result<CommandReply, WorkbenchError> {
        let discord_project = match &command {
            AuthCommand::StoreProjectDiscordToken(store) => Some(store.project.clone()),
            AuthCommand::RemoveProjectDiscordToken(remove) => Some(remove.project.clone()),
            AuthCommand::RefreshProjectDiscordCredential(refresh) => Some(refresh.project.clone()),
            _ => None,
        };
        let cloud = matches!(
            command,
            AuthCommand::StoreCloudToken(_)
                | AuthCommand::RemoveCloudToken(_)
                | AuthCommand::RefreshCloudCredential(_)
        );
        let gate = self.service().restart_gate();
        let submitted = if cloud {
            self.areas
                .auth
                .submit_cloud(command, verified, Some(restart))?
        } else if let Some(project) = discord_project {
            // The root comes from the registered project, never from the client. Writing a bot
            // token to the keyring needs a live verified local human, judged here and again by
            // the area and right before the keyring is touched.
            let root = self.project_root(&project)?;
            self.areas
                .auth
                .submit_project_discord(command, root, verified, Some(restart))?
        } else {
            self.areas.auth.submit(command, Some(restart), gate)?
        };
        Ok(match submitted {
            Submitted::Operation {
                view,
                already_applied,
            } => {
                let mut reply =
                    CommandReply::with_result(CommandResult::Auth(AuthResult::Operation(view)));
                if already_applied {
                    reply.disposition = CommandDisposition::AlreadyApplied;
                }
                reply
            }
            Submitted::LoginInput(outcome) => {
                CommandReply::with_result(CommandResult::Auth(AuthResult::LoginInput(outcome)))
            }
        })
    }

    pub(in crate::ingress) fn auth_query(
        &self,
        _query: &Query,
        query: &AuthQuery,
        verified: Option<crate::issue_submission::VerifiedLocal>,
    ) -> Result<QueryReply, WorkbenchError> {
        let auth = &self.areas.auth;
        Ok(QueryReply::Auth(match query {
            AuthQuery::GetCredentialStatus {} => AuthReply::Status(auth.status()?),
            AuthQuery::GetLogin { login_id } => AuthReply::Login(auth.login(login_id)?),
            AuthQuery::GetAuthOperation { operation_id } => {
                AuthReply::Operation(auth.operation(operation_id)?)
            }
            AuthQuery::ListAuthOperations {} => AuthReply::Operations {
                operations: auth.operations()?,
            },
            AuthQuery::GetProjectDiscordCredential { project } => {
                let root = self.project_root(project)?;
                AuthReply::ProjectDiscordCredential(
                    auth.project_discord_credential(project, &root)?,
                )
            }
            // The only auth query that asks who reads it.
            AuthQuery::GetCloudCredential { provider } => {
                AuthReply::CloudCredential(auth.cloud_credential(*provider, verified)?)
            }
        }))
    }
}

impl CommandHost {
    pub(in crate::ingress) fn auth_command_access(
        command: &AuthCommand,
    ) -> crate::bootstrap::restart::CommandAccess {
        use crate::bootstrap::restart::CommandAccess;
        match command {
            AuthCommand::SubmitLoginInput(_) => CommandAccess::ExistingInput,
            AuthCommand::CancelLogin(_) => CommandAccess::Stop,
            AuthCommand::RefreshCredentials(_)
            | AuthCommand::SaveApiKey(_)
            | AuthCommand::DeleteCredential(_)
            | AuthCommand::StartLogin(_)
            | AuthCommand::StoreProjectDiscordToken(_)
            | AuthCommand::RemoveProjectDiscordToken(_)
            | AuthCommand::RefreshProjectDiscordCredential(_)
            | AuthCommand::StoreCloudToken(_)
            | AuthCommand::RemoveCloudToken(_)
            | AuthCommand::RefreshCloudCredential(_) => CommandAccess::NewWork,
        }
    }
}
