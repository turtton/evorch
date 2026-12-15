//! Fetch models: the panel above the models table that lists what the provider offers, and the
//! state of the fetch behind it. A fetch asks the core, by provider name, for the models of the
//! provider as it is saved; nothing is changed by it. The user picks ids and adds them to the
//! form, and they are saved with the provider like any other edit.
use super::provider_form::ExcludeChoices;
use super::provider_policy::FetchTarget;
use super::*;
use crate::theme::text::{medium, muted};
use crate::theme::widgets::{accessible, spinner};
use egui::{Align, Layout};
use std::collections::BTreeSet;
use workbench_protocol::namespaces::settings::{FetchProviderModels, ProviderModelCandidates};

pub(super) enum FetchPhase {
    /// Asked; the core is waiting for the provider, or the result is being read.
    Running,
    /// This kind of provider has no model list: ids are typed by hand.
    Unsupported,
    Failed(String),
    Found {
        found: ProviderModelCandidates,
        picked: BTreeSet<String>,
        filter: String,
    },
}

pub(super) struct Fetch {
    pub target: FetchTarget,
    pub operation: OperationId,
    pub phase: FetchPhase,
}

impl SettingsFeature {
    pub(super) fn start_fetch(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        revision: &SettingsRevision,
        provider: &ProviderView,
    ) {
        let operation_id = new_operation();
        self.fetch = Some(Fetch {
            target: FetchTarget::of(provider),
            operation: operation_id.clone(),
            phase: FetchPhase::Running,
        });
        self.send(
            ctx,
            SettingsCommand::FetchProviderModels(FetchProviderModels {
                sign_in: None,
                draft: None,
                operation_id,
                expected_revision: revision.clone(),
                provider: provider.name.clone(),
            }),
        );
    }

    /// Asks for the models of the form's provider before it is saved, with the key typed for it.
    pub(super) fn start_draft_fetch(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        revision: &SettingsRevision,
    ) {
        if let Some(form) = self
            .form
            .as_ref()
            .filter(|form| form.kind.draft_sign_in().is_some())
        {
            // The sign-in the core keeps for the form lists them; no key and no address is sent.
            if let Some(sign_in) = form.signed_in.clone() {
                let target = FetchTarget::of_draft(form);
                let provider = form.name.trim().to_owned();
                let operation_id = new_operation();
                self.fetch = Some(Fetch {
                    target,
                    operation: operation_id.clone(),
                    phase: FetchPhase::Running,
                });
                self.send(
                    ctx,
                    SettingsCommand::FetchProviderModels(FetchProviderModels {
                        sign_in: Some(sign_in),
                        draft: None,
                        operation_id,
                        expected_revision: revision.clone(),
                        provider,
                    }),
                );
            }
            return;
        }
        let Some((target, draft)) = self
            .form
            .as_ref()
            .and_then(|form| Some((FetchTarget::of_draft(form), form.draft_fetch()?)))
        else {
            return;
        };
        let operation_id = new_operation();
        self.fetch = Some(Fetch {
            target,
            operation: operation_id.clone(),
            phase: FetchPhase::Running,
        });
        self.send(
            ctx,
            SettingsCommand::FetchProviderModels(FetchProviderModels {
                sign_in: None,
                operation_id,
                expected_revision: revision.clone(),
                provider: draft.input.name().to_owned(),
                draft: Some(draft),
            }),
        );
    }

    /// The fetch `id`, unless it asked about a form that is not the open one as it is now: a
    /// result for another key, address or form is dropped, not shown.
    fn fetch_of(&mut self, id: &OperationId) -> Option<&mut Fetch> {
        let current = self
            .fetch
            .as_ref()
            .filter(|fetch| &fetch.operation == id)
            .is_none_or(|fetch| match (&fetch.target, &self.form) {
                (FetchTarget::Draft(_), Some(form)) => fetch.target.matches_form(form),
                (FetchTarget::Draft(_), None) => false,
                (FetchTarget::Saved { .. }, _) => true,
            });
        if !current {
            self.fetch = None;
        }
        self.fetch.as_mut().filter(|fetch| &fetch.operation == id)
    }

