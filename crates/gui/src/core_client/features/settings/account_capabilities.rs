//! What the account behind a saved Codex provider is offered, read from the model list the
//! provider already reports: the Daybreak programs, per program. It is the second reader of
//! the one `fetch_provider_models` path (the same command, operation table and result read as
//! the Fetch models panel), so a request for it is the core's catalog cache joining the flight
//! the panel may have started.
//!
//! One read per saved connection and sign-in: drawing the card never asks again, a failure is
//! asked again only by Retry or after the connection or the sign-in changed, and the answer to
//! an earlier connection or sign-in (made here or by another client) is dropped on arrival.
//! Nothing here changes what a run sends.
use super::provider_policy::FetchTarget;
use super::*;
use crate::theme::text::{medium, muted};
use crate::theme::widgets::{accessible, soft_frame, spinner};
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
    profile: String,
    /// Changes when the credential of the provider changed: a sign-in, key or deletion that
    /// ended here, or a new credential status from the core (another client's sign-in).
    sign_in: u64,
    operation: OperationId,
    phase: ProbePhase,
}

impl AccountProbe {
    fn follows(&self, view: &ProviderView, sign_in: u64) -> bool {
        self.target.matches(view) && self.sign_in == sign_in
    }
}

fn state_label(state: CapabilityState) -> &'static str {
    match state {
        CapabilityState::Supported => "Available",
        CapabilityState::Unsupported => "Not offered",
        CapabilityState::Unknown => "Unknown",
    }
}

impl SettingsFeature {
    /// Asks for the account's model list unless it was asked for this connection and sign-in
    /// already (running, answered or failed alike). Called by whatever shows the account of a
    /// saved Codex provider, drawn or not.
    pub(super) fn request_account_capabilities(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        revision: &SettingsRevision,
        view: &ProviderView,
    ) {
        let sign_in = self.auth.sign_in_epoch(&view.name);
        if self
            .account
            .as_ref()
            .is_some_and(|probe| probe.follows(view, sign_in))
        {
            return;
        }
        self.start_account_probe(ctx, revision, view, sign_in);
    }

    fn start_account_probe(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        revision: &SettingsRevision,
        view: &ProviderView,
        sign_in: u64,
    ) {
        let operation_id = new_operation();
        self.account = Some(AccountProbe {
            target: FetchTarget::of(view),
            profile: view.name.clone(),
            sign_in,
            operation: operation_id.clone(),
            phase: ProbePhase::Running,
        });
        self.send(
            ctx,
            SettingsCommand::FetchProviderModels(FetchProviderModels {
                operation_id,
                expected_revision: revision.clone(),
                provider: view.name.clone(),
            }),
        );
    }

    /// The account's probe when `id` is its read and the credential has not changed since.
    /// A read that outlived a sign-in (here or in another client) is consumed by
    /// `account_stale` instead, and the next request starts a new one.
    fn account_of(&mut self, id: &OperationId) -> Option<&mut AccountProbe> {
        let epoch = self
            .account
            .as_ref()
            .map(|probe| self.auth.sign_in_epoch(&probe.profile));
        self.account
            .as_mut()
            .filter(|probe| &probe.operation == id && Some(probe.sign_in) == epoch)
    }

    fn account_stale(&self, id: &OperationId) -> bool {
        self.account.as_ref().is_some_and(|probe| {
            &probe.operation == id && probe.sign_in != self.auth.sign_in_epoch(&probe.profile)
        })
    }

    /// The operation `id` ended. Returns whether it was the account's read.
    pub(super) fn account_ended(
        &mut self,
        id: &OperationId,
        state: &OperationState,
        message: Option<&str>,
    ) -> bool {
        if self.account_of(id).is_none() {
            return self.account_stale(id);
        }
        let phase = match state {
            OperationState::Pending => return true,
            OperationState::Ready => {
                self.read_models.push(id.clone());
                return true;
            }
            OperationState::Failed {
                code: ErrorCode::StaleRevision,
            } => ProbePhase::Failed("The settings changed while reading. Retry.".into()),
            OperationState::Failed { .. } => ProbePhase::Failed(
                message
                    .unwrap_or("The core could not read the account's models.")
                    .to_owned(),
            ),
            OperationState::Cancelled { .. } => {
                ProbePhase::Failed("The read did not run (the core is restarting).".into())
            }
        };
        if let Some(probe) = self.account_of(id) {
            probe.phase = phase;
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
            return self.account_stale(id);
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
            return self.account_stale(id);
        };
        probe.phase = ProbePhase::Failed(reason.to_owned());
        true
    }

    /// The settings closed. A failed read outlives them: the same connection and sign-in
    /// ask again only by Retry, not by opening the settings again.
    pub(super) fn account_closed(&mut self) {
        if self
            .account
            .as_ref()
            .is_some_and(|probe| !matches!(probe.phase, ProbePhase::Failed(_)))
        {
            self.account = None;
        }
    }

    /// A reconnect: what was running will not be answered.
    pub(super) fn account_reset(&mut self) {
        if let Some(probe) = &mut self.account
            && matches!(probe.phase, ProbePhase::Running)
        {
            probe.phase = ProbePhase::Failed("The connection to the core was reset. Retry.".into());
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
        let Some(probe) = &self.account else { return };
        soft_frame(palette().SURFACE_RAISED)
            .stroke(egui::Stroke::new(1.0, palette().BORDER))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(medium("Daybreak access"));
                match &probe.phase {
                    ProbePhase::Running => {
                        ui.horizontal(|ui| {
                            spinner(ui);
                            ui.label(muted("Reading the account's models\u{2026}"));
                        });
                    }
                    ProbePhase::Failed(reason) => {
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
                    ProbePhase::Ready(account) => {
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
        if retry {
            let sign_in = self.auth.sign_in_epoch(&view.name);
            self.start_account_probe(ctx, revision, view, sign_in);
        }
    }
}
