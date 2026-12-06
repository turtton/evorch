//! The Discord token operations of a project: store, remove and look at the bot token in the OS
//! keyring (ADR 0047 §5, D-10).
//!
//! They are auth operations like saving a provider's key, with three differences that matter:
//!
//! * only a live verified local human may start one, and the proof travels with the work so the
//!   keyring is not touched after the connection went (the editor checks it again right before
//!   the side effect);
//! * the token is checked with Discord and compared with the binding's bot before anything is
//!   stored ([`crate::discord::editor`]), and it goes to the keyring only;
//! * no lock is held while the keyring or Discord is waited for.
//!
//! The value is never in the digest that tells a repeated request from a new one, in the
//! operation, in an event or in a message: the same operation id with another value is the same
//! request and does not run again.

use std::path::{Path, PathBuf};

use sandbox::Secret;
use workbench_protocol::{
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    ids::ProjectId,
    namespaces::auth::{AuthCommand, AuthEvent, AuthOperationKind, ProjectDiscordCredential},
};

use super::{AuthArea, Failure, HostCommandPermit, Inner, Submitted, Work, digest_of, error};
use crate::discord::editor::DiscordEditor;
use crate::issue_submission::VerifiedLocal;

fn sorted(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names.dedup();
    names
}

pub(super) enum DiscordWork {
    Store {
        project: ProjectId,
        root: PathBuf,
        value: Secret,
        account: String,
        shared_with: Vec<String>,
        proof: VerifiedLocal,
    },
    Remove {
        project: ProjectId,
        root: PathBuf,
        account: String,
        shared_with: Vec<String>,
        proof: VerifiedLocal,
    },
    Refresh {
        project: ProjectId,
        root: PathBuf,
        proof: VerifiedLocal,
    },
}

impl AuthArea {
    /// Accept a Discord token command of the project at `root`, which the caller resolved from a
    /// registered project id.
    ///
    /// # Errors
    /// `PermissionDenied` without a live verified local human, `UnsupportedCapability` in a core
    /// without the Discord editor, and the refusals of any auth command.
    pub(crate) fn submit_project_discord(
        &self,
        command: AuthCommand,
        root: PathBuf,
        verified: Option<VerifiedLocal>,
        accepted: Option<HostCommandPermit>,
    ) -> Result<Submitted, WorkbenchError> {
        let inner = self.inner()?;
        let proof = verified.filter(VerifiedLocal::is_live).ok_or_else(|| {
            error(
                ErrorCode::PermissionDenied,
                "the Discord bot token needs a verified local human",
                RetryAdvice::Never,
            )
        })?;
        if inner.discord_editor.get().is_none() {
            return Err(error(
                ErrorCode::UnsupportedCapability,
                "this core cannot store a Discord bot token",
                RetryAdvice::Never,
            ));
        }
        match command {
            AuthCommand::StoreProjectDiscordToken(store) => {
                let shared = sorted(store.shared_with);
                let mut digest = vec![
                    b"store_project_discord_token".as_slice(),
                    store.project.as_str().as_bytes(),
                    store.account.as_bytes(),
                ];
                digest.extend(shared.iter().map(String::as_bytes));
                inner.start_operation(
                    store.operation_id,
                    AuthOperationKind::StoreDiscordToken,
                    Some(store.project.as_str().to_owned()),
                    digest_of(&digest),
                    accepted,
                    Work::Discord(DiscordWork::Store {
                        root,
                        value: Secret::from(store.value.expose().to_owned()),
                        account: store.account,
                        shared_with: shared,
                        project: store.project,
                        proof,
                    }),
                )
            }
            AuthCommand::RemoveProjectDiscordToken(remove) => {
                let shared = sorted(remove.shared_with);
                let mut digest = vec![
                    b"remove_project_discord_token".as_slice(),
                    remove.project.as_str().as_bytes(),
                    remove.account.as_bytes(),
                ];
                digest.extend(shared.iter().map(String::as_bytes));
                inner.start_operation(
                    remove.operation_id,
                    AuthOperationKind::RemoveDiscordToken,
                    Some(remove.project.as_str().to_owned()),
                    digest_of(&digest),
                    accepted,
                    Work::Discord(DiscordWork::Remove {
                        root,
                        account: remove.account,
                        shared_with: shared,
                        project: remove.project,
                        proof,
                    }),
                )
            }
            AuthCommand::RefreshProjectDiscordCredential(refresh) => inner.start_operation(
                refresh.operation_id,
                AuthOperationKind::RefreshDiscordCredential,
                Some(refresh.project.as_str().to_owned()),
                digest_of(&[
                    b"refresh_project_discord_credential",
                    refresh.project.as_str().as_bytes(),
                ]),
                accepted,
                Work::Discord(DiscordWork::Refresh {
                    root,
                    project: refresh.project,
                    proof,
                }),
            ),
            _ => Err(error(
                ErrorCode::InvalidRequest,
                "this is not a Discord token command",
                RetryAdvice::Never,
            )),
        }
    }

    /// What the core knows of the bot token of the project at `root`. It never reads the
    /// keyring: a state nobody asked for is `unchecked`.
    ///
    /// # Errors
    /// `UnsupportedCapability` in a core without the Discord editor, `StorageUnavailable` when
    /// the configuration cannot be read.
    pub fn project_discord_credential(
        &self,
        project: &ProjectId,
        root: &Path,
    ) -> Result<ProjectDiscordCredential, WorkbenchError> {
        let editor = self
            .inner()?
            .discord_editor
            .get()
            .ok_or_else(|| {
                error(
                    ErrorCode::UnsupportedCapability,
                    "this core cannot store a Discord bot token",
                    RetryAdvice::Never,
                )
            })?
            .clone();
        let target = editor.target(root).map_err(|failure| {
            error(
                failure.code(),
                failure.message(),
                RetryAdvice::UserActionRequired,
            )
        })?;
        Ok(ProjectDiscordCredential {
            project: project.clone(),
            account: target.account.clone(),
            state: editor.state(&target),
        })
    }
}

impl Inner {
    fn editor(&self) -> Result<std::sync::Arc<DiscordEditor>, Failure> {
        self.discord_editor.get().cloned().ok_or(Failure {
            code: ErrorCode::UnsupportedCapability,
            message: "this core cannot store a Discord bot token",
        })
    }

    pub(super) async fn execute_discord(&self, work: DiscordWork) -> Result<(), Failure> {
        let editor = self.editor()?;
        let (project, outcome) = match work {
            DiscordWork::Store {
                project,
                root,
                value,
                account,
                shared_with,
                proof,
            } => (
                project,
                editor
                    .store(&root, value, &account, &shared_with, &proof)
                    .await,
            ),
            DiscordWork::Remove {
                project,
                root,
                account,
                shared_with,
                proof,
            } => (
                project,
                editor.remove(&root, &account, &shared_with, &proof).await,
            ),
            DiscordWork::Refresh {
                project,
                root,
                proof,
            } => (project, editor.refresh(&root, &proof).await),
        };
        // What the core knows may have changed whether or not the operation did what it was
        // asked, so the client reads it again either way.
        self.publish(AuthEvent::ProjectDiscordCredentialChanged { project });
        outcome.map_err(|failure| Failure {
            code: failure.code(),
            message: failure.message(),
        })
    }
}
