//! What the account behind a saved Codex provider is offered, read from the model list the
//! provider already reports: the Daybreak programs, per program. It is the second reader of
//! the one `fetch_provider_models` path (the same command, operation table and result read as
//! the Fetch models panel), so a request for it is the core's catalog cache joining the flight
//! the panel may have started.
//!
//! A read is kept per profile, apart from the modal: closing the settings or reconnecting
//! drops none. Each read remembers the saved connection and the credential fingerprint it was
//! asked with. It is shown, and nothing is asked, while both are still the current ones;
//! otherwise it is replaced by a new read. While the credential is not settled (the status is
//! being read again) nothing is asked and nothing old is shown. A reply is written into the
//! read of its operation, whatever is current; whether it is shown is decided only by that
//! comparison. So the reads asked are the changes of (connection, credential) while the card
//! is shown, counting the first, plus each Retry.
//! Nothing here changes what a run sends.
use super::auth_controller::CredentialNow;
use super::provider_policy::FetchTarget;
use super::*;
use crate::theme::text::{medium, muted};
use crate::theme::widgets::{accessible, soft_frame, spinner};
use workbench_protocol::namespaces::auth::CredentialFingerprint;
use workbench_protocol::namespaces::settings::{
    AccountCapabilities, CapabilityState, FetchProviderModels, ProviderModelCandidates,
};

pub(super) enum ProbePhase {
    Running,
    Failed(String),
    Ready(Option<AccountCapabilities>),
}

pub(super) struct AccountProbe {
    target: FetchTarget,
    /// The credential the read was asked with.
    credential: Option<CredentialFingerprint>,
    operation: OperationId,
    phase: ProbePhase,
}

impl AccountProbe {
    fn follows(&self, view: &ProviderView, credential: Option<CredentialFingerprint>) -> bool {
        self.target.matches(view) && self.credential == credential
    }
}

/// The reads of the accounts, by profile name.
pub(super) type AccountProbes = BTreeMap<String, AccountProbe>;

fn state_label(state: CapabilityState) -> &'static str {
    match state {
        CapabilityState::Supported => "Available",
        CapabilityState::Unsupported => "Not offered",
        CapabilityState::Unknown => "Unknown",
    }
}

impl SettingsFeature {
    /// Asks for the account's model list unless a read was asked for the current connection and
    /// credential already (running, answered or failed alike), or the credential is not settled.
    /// Called by whatever shows the account of a saved Codex provider, drawn or not.
    pub(super) fn request_account_capabilities(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        revision: &SettingsRevision,
        view: &ProviderView,
    ) {
        let CredentialNow::Settled(credential) =
            self.auth.credential_of(&view.name, &view.credential)
        else {
            return;
        };
        if self
            .accounts
            .get(&view.name)
            .is_some_and(|probe| probe.follows(view, credential))
        {
            return;
        }
        self.start_account_probe(ctx, revision, view, credential);
    }

    /// The read to show for `view`: the one asked for the current connection and credential.
    fn current_account(&self, view: &ProviderView) -> Option<&AccountProbe> {
        let CredentialNow::Settled(credential) =
            self.auth.credential_of(&view.name, &view.credential)
        else {
            return None;
        };
        self.accounts
            .get(&view.name)
            .filter(|probe| probe.follows(view, credential))
    }

    fn start_account_probe(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        revision: &SettingsRevision,
        view: &ProviderView,
        credential: Option<CredentialFingerprint>,
    ) {
        let operation_id = new_operation();
        self.accounts.insert(
            view.name.clone(),
            AccountProbe {
                target: FetchTarget::of(view),
                credential,
                operation: operation_id.clone(),
                phase: ProbePhase::Running,
            },
        );
        self.send(
            ctx,
            SettingsCommand::FetchProviderModels(FetchProviderModels {
                operation_id,
                expected_revision: revision.clone(),
                provider: view.name.clone(),
            }),
        );
    }

    /// The read whose operation is `id`, if it was not replaced since.
    fn account_of(&mut self, id: &OperationId) -> Option<&mut AccountProbe> {
        self.accounts
            .values_mut()
            .find(|probe| &probe.operation == id)
    }

