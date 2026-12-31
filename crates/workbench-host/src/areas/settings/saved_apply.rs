//! Saves of the user configuration that the running core follows at once (#1750): written, read
//! back and applied in one operation under the writer, held from before the write to the end of
//! the reload (as `resident_limit.rs`). A failure carries the written revision only if this
//! operation wrote the file.
use workbench_protocol::namespaces::settings::{SettingsCommand, SettingsRevision};

use super::{
    Done, Failure, Inner, bindings, sanitize,
    store::{self, SaveError},
};
use workbench_protocol::ids::OperationId;

impl Inner {
    /// Writes what `command` saves, reads the file back and applies it to the running core.
    /// The writer is held from before the write to the end of the reload, in the async scope
    /// (a dropped task keeps nothing locked beyond what a blocking step still holds).
    pub(super) async fn save_and_apply(
        &self,
        command: SettingsCommand,
        verified: Option<crate::issue_submission::VerifiedLocal>,
    ) -> Result<Done, (Failure, Option<SettingsRevision>)> {
        let _writer = self.writer.clone().lock_owned().await;
        let (expected, saved, message) = self
            .write_saved(command, verified)
            .await
            .map_err(|failure| (failure, None))?;
        self.apply_written(&expected, saved, message).await
    }

    /// One applying command's write; the caller holds the writer. Nothing is applied here.
    async fn write_saved(
        &self,
        command: SettingsCommand,
        verified: Option<crate::issue_submission::VerifiedLocal>,
    ) -> Result<(SettingsRevision, store::Saved, Option<String>), Failure> {
        let store = self.store.clone();
        match command {
            SettingsCommand::SaveDocument(save) => {
                let expected = save.expected_revision.clone();
                let revision = Self::blocking(move || {
                    store.save_document(&save.expected_revision, &save.text, verified.as_ref())
                })
                .await?
                .map_err(Failure::from)?;
                Ok((expected, changed(revision), None))
            }
            SettingsCommand::SaveProvider(save) => self.write_provider(*save).await,
            SettingsCommand::SaveProviderRequestLimit(save) => {
                let expected = save.expected_revision.clone();
                let saved = Self::blocking(move || {
                    store.save_request_limit(
                        &save.expected_revision,
                        &save.name,
                        save.max_concurrent_requests,
                    )
                })
                .await?
                .map_err(Failure::from)?;
                Ok((expected, saved, None))
            }
            SettingsCommand::DeleteProvider(delete) => {
                let expected = delete.expected_revision.clone();
                let revision = Self::blocking(move || {
                    store.delete_provider(&delete.expected_revision, &delete.name)
                })
                .await?
                .map_err(Failure::from)?;
                Ok((expected, changed(revision), None))
            }
            SettingsCommand::SaveRouting(save) => {
                let expected = save.expected_revision.clone();
                let revision = self
                    .write_binding_edit(
                        &expected,
                        verified,
                        vec![save.profile.clone()],
                        move |text| bindings::save_routing_text(text, &save),
                    )
                    .await?;
                Ok((expected, changed(revision), None))
            }
            SettingsCommand::DeleteRoute(delete) => {
                let expected = delete.expected_revision.clone();
                let revision = self
                    .write_binding_edit(
                        &expected,
                        verified,
                        vec![delete.profile.clone()],
                        move |text| bindings::delete_route_text(text, &delete),
                    )
                    .await?;
                Ok((expected, changed(revision), None))
            }
            SettingsCommand::AddGeneratedRoutes(add) => {
                let prepared = self.prepared_routes(&add.prepare_id)?;
                let expected = add.expected_revision.clone();
                let revision = Self::blocking(move || {
                    store.add_generated_routes(&prepared, &add, verified.as_ref())
                })
                .await?
                .map_err(Failure::from)?;
                Ok((expected, changed(revision), None))
            }
            SettingsCommand::SaveRoleBinding(save) => {
                let expected = save.expected_revision.clone();
                let revision = self
                    .write_binding_edit(
                        &expected,
                        verified,
                        vec![save.profile.clone()],
                        move |text| bindings::save_role_text(text, &save),
                    )
                    .await?;
                Ok((expected, changed(revision), None))
            }
            SettingsCommand::CreateRoleProfile(create) => {
                let expected = create.expected_revision.clone();
                let revision = self
                    .write_binding_edit(
                        &expected,
                        verified,
                        vec![create.name.trim().to_owned()],
                        move |text| bindings::create_profile_text(text, &create),
                    )
                    .await?;
                Ok((expected, changed(revision), None))
            }
            SettingsCommand::DeleteRoleProfile(delete) => {
                let expected = delete.expected_revision.clone();
                let revision = self
                    .write_binding_edit(
                        &expected,
                        verified,
                        vec![delete.name.clone()],
                        move |text| bindings::delete_profile_text(text, &delete),
                    )
                    .await?;
                Ok((expected, changed(revision), None))
            }
            _ => unreachable!("only applying saves are routed here"),
        }
    }