    /// The operation of the fetch `id` ended: its result is read, or the reason is shown.
    pub(super) fn fetch_ended(
        &mut self,
        id: &OperationId,
        state: OperationState,
        message: Option<String>,
    ) {
        if self.account_ended(id, &state, message.as_deref()) {
            return;
        }
        let ready = matches!(state, OperationState::Ready);
        let phase = match state {
            OperationState::Pending => return,
            OperationState::Ready => None,
            OperationState::Failed {
                code: ErrorCode::UnsupportedCapability,
            } => Some(FetchPhase::Unsupported),
            OperationState::Failed {
                code: ErrorCode::StaleRevision,
            } => Some(FetchPhase::Failed(
                "The settings changed while fetching. Fetch again.".into(),
            )),
            OperationState::Failed { .. } => {
                Some(FetchPhase::Failed(message.unwrap_or_else(|| {
                    "The core could not fetch the models.".into()
                })))
            }
            OperationState::Cancelled { .. } => Some(FetchPhase::Failed(
                "The fetch did not run (the core is restarting).".into(),
            )),
        };
        let Some(fetch) = self.fetch_of(id) else {
            return;
        };
        if let Some(phase) = phase {
            fetch.phase = phase;
        }
        if ready {
            self.read_models.push(id.clone());
        }
    }

    /// The reply to the read of what fetch `id` found.
    pub(super) fn fetch_read(
        &mut self,
        id: &OperationId,
        found: Result<ProviderModelCandidates, String>,
    ) {
        if self.account_read(id, &found) {
            return;
        }
        let Some(fetch) = self.fetch_of(id) else {
            return;
        };
        fetch.phase = match found {
            Ok(found) => FetchPhase::Found {
                found,
                picked: BTreeSet::new(),
                filter: String::new(),
            },
            Err(reason) => FetchPhase::Failed(reason),
        };
    }

    /// The fetch of operation `id` has no result to show (it was lost, or never reached the core).
    pub(super) fn fetch_lost(&mut self, id: &OperationId, reason: &str) {
        if self.account_lost(id, &reason.replace("Fetch again.", "Retry.")) {
            return;
        }
        if let Some(fetch) = self.fetch_of(id) {
            fetch.phase = FetchPhase::Failed(reason.to_owned());
        }
    }

    /// What the models header says on the right: the fetch button and how the last one went.
    pub(super) fn fetch_header(
        &self,
        ui: &mut egui::Ui,
        can_fetch: bool,
        show_result: bool,
        unavailable: &str,
    ) -> Option<ProviderAction> {
        let mut action = None;
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let button = ui.add_enabled(
                can_fetch,
                egui::Button::new(icons::with_icon(icons::CLOUD_ARROW_DOWN, "Fetch models")),
            );
            accessible(&button, "Fetch models");
            let button = if !can_fetch && !show_result {
                button.on_disabled_hover_text(unavailable)
            } else {
                button
            };
            if button.clicked() {
                action = Some(ProviderAction::FetchModels);
            }
            if show_result
                && let Some(Fetch {
                    phase: FetchPhase::Found { found, .. },
                    ..
                }) = &self.fetch
            {
                ui.label(muted(format!(
                    "Fetched \u{b7} {} available",
                    found.models.len()
                )));
            }
        });
        action
    }

    /// What the excluded models of the form can be picked from: what the fetch found, when its
    /// panel is shown for this provider (`shown`).
    pub(super) fn exclude_choices(&self, shown: bool, can_fetch: bool) -> ExcludeChoices<'_> {
        match self
            .fetch
            .as_ref()
            .filter(|_| shown)
            .map(|fetch| &fetch.phase)
        {
            Some(FetchPhase::Found { found, .. }) => ExcludeChoices::Fetched(found),
            Some(FetchPhase::Running) => ExcludeChoices::Fetching,
            Some(FetchPhase::Unsupported) => ExcludeChoices::Unlisted,
            Some(FetchPhase::Failed(_)) | None => ExcludeChoices::NotFetched { can_fetch },
        }
    }

    /// The authorized fetch results, over the models table. With a form the
    /// checked ids can be added to it; without one (a kind the form cannot write back) it only
    /// lists them, and `has` says which the provider already has.
    pub(super) fn fetch_panel(
        &mut self,
        ui: &mut egui::Ui,
        form: Option<&mut ProviderForm>,
        has: &dyn Fn(&str) -> bool,
        busy: bool,
    ) {
        let Some(fetch) = self.fetch.as_mut() else {
            return;
        };
        let mut close = false;
        egui::Frame::new()
            .fill(palette().UNREAD_SURFACE)
            .corner_radius(egui::CornerRadius::same(R_MD))
            .inner_margin(egui::Margin::same(SP_2 as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                match &mut fetch.phase {
                    FetchPhase::Running => {
                        ui.horizontal(|ui| {
                            spinner(ui);
                            ui.label("Fetching models\u{2026}");
                        });
                    }
                    FetchPhase::Unsupported => {
                        ui.add(
                            egui::Label::new(
                                "This kind of provider does not list its models. Add model IDs by hand below.",
                            )
                            .wrap(),
                        );
                        close = ui.button("Close").clicked();
                    }
                    FetchPhase::Failed(reason) => {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!(
                                    "Fetching models failed: {reason} You can still add model IDs by hand below."
                                ))
                                .color(palette().WARNING_FG),
                            )
                            .wrap(),
                        );
                        close = ui.button("Close").clicked();
                    }
                    FetchPhase::Found {
                        found,
                        picked,
                        filter,
                    } => close = found_panel(ui, form, (has, busy), found, picked, filter),
                }
            });
        if close {
            self.fetch = None;
        }
    }
}

