//! Model Settings, drawn over the whole window: what goes into each region of the modal frame
//! (`panes::settings`) and what its controls ask of the feature.
//!
//! The modal is the feature's own overlay, not part of a tab: it is drawn and kept up to date
//! whichever tab is in front, and opening it neither creates nor selects the Config file tab.
//! Each section's body is one call below (`providers_body`, `Modal::body`), so a section that
//! moves into its own module changes that call and nothing else here.
use super::*;
use crate::panes::model_settings::{ModalPart, SettingsModalAction, settings_modal};
use crate::theme::widgets::{ghost_icon_button, primary_icon_button};

/// What the footer's confirmation to close asked for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CloseAnswer {
    Discard,
    KeepEditing,
}

/// What the footer's Save and Discard asked for: every unsaved route, or the selected role or provider.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FooterAction {
    Save,
    Discard,
    Reread,
}

/// The one button that retries a failed apply: the saved settings are kept, and this sends the
/// existing ReloadModels. Shown only while the last apply failed.
fn try_again_button(ui: &mut egui::Ui, busy: bool) -> bool {
    let response = ui.add_enabled(
        !busy,
        egui::Button::new(icons::with_icon(icons::ARROWS_CLOCKWISE, "Try again")),
    );
    accessible(&response, "Try again");
    response.clicked()
}

/// The applied state of the saved settings, at the bottom of the navigation. Returns whether
/// the retry was asked for.
fn nav_footer(ui: &mut egui::Ui, snapshot: Option<&SettingsSnapshot>, busy: bool) -> bool {
    let Some(snapshot) = snapshot else {
        return false;
    };
    let applied = snapshot.applied_revision.is_some() && !snapshot.pending_apply();
    // Laid out bottom up: the button is the lowest line.
    let retry = snapshot.apply_failure.is_some() && try_again_button(ui, busy);
    let (icon, color) = if applied {
        (icons::CHECK, palette().SUCCESS)
    } else {
        (icons::WARNING, palette().WARNING_FG)
    };
    ui.label(
        egui::RichText::new(icons::with_icon(icon, applied_label(snapshot, busy)))
            .size(FONT_SMALL)
            .color(color),
    );
    retry
}

impl SettingsFeature {
    pub(super) fn render_model_settings(
        &mut self,
        egui_ctx: &egui::Context,
        ctx: &mut FeatureContext<'_>,
    ) {
        let Some(tab) = self.modal_tab() else {
            return;
        };
        self.compaction_sync();
        let tab = self.modal_tab().unwrap_or(tab);
        let tabs = self.modal_tabs();
        let busy = self.running();
        let snapshot = self.snapshot.clone();
        let details = self.model_capabilities();
        let mut provider_action = None;
        let mut initial_action = None;
        let mut save: Option<ModalSave> = None;
        let mut reload = false;
        let mut answer = None;
        let mut footer_action = None;
        let action = settings_modal(egui_ctx, tab, tabs, busy, |ui, part| match part {
            ModalPart::HeaderRight => {
                if let Some(modal) = &mut self.modal {
                    save = modal.header_profile(ui, busy).or(save.take());
                }
            }
            ModalPart::NavFooter => {
                reload = nav_footer(ui, snapshot.as_ref(), busy);
            }
            ModalPart::Body { height } => {
                let above = ui.cursor().min.y;
                self.snapshot_failure(ui);
                let height = (height - (ui.cursor().min.y - above)).max(0.0);
                match tab {
                    SettingsTab::Providers => {
                        if self.showing_initial_review() {
                            self.initial_review_body(ui, height, ctx.connected());
                        } else {
                            let top = ui.cursor().min.y;
                            if !self.setup.open {
                                initial_action =
                                    self.initial_offer_ui(ui, !busy && ctx.connected());
                            }
                            self.setup_panel(ui, ctx);
                            let remaining = (height - (ui.cursor().min.y - top)).max(0.0);
                            provider_action =
                                self.providers_body(ui, ctx, snapshot.as_ref(), remaining);
                        }
                    }
                    SettingsTab::Compaction => self.compaction_body(ui, busy),
                    _ => {
                        if let Some(modal) = &mut self.modal {
                            save = modal.body(ui, busy, height, &details).or(save.take());
                        }
                    }
                }
            }
            ModalPart::Footer => {
                crate::core_client::drawn::record(
                    ui,
                    crate::core_client::drawn::Part::ModalFooter,
                    ui.max_rect(),
                );
                if tab == SettingsTab::Providers && self.showing_initial_review() {
                    initial_action = self.initial_review_footer(ui, ctx, busy);
                    return;
                }
                let (close, footer, provider) = self.footer(ui, busy);
                answer = close;
                footer_action = footer;
                provider_action = provider.or(provider_action.take());
            }
        });
        if tab == SettingsTab::Compaction {
            match footer_action {
                Some(FooterAction::Save) => self.compaction_save(ctx),
                Some(FooterAction::Discard) => self.compaction_discard(),
                _ => {}
            }
            footer_action = None;
        }
        match (footer_action, &mut self.modal) {
            (Some(FooterAction::Save), Some(modal)) => save = modal.save_edits().or(save),
            (Some(FooterAction::Discard), Some(modal)) => modal.discard_edits(),
            (Some(FooterAction::Reread), Some(modal)) if modal.can_reread() => {
                let operation_id = new_operation();
                modal.refresh_started(operation_id.clone());
                self.send(
                    ctx,
                    SettingsCommand::RefreshSettings(RefreshSettings { operation_id }),
                );
            }
            _ => {}
        }
        if reload {
            self.reload_models(ctx);
        }
        match action {
            Some(SettingsModalAction::SelectTab(tab)) => {
                if let Some(modal) = &mut self.modal {
                    modal.select(tab);
                }
                if tab == SettingsTab::Providers {
                    self.auth.distrust();
                }
                self.confirm_close = false;
            }
            Some(SettingsModalAction::Close) => self.request_close(),
            None => {}
        }
        match answer {
            Some(CloseAnswer::Discard) => self.close_modal(),
            Some(CloseAnswer::KeepEditing) => self.confirm_close = false,
            None => {}
        }
        if let Some(action) = provider_action.filter(|_| self.modal.is_some()) {
            self.apply_provider_action(ctx, action);
            egui_ctx.request_repaint();
        }
        if let Some(action) = initial_action {
            self.apply_initial_action(ctx, action);
            egui_ctx.request_repaint();
        }
        if let Some(save) = save {
            let id = new_operation();
            self.send(ctx, save.command(id.clone()));
            self.modal_saves.insert(id, (self.modal_epoch, save));
        }
        if let Some(command) = self
            .modal
            .as_mut()
            .and_then(|modal| modal.generation_command(new_operation()))
        {
            self.send(ctx, command);
            egui_ctx.request_repaint();
        }
    }