    /// The write of a provider save, under the writer lock the caller holds.
    async fn write_provider(
        &self,
        mut save: workbench_protocol::namespaces::settings::SaveProvider,
    ) -> Result<(SettingsRevision, store::Saved, Option<String>), Failure> {
        let store = self.store.clone();
        let expected = save.expected_revision.clone();
        // A sign-in made before the provider was saved is judged before anything is
        // written, and made permanent after the provider is: a save that is refused or
        // fails writes no sign-in, and a sign-in that cannot be kept leaves the provider
        // saved and signed out.
        let sign_in: Option<OperationId> = save.sign_in.clone();
        let name = save.provider.name().to_owned();
        if sign_in.is_some() {
            // The keychain is not used for this provider: the account the form leaves
            // empty is the name.
            save.provider = super::with_empty_account_named(save.provider, &name);
        }
        self.check_rename_keeps_the_sign_in(&save).await?;
        let checked = match &sign_in {
            Some(login_id) => Some(self.check_sign_in(&save, login_id).await?),
            None => None,
        };
        #[cfg(test)]
        if let Some(hook) = self.after_check_sign_in.lock().unwrap().take() {
            hook();
        }
        // Where the core picked the account of the sign-in, the provider names that one,
        // whatever the form held.
        if let Some(account) = checked.as_ref().and_then(|c| c.account.as_deref()) {
            save.provider = super::with_codex_account(save.provider, account);
        }
        // Only what is cached is read: a save never waits for the network. Without it the
        // provider is saved and no route is looked at.
        let catalog = catalog::ModelCatalog::load_cached(&store.dir().join("catalog"))
            .await
            .ok()
            .map(std::sync::Arc::new);
        let operation_id = save.operation_id.clone();
        let mut saved = if save.api_key.is_some() || save.management_key.is_some() {
            self.save_provider_with_keys(save, catalog).await?
        } else {
            Self::blocking(move || {
                store.save_provider(
                    &save.expected_revision,
                    save.original_name.as_deref(),
                    &save.provider,
                    catalog.as_deref(),
                )
            })
            .await?
            .map_err(Failure::from)?
        };
        if let Some(routes) = saved.route_append.take() {
            self.keep_route_append(operation_id, routes);
        }
        let message = match sign_in.as_ref().zip(checked) {
            Some((login_id, checked)) => self.keep_sign_in(login_id, &name, checked).await,
            None => None,
        };
        Ok((expected, saved, message))
    }

    /// One edit of the text of the file by a Routing, Agent roles or role profile command. It
    /// takes the checks of every settings save and adds none: the revision, the restart
    /// targets and the strict load of the layered result. The caller holds the writer lock.
    async fn write_binding_edit(
        &self,
        expected: &SettingsRevision,
        verified: Option<crate::issue_submission::VerifiedLocal>,
        guarded_profiles: Vec<String>,
        edit: impl FnOnce(&str) -> Result<String, SaveError> + Send + 'static,
    ) -> Result<SettingsRevision, Failure> {
        let store = self.store.clone();
        let quoted = expected.clone();
        Self::blocking(move || {
            store.save_edited(
                &quoted,
                verified.as_ref(),
                |text, _| {
                    store.refuse_included_profiles(text, &guarded_profiles)?;
                    edit(text)
                },
                |_| Ok(()),
            )
        })
        .await?
        .map_err(Failure::from)
    }

    /// The caller holds the writer and has just written `saved` over `expected`: reads the file
    /// back, then applies it unless the models are unchanged and the written file is already
    /// what the runs use.
    pub(super) async fn apply_written(
        &self,
        expected: &SettingsRevision,
        saved: store::Saved,
        message: Option<String>,
    ) -> Result<Done, (Failure, Option<SettingsRevision>)> {
        let written = saved.revision.clone();
        let wrote = &written != expected;
        // The fixed note (`SIGN_IN_NOT_SAVED`) first, the bound after: a failure reason of
        // `MAX_MESSAGE_BYTES` cannot cut the note off. `apply_failure` keeps the reason alone.
        let told = |failure: Failure| match &message {
            Some(note) => Failure {
                message: sanitize(&format!("{note} {}", failure.message)),
                ..failure
            },
            None => failure,
        };
        let unread = |failure: Failure| -> Result<Done, (Failure, Option<SettingsRevision>)> {
            if wrote {
                self.set_applied(None, Some(failure.message.clone()));
            }
            Err((told(failure), wrote.then(|| written.clone())))
        };
        let advance = saved
            .models_unchanged
            .then(|| (expected.clone(), written.clone()));
        if let Err(failure) = self.reread_applying(advance).await {
            return unread(failure);
        }
        let (shown, applied) = {
            let state = super::lock(&self.state);
            (
                state.snapshot.revision == written,
                state.snapshot.applied_revision.as_ref() == Some(&written),
            )
        };
        if !shown {
            // Another process wrote between this write and the read.
            return unread(Failure::from(SaveError::Stale));
        }
        if saved.models_unchanged && applied {
            return Ok(Done {
                revision: Some(written),
                message,
            });
        }
        // A hook failure marks the applied state unknown, whatever was written (`reload_revision`).
        self.reload_revision(written.clone())
            .await
            .map(|done| Done {
                message: message.clone().or(done.message),
                ..done
            })
            .map_err(|failure| (told(failure), wrote.then_some(written)))
    }
}

/// A write whose models are not known to be unchanged.
fn changed(revision: SettingsRevision) -> store::Saved {
    store::Saved {
        revision,
        models_unchanged: false,
        route_append: None,
    }
}