    /// The operation `id` ended. Returns whether it was a read of an account.
    pub(super) fn account_ended(
        &mut self,
        id: &OperationId,
        state: &OperationState,
        message: Option<&str>,
    ) -> bool {
        let phase = match state {
            OperationState::Pending => None,
            OperationState::Ready => None,
            OperationState::Failed {
                code: ErrorCode::StaleRevision,
            } => Some(ProbePhase::Failed(
                "The settings changed while reading. Retry.".into(),
            )),
            OperationState::Failed { .. } => Some(ProbePhase::Failed(
                message
                    .unwrap_or("The core could not read the account's models.")
                    .to_owned(),
            )),
            OperationState::Cancelled { .. } => Some(ProbePhase::Failed(
                "The read did not run (the core is restarting).".into(),
            )),
        };
        let Some(probe) = self.account_of(id) else {
            return false;
        };
        if let Some(phase) = phase {
            probe.phase = phase;
        } else if matches!(state, OperationState::Ready) {
            self.read_models.push(id.clone());
        }
        true
    }

    /// The reply to the read of what the account's operation found.
    pub(super) fn account_read(
        &mut self,
        id: &OperationId,
        found: &Result<ProviderModelCandidates, String>,
    ) -> bool {
        let Some(probe) = self.account_of(id) else {
            return false;
        };
        probe.phase = match found {
            Ok(found) => ProbePhase::Ready(found.account),
            Err(reason) => ProbePhase::Failed(reason.clone()),
        };
        true
    }

    /// The operation `id` has no result to read (lost, or never reached the core).
    pub(super) fn account_lost(&mut self, id: &OperationId, reason: &str) -> bool {
        let Some(probe) = self.account_of(id) else {
            return false;
        };
        probe.phase = ProbePhase::Failed(reason.to_owned());
        true
    }

    /// A reconnect: what was running will not be answered.
    pub(super) fn account_reset(&mut self) {
        for probe in self.accounts.values_mut() {
            if matches!(probe.phase, ProbePhase::Running) {
                probe.phase =
                    ProbePhase::Failed("The connection to the core was reset. Retry.".into());
            }
        }
    }

    /// The Daybreak lines under the Account card of a saved Codex provider.
    pub(super) fn account_capabilities_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        revision: &SettingsRevision,
        view: &ProviderView,
    ) {
        self.request_account_capabilities(ctx, revision, view);
        let mut retry = false;
        let probe = self.current_account(view);
        soft_frame(palette().SURFACE_RAISED)
            .stroke(egui::Stroke::new(1.0, palette().BORDER))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(medium("Daybreak access"));
                match probe.map(|probe| &probe.phase) {
                    None => {
                        ui.horizontal(|ui| {
                            spinner(ui);
                            ui.label(muted("Checking the sign-in\u{2026}"));
                        });
                    }
                    Some(ProbePhase::Running) => {
                        ui.horizontal(|ui| {
                            spinner(ui);
                            ui.label(muted("Reading the account's models\u{2026}"));
                        });
                    }
                    Some(ProbePhase::Failed(reason)) => {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!(
                                    "Daybreak access could not be read: {reason}"
                                ))
                                .color(palette().WARNING_FG),
                            )
                            .wrap(),
                        );
                        let button = ui.button("Retry");
                        accessible(&button, "Retry reading Daybreak access");
                        retry = button.clicked();
                    }
                    Some(ProbePhase::Ready(account)) => {
                        let (blue, red) = account.map_or(
                            (CapabilityState::Unknown, CapabilityState::Unknown),
                            |account| (account.daybreak_blue, account.daybreak_red),
                        );
                        ui.label(format!("Daybreak Blue: {}", state_label(blue)));
                        ui.label(format!("Daybreak Red: {}", state_label(red)));
                        ui.add(
                            egui::Label::new(muted(
                                "From the account's model list. Each model can differ.",
                            ))
                            .wrap(),
                        );
                    }
                }
            });
        if retry
            && let CredentialNow::Settled(credential) =
                self.auth.credential_of(&view.name, &view.credential)
        {
            self.start_account_probe(ctx, revision, view, credential);
        }
    }
}