/// The list of what was found with a filter, a check per id and the button that adds the checked
/// ones to the form. Returns whether to close the panel.
fn found_panel(
    ui: &mut egui::Ui,
    form: Option<&mut ProviderForm>,
    (has, busy): (&dyn Fn(&str) -> bool, bool),
    found: &ProviderModelCandidates,
    picked: &mut BTreeSet<String>,
    filter: &mut String,
) -> bool {
    let mut close = false;
    if found.models.is_empty() {
        ui.label(muted("No models were reported. Type a model id."));
    }
    ui.horizontal(|ui| {
        ui.label(medium(format!("{} models offered", found.models.len())));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            close = ui.button("Close").clicked();
            let edit = ui.add(
                egui::TextEdit::singleline(filter)
                    .hint_text("Filter")
                    .desired_width(140.0)
                    .background_color(palette().INPUT),
            );
            accessible(&edit, "Filter fetched models");
        });
    });
    if found.truncated {
        ui.label(muted(
            "The provider offers more models than are listed here; add the others by ID.",
        ));
    }
    let needle = filter.trim().to_lowercase();
    egui::ScrollArea::vertical()
        .id_salt("fetched-models")
        .max_height(180.0)
        .show(ui, |ui| {
            for id in found
                .models
                .iter()
                .filter(|id| needle.is_empty() || id.to_lowercase().contains(&needle))
            {
                let added = match form.as_deref() {
                    Some(form) => form.models.iter().any(|model| &model.id == id),
                    None => has(id),
                };
                ui.horizontal(|ui| {
                    let Some(_) = form else {
                        ui.label(egui::RichText::new(id).monospace());
                        if added {
                            ui.label(muted("Added"));
                        }
                        return;
                    };
                    let mut checked = picked.contains(id);
                    let check = ui.add_enabled(
                        !added,
                        egui::Checkbox::new(&mut checked, egui::RichText::new(id).monospace()),
                    );
                    if check.changed() {
                        if checked {
                            picked.insert(id.clone());
                        } else {
                            picked.remove(id);
                        }
                    }
                    if added {
                        ui.label(muted("Added"));
                    }
                });
            }
        });
    let Some(form) = form else {
        ui.label(muted(
            "This type is edited in the Config file: add the model IDs there.",
        ));
        return close;
    };
    picked.retain(|id| !form.models.iter().any(|model| model.id == *id));
    let count = picked.len();
    // Not while the provider is being saved or waits for the snapshot that holds the write:
    // the form is opened again from that snapshot, and what was added meanwhile is lost.
    let add = ui.add_enabled(
        count > 0 && !busy,
        egui::Button::new(format!("Add selected ({count})")),
    );
    if add.clicked() {
        for id in std::mem::take(picked) {
            form.add_model(&id);
        }
    }
    close
}