    /// The status of the last operation, or the question whether to discard what was edited;
    /// in Routing and Agent Roles also Discard and Save for every unsaved route or the selected role, and in
    /// Providers those of the selected provider.
    fn footer(
        &mut self,
        ui: &mut egui::Ui,
        busy: bool,
    ) -> (
        Option<CloseAnswer>,
        Option<FooterAction>,
        Option<ProviderAction>,
    ) {
        if self.confirm_close {
            ui.colored_label(palette().WARNING_FG, "Discard unsaved changes and close?");
            let mut answer = None;
            ui.add_enabled_ui(!busy, |ui| {
                if ui.button("Discard and close").clicked() {
                    answer = Some(CloseAnswer::Discard);
                }
                if ui.button("Keep editing").clicked() {
                    answer = Some(CloseAnswer::KeepEditing);
                }
            });
            return (answer, None, None);
        }
        let section = if self.modal_tab() == Some(SettingsTab::Compaction) {
            self.compaction_footer()
        } else {
            self.modal.as_ref().and_then(Modal::footer_state)
        };
        let providers = self.modal_tab() == Some(SettingsTab::Providers) && self.form.is_some();
        let summary = section.as_ref().and_then(|state| state.summary.clone());
        let state = if busy {
            Some(("Working…".to_owned(), palette().TEXT_MUTED))
        } else if let Some(summary) = summary {
            Some((format!("● {summary}"), palette().WARNING_FG))
        } else if self.modal_dirty() {
            let name = self
                .form
                .as_ref()
                .filter(|_| providers)
                .map(|form| form.original.clone().unwrap_or_else(|| form.name.clone()));
            Some((
                match name {
                    Some(name) => format!("● Unsaved changes in {name}"),
                    None => "● Unsaved changes".to_owned(),
                },
                palette().WARNING_FG,
            ))
        } else {
            None
        };
        let buttons = if section.is_some() {
            210.0
        } else if providers {
            190.0
        } else {
            0.0
        };
        self.route_notices.footer_link(ui);
        let reserved = buttons + if state.is_some() { 190.0 } else { 0.0 };
        let mut chosen = None;
        ui.scope(|ui| {
            ui.set_max_width((ui.available_width() - reserved).max(0.0));
            if let Some(modal) = self.modal.as_ref().filter(|modal| modal.needs_review()) {
                if ui
                    .add_enabled(
                        !busy && modal.can_reread(),
                        egui::Button::new("Re-read settings"),
                    )
                    .clicked()
                {
                    chosen = Some(FooterAction::Reread);
                }
                let notice = modal.review_notice();
                ui.add(
                    egui::Label::new(egui::RichText::new(&notice).color(palette().WARNING_FG))
                        .truncate(),
                )
                .on_hover_text(&notice);
            } else if !self.status.is_empty() {
                ui.add(egui::Label::new(self.status.as_str()).truncate())
                    .on_hover_text(&self.status);
            }
        });
        let mut provider = None;
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if providers {
                provider = self.provider_buttons(ui);
            }
            if let Some(section) = &section {
                let save = ui
                    .add_enabled_ui(!busy && section.can_save, |ui| {
                        primary_icon_button(ui, icons::FLOPPY_DISK, section.save_label)
                    })
                    .inner;
                if let Some(why) = section.why_not {
                    save.clone().on_disabled_hover_text(why);
                }
                if save.clicked() {
                    chosen = Some(FooterAction::Save);
                }
                let discard = ui
                    .add_enabled_ui(!busy && section.can_discard, |ui| {
                        ghost_icon_button(ui, icons::ARROW_COUNTER_CLOCKWISE, "Discard")
                    })
                    .inner;
                if discard.clicked() {
                    chosen = Some(FooterAction::Discard);
                }
            }
            if let Some((text, color)) = state {
                ui.add(egui::Label::new(egui::RichText::new(text).color(color)).truncate());
            }
        });
        (None, chosen, provider)
    }
}
