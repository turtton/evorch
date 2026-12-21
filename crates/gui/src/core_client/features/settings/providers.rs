//! The Providers section of Model Settings: the providers in a list on the left and the one
//! selected on the right, with its Account card (sign-in or API key), its connection and its
//! models. What is typed is the draft of the selected provider; it is saved, or dropped, with
//! the buttons of the footer, one provider at a time.
use super::provider_policy::{
    self, Activity, Decision, Draft, FormState, Operation, ProviderState,
};
use super::*;
use crate::core_client::features::auth::{Account, AccountAction, DraftForm};
use crate::theme::text::{h3, section};
use crate::theme::widgets::{accessible, icon_button, primary_button, soft_frame};
use egui::{Align, Layout, Sense, vec2};
use workbench_protocol::namespaces::settings::CredentialRef;

pub(super) enum ProviderAction {
    /// A row of the list was chosen.
    Select(String),
    Delete(String),
    Add(FormKind),
    /// A new provider that starts as a copy of this one (it shares the same credential).
    Duplicate,
    /// Open the selected provider again from the newest settings.
    Reread,
    /// The provider of the form was deleted elsewhere: keep the edits as a new provider.
    KeepAsNew,
    Form(FormAction),
    /// Save the form, then sign in to the provider it names once that save worked.
    SaveAndSignIn,
    OpenConfigFile,
    RefreshCredentials,
    /// Ask the core for the models of this saved provider.
    FetchModels,
}

/// A login to start once the save of the provider it is for has worked. It is dropped by
/// anything else that happens to that save (a refusal, a lost reply, a reconnect) and by
/// choosing another provider: only a save known to have worked starts a sign-in.
pub(super) struct LoginAfterSave {
    operation: OperationId,
    name: String,
    saved: bool,
}

impl LoginAfterSave {
    pub(super) fn saved(&self) -> bool {
        self.saved
    }
}

fn one_line(
    ui: &egui::Ui,
    text: &str,
    size: f32,
    color: egui::Color32,
    width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple(
        text.to_owned(),
        egui::FontId::proportional(size),
        color,
        width,
    );
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    ui.painter().layout_job(job)
}

/// One row of the list: a status dot, the name and a line under it.
fn provider_row(
    ui: &mut egui::Ui,
    selected: bool,
    locked: bool,
    name: &str,
    (line, line_color): (&str, egui::Color32),
    dot: egui::Color32,
    quota: bool,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 46.0), Sense::click());
    let hovered = response.hovered() && !locked;
    if selected || hovered {
        let fill = if selected {
            palette().ACTIVE_ROW
        } else {
            palette().HOVER_ROW
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(R_MD), fill);
    }
    ui.painter()
        .circle_filled(egui::pos2(rect.left() + SP_3, rect.top() + 15.0), 4.0, dot);
    let left = rect.left() + SP_3 + SP_3;
    let mut width = (rect.right() - left - SP_2).max(10.0);
    if quota {
        width = (width - FONT_BODY - SP_1).max(10.0);
        ui.painter().text(
            egui::pos2(rect.right() - SP_2, rect.top() + 15.0),
            egui::Align2::RIGHT_CENTER,
            icons::GAUGE,
            egui::FontId::proportional(FONT_BODY),
            palette().TEXT_MUTED,
        );
    }
    let title = one_line(ui, name, FONT_BODY, palette().TEXT, width);
    ui.painter()
        .galley(egui::pos2(left, rect.top() + 6.0), title, palette().TEXT);
    let sub = one_line(ui, line, FONT_SMALL, line_color, width);
    ui.painter()
        .galley(egui::pos2(left, rect.top() + 26.0), sub, line_color);
    let enabled = !locked || selected;
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, name));
    response
}

fn add_item(ui: &mut egui::Ui, kind: FormKind) -> bool {
    let button = ui.add(
        egui::Button::new(kind.menu_title())
            .right_text(crate::theme::text::muted(kind.menu_hint())),
    );
    accessible(&button, kind.menu_title());
    button.clicked()
}

fn unique_copy_name(snapshot: &SettingsSnapshot, name: &str) -> String {
    let taken = |candidate: &str| snapshot.providers.iter().any(|p| p.name == candidate);
    let mut candidate = format!("{name}-copy");
    let mut n = 2;
    while taken(&candidate) {
        candidate = format!("{name}-copy-{n}");
        n += 1;
    }
    candidate
}

impl SettingsFeature {
    pub(super) fn provider_state<'a>(
        &self,
        snapshot: Option<&'a SettingsSnapshot>,
    ) -> ProviderState<'a> {
        self.classify_provider(snapshot, self.form.as_ref(), None)
    }

    fn classify_provider<'a>(
        &self,
        snapshot: Option<&'a SettingsSnapshot>,
        form: Option<&ProviderForm>,
        previous: Option<&SettingsSnapshot>,
    ) -> ProviderState<'a> {
        provider_policy::classify(
            snapshot,
            form,
            self.selected.as_deref(),
            self.waiting_for_saved_write(),
            previous,
        )
    }

    pub(super) fn provider_decision(
        &self,
        state: &ProviderState<'_>,
        op: Operation<'_>,
        form: Option<&ProviderForm>,
    ) -> Decision {
        state.decide(
            op,
            form,
            &Activity {
                busy: self.running(),
                saving_provider: self.provider_saving.is_some(),
                fetching: self
                    .fetch
                    .as_ref()
                    .is_some_and(|fetch| matches!(fetch.phase, model_fetch::FetchPhase::Running)),
                fetch_target: self.fetch.as_ref().map(|fetch| &fetch.target),
                can_start_login: self.auth.can_start_login(),
                signing_in: state
                    .view()
                    .is_some_and(|view| self.auth.login_of(&view.name)),
                draft_signing: form.is_some_and(|form| {
                    self.auth.draft_state(form.serial) == auth_controller::DraftState::Signing
                }),
                auth_busy: self.auth.busy(),
                limit_edited: self.limit_edit_dirty() || self.resident_edit_dirty(),
            },
        )
    }

    /// Synchronize the form with a readable list. On arrival, reconcile only disappearance;
    /// other selection changes are deferred until the Providers tab is drawn.
    pub(super) fn ensure_selection(&mut self, snapshot: Option<&SettingsSnapshot>, arrival: bool) {
        let previous = if arrival {
            self.snapshot.as_ref()
        } else {
            None
        };
        let state = self.classify_provider(snapshot, self.form.as_ref(), previous);
        if state.unsupported(self.form.as_ref()) {
            self.login_after_save = None;
            if let Some(form) = self.form.as_mut() {
                form.signed_in = None;
            }
        }
        if self
            .provider_decision(&state, Operation::InvalidateFetch, self.form.as_ref())
            .allowed()
        {
            self.fetch = None;
        }
        match self.provider_decision(&state, Operation::Reconcile, self.form.as_ref()) {
            Decision::Allow => {}
            Decision::DeferGone => {
                if let Some(save) = &mut self.provider_saving {
                    save.observed_gone = true;
                }
                return;
            }
            _ => return,
        }
        match state.form {
            FormState::Gone { edited: true } => self.detach_provider(),
            FormState::Gone { edited: false } => self.leave_provider(),
            _ if arrival => {}
            FormState::Empty => {
                let Some(list) = state.list else { return };
                if self.selected.is_some() {
                    self.leave_provider();
                }
                if let Some(view) = list.providers.first() {
                    self.open_provider(view, &list.revision);
                }
            }
            FormState::Saved { view, .. } => {
                if let Some(list) = state.list {
                    self.open_provider(view, &list.revision);
                }
            }
            _ => {}
        }
    }

    fn detach_provider(&mut self) {
        if let Some(form) = &mut self.form {
            form.deleted = true;
        }
        self.selected = None;
        self.confirm_delete = None;
        self.login_after_save = None;
        self.fetch = None;
        self.auth.cancel_confirm();
    }

    fn open_provider(&mut self, view: &ProviderView, revision: &SettingsRevision) {
        self.selected = Some(view.name.clone());
        self.form_serial += 1;
        self.form = ProviderForm::from_view(view).map(|mut form| {
            form.based_on = Some(revision.clone());
            form.serial = self.form_serial;
            form
        });
    }

    pub(super) fn providers_body(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        snapshot: Option<&SettingsSnapshot>,
        height: f32,
    ) -> Option<ProviderAction> {
        self.ensure_selection(snapshot, false);
        let mut action = None;
        let total = ui.available_width();
        let list_width = (total * 0.3).clamp(170.0, 250.0);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                vec2(list_width, height),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(list_width);
                    action = self.provider_list(ui, snapshot, height);
                },
            );
            ui.separator();
            let rest = ui.available_width().max(100.0);
            ui.allocate_ui_with_layout(vec2(rest, height), Layout::top_down(Align::Min), |ui| {
                ui.set_width(rest);
                egui::ScrollArea::vertical()
                    .id_salt("provider-detail")
                    .auto_shrink([false, false])
                    .max_height(height)
                    .show(ui, |ui| {
                        action = self.provider_detail(ui, ctx, snapshot).or(action.take());
                    });
            });
        });
        action
    }

    fn provider_list(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: Option<&SettingsSnapshot>,
        height: f32,
    ) -> Option<ProviderAction> {
        let state = self.provider_state(snapshot);
        let allow = |op| {
            self.provider_decision(&state, op, self.form.as_ref())
                .allowed()
        };
        let mut action = None;
        ui.horizontal(|ui| {
            if let Some(list) = state.list {
                ui.label(section(format!("{} PROVIDERS", list.providers.len())));
            } else {
                ui.label(section("PROVIDERS"));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_enabled_ui(allow(Operation::Add), |ui| {
                    let menu = ui.menu_button(icons::with_icon(icons::PLUS, "Add"), |ui| {
                        ui.set_min_width(340.0);
                        ui.label(section("SUBSCRIPTION"));
                        for kind in [
                            FormKind::Codex,
                            FormKind::ClaudeSubscription,
                            FormKind::Cursor,
                            FormKind::Kimi,
                        ] {
                            if !state.offers(kind) {
                                ui.add_enabled(
                                    false,
                                    egui::Button::new(kind.menu_title())
                                        .right_text("Unavailable on this Core"),
                                )
                                .on_disabled_hover_text(auth_controller::CLAUDE_UNAVAILABLE);
                            } else if add_item(ui, kind) {
                                action = Some(ProviderAction::Add(kind));
                                ui.close();
                            }
                        }
                        ui.separator();
                        ui.label(section("API"));
                        for kind in [
                            FormKind::Openai,
                            FormKind::Openrouter,
                            FormKind::ClaudeApi,
                            FormKind::OpencodeGo,
                            FormKind::Neuralwatt,
                            FormKind::Custom,
                        ] {
                            if add_item(ui, kind) {
                                action = Some(ProviderAction::Add(kind));
                                ui.close();
                            }
                        }
                    });
                    accessible(&menu.response, "Add");
                });
                ui.add_enabled_ui(allow(Operation::RefreshCredentials), |ui| {
                    if icon_button(ui, icons::ARROWS_CLOCKWISE, "Refresh credentials").clicked() {
                        action = Some(ProviderAction::RefreshCredentials);
                    }
                });
            });
        });
        if state.list.is_none() {
            let reason = snapshot.and_then(|snapshot| snapshot.problem).map_or_else(
                || "Loading settings…".to_owned(),
                |problem| format!("Provider list unavailable: {}", problem_label(problem)),
            );
            ui.colored_label(palette().WARNING_FG, reason);
        }
        egui::ScrollArea::vertical()
            .id_salt("provider-list")
            .auto_shrink([false, false])
            .max_height((height - 40.0).max(60.0))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                if let Some(form) = self
                    .form
                    .as_ref()
                    .filter(|_| matches!(state.form, FormState::New { .. }))
                {
                    let name = if form.name.trim().is_empty() {
                        "New provider"
                    } else {
                        form.name.trim()
                    };
                    provider_row(
                        ui,
                        true,
                        false,
                        name,
                        ("New \u{b7} not saved", palette().TEXT_MUTED),
                        palette().TEXT_MUTED,
                        false,
                    );
                }
                if let Some(form) = self.form.as_ref().filter(|_| {
                    matches!(
                        state.form,
                        FormState::Orphan
                            | FormState::Unknown {
                                was_deleted: true,
                                ..
                            }
                    )
                }) {
                    provider_row(
                        ui,
                        true,
                        false,
                        form.original.as_deref().unwrap_or_default(),
                        ("Deleted elsewhere \u{b7} edits kept", palette().WARNING_FG),
                        palette().WARNING_FG,
                        false,
                    );
                }
                let Some(list) = state.list else { return };
                if list.providers.is_empty() && self.form.is_none() {
                    ui.label(crate::theme::text::muted("No provider profiles."));
                }
                for provider in &list.providers {
                    let selected = state.view().is_some_and(|view| view.name == provider.name);
                    let locked = !allow(Operation::Select(&provider.name));
                    let (dot, state, ok) = self.auth.state_of(&provider.name);
                    let kind = provider_kind_label(provider.kind);
                    let (line, color) = if ProviderForm::from_view(provider).is_none() {
                        (
                            format!("{kind} \u{b7} config file only"),
                            palette().TEXT_MUTED,
                        )
                    } else if ok {
                        stop_rules::stop_line(provider, &self.quota_profiles)
                            .row_line(kind, &provider.default_model)
                    } else {
                        (state, dot)
                    };
                    let response = provider_row(
                        ui,
                        selected,
                        locked,
                        &provider.name,
                        (&line, color),
                        dot,
                        provider.show_quota,
                    );
                    if locked && !selected {
                        response.clone().on_hover_text(
                            if self.running() || self.waiting_for_saved_write() {
                                "A save is running."
                            } else {
                                "Save or discard the changes first."
                            },
                        );
                    } else if response.on_hover_text(line.clone()).clicked() && !selected {
                        action = Some(ProviderAction::Select(provider.name.clone()));
                    }
                }
            });
        action
    }

    fn provider_detail(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        snapshot: Option<&SettingsSnapshot>,
    ) -> Option<ProviderAction> {
        if let Some(form) = self.form.take() {
            return self.form_detail(ui, ctx, snapshot, form);
        }
        let state = self.provider_state(snapshot);
        self.read_only_detail(ui, ctx, &state, state.view()?)
    }

    /// The name of the provider and its icons: copy and delete.
    fn detail_header(
        &mut self,
        ui: &mut egui::Ui,
        title: &str,
        kind: &str,
        saved: Option<&ProviderView>,
        (deletable, duplicable): (bool, bool),
        action: &mut Option<ProviderAction>,
    ) {
        ui.horizontal(|ui| {
            ui.label(h3(title));
            crate::panes::provider_widgets::provider_type_badge(ui, kind);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let Some(view) = saved else {
                    return;
                };
                // Not while it is signing in (its sign-in could no longer be cancelled from here),
                // and a copy is made of what is saved, so not over unsaved edits.
                ui.add_enabled_ui(deletable, |ui| {
                    if icon_button(ui, icons::TRASH, "Delete provider").clicked() {
                        self.confirm_delete = Some(view.name.clone());
                    }
                });
                ui.add_enabled_ui(duplicable, |ui| {
                    if ProviderForm::from_view(view).is_some()
                        && icon_button(ui, icons::COPY, "Duplicate provider").clicked()
                    {
                        *action = Some(ProviderAction::Duplicate);
                    }
                });
            });
        });
        let Some(view) = saved.filter(|view| self.confirm_delete.as_deref() == Some(&view.name))
        else {
            return;
        };
        egui::Frame::new()
            .fill(palette().WARNING_SURFACE)
            .corner_radius(egui::CornerRadius::same(R_MD))
            .inner_margin(egui::Margin::same(SP_2 as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new(format!("Delete {}?", view.name)).color(palette().WARNING_FG));
                ui.add(
                    egui::Label::new(crate::theme::text::muted("Sign-in / API key is kept."))
                        .wrap()
                        .sense(egui::Sense::hover()),
                )
                .on_hover_text(
                    "The provider is removed from the settings. Its stored sign-in or API key is not deleted: sign out first to remove it.",
                );
                ui.horizontal(|ui| {
                    let delete = ui.add_enabled(
                        deletable,
                        egui::Button::new(egui::RichText::new("Delete").color(palette().ERROR_FG)),
                    );
                    if delete.clicked() {
                        *action = Some(ProviderAction::Delete(view.name.clone()));
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_delete = None;
                    }
                });
            });
    }

    fn form_detail(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        snapshot: Option<&SettingsSnapshot>,
        mut form: ProviderForm,
    ) -> Option<ProviderAction> {
        let mut action = None;
        let state = self.classify_provider(snapshot, Some(&form), None);
        let decide = |this: &Self, op| this.provider_decision(&state, op, Some(&form));
        let saved = state.view();
        let title = match &form.original {
            Some(name) => name.clone(),
            None if form.name.trim().is_empty() => "New provider".to_owned(),
            None => form.name.trim().to_owned(),
        };
        let kind_label = saved.map_or_else(
            || form.kind.menu_title().to_owned(),
            |view| provider_kind_label(view.kind).to_owned(),
        );
        let deletable = decide(self, Operation::Delete).allowed();
        let duplicable = decide(self, Operation::Duplicate).allowed();
        self.detail_header(
            ui,
            &title,
            &kind_label,
            saved,
            (deletable, duplicable),
            &mut action,
        );
        if matches!(
            state.form,
            FormState::Orphan
                | FormState::Unknown {
                    was_deleted: true,
                    ..
                }
        ) {
            ui.colored_label(
                palette().WARNING_FG,
                "This provider was deleted elsewhere. Your edits are kept until you discard them or save them as a new provider.",
            );
            if ui
                .add_enabled(
                    decide(self, Operation::KeepAsNew).allowed(),
                    egui::Button::new("Keep as a new provider"),
                )
                .clicked()
            {
                action = Some(ProviderAction::KeepAsNew);
            }
        } else if matches!(
            state.form,
            FormState::New { current: false, .. }
                | FormState::Saved {
                    draft: Some(Draft { current: false, .. }),
                    ..
                }
                | FormState::Unknown { .. }
        ) {
            if state.list.is_some() {
                ui.colored_label(
                    palette().WARNING_FG,
                    "The settings file changed after this form was opened; saving will be refused.",
                );
            }
            if ui
                .add_enabled(
                    decide(self, Operation::Reopen).allowed(),
                    egui::Button::new("Reopen with the latest settings"),
                )
                .clicked()
            {
                action = Some(ProviderAction::Reread);
            }
        }
        ui.add_space(SP_2);
        let name_locked_for = saved.filter(|_| decide(self, Operation::Account).allowed());
        let typed_key = form.is_typed_key();
        // A new API key provider is filled in top to bottom: its connection, then its key.
        let connection_first = form.fresh && form.kind.names_credential();
        let existing = state.list.map_or(&[][..], |list| list.providers.as_slice());
        let busy = !decide(self, Operation::Edit).allowed();
        let savable = decide(self, Operation::SaveAndSignIn).allowed();
        let can_fetch = decide(self, Operation::Fetch).allowed();
        let show_fetch = decide(self, Operation::FetchPanel).allowed();
        let name_locked = name_locked_for.is_some_and(|view| self.auth.login_of(&view.name));
        // A provider on the Agent SDK has no keychain account to name: its card is all there is.
        let hide_account = form.kind.draft_sign_in().is_some()
            && (!state.offers(form.kind)
                || form.original.is_none()
                || name_locked_for.is_some_and(|view| self.auth.is_sdk_profile(&view.name)));
        if connection_first {
            ui.label(section("CONNECTION"));
            ui.add_enabled_ui(!busy, |ui| {
                form.draw_connection(ui, name_locked, hide_account, existing);
            });
            ui.add_space(SP_2);
        }
        ui.label(section("ACCOUNT"));
        let profile = name_locked_for;
        if !state.offers(form.kind) {
            ui.label(if state.list.is_some() {
                auth_controller::CLAUDE_UNAVAILABLE
            } else {
                "Checking subscription availability…"
            });
        } else if typed_key && form.is_typed_key() {
            soft_frame(palette().SURFACE_RAISED)
                .stroke(egui::Stroke::new(1.0, palette().BORDER))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add_enabled_ui(!busy, |ui| form.draw_typed_key(ui));
                });
        } else {
            let draft =
                (form.original.is_none() && form.kind.draft_sign_in().is_some()).then(|| {
                    DraftForm {
                        serial: form.serial,
                        input: form.sign_in_input(),
                    }
                });
            let account = Account {
                profile: profile.map(|view| view.name.as_str()),
                login: form.kind.login(),
                savable,
                draft,
            };
            match self.auth.account_card(ui, ctx, &account) {
                Some(AccountAction::SaveAndSignIn) => action = Some(ProviderAction::SaveAndSignIn),
                Some(AccountAction::OpenConfigFile) => {
                    action = Some(ProviderAction::OpenConfigFile);
                }
                None => {}
            }
        }
        if let Some((view, list)) = profile
            .filter(|view| {
                view.kind == workbench_protocol::namespaces::settings::ProviderKind::OpenaiCodex
            })
            .zip(state.list)
        {
            self.account_capabilities_card(ui, ctx, &list.revision, view);
        }
        let balance =
            openrouter::openrouter_balance(&self.quota_profiles, form.original.as_deref());
        // What this frame shows is what a save sends: a field that is off sends the saved rule.
        form.balance_unjudged = form.kind == FormKind::Openrouter
            && matches!(balance, openrouter::OpenRouterBalance::Missing { .. });
        let usage_unavailable = form.original.as_deref().is_some_and(|name| {
            self.quota_profiles.iter().any(|quota| {
                quota.profile == name
                    && crate::core_client::features::diagnostics::quota::codex_numbers_unavailable(
                        quota,
                    )
            })
        });
        ui.add_enabled_ui(!busy, |ui| form.draw_management_key(ui, &balance));
        if !connection_first {
            ui.add_space(SP_2);
            ui.label(section("CONNECTION"));
            ui.add_enabled_ui(!busy, |ui| {
                form.draw_connection(ui, name_locked, hide_account, existing);
            });
        }
        ui.add_space(SP_2);
        ui.horizontal(|ui| {
            ui.label(section(format!("MODELS ({})", form.models.len())));
            let unavailable = form
                .draft_fetch_missing()
                .unwrap_or(provider_form::FETCH_UNAVAILABLE);
            if let Some(fetch) = self.fetch_header(ui, can_fetch, show_fetch, unavailable) {
                action = Some(fetch);
            }
        });
        if show_fetch {
            self.fetch_panel(ui, Some(&mut form), &|_| false, busy);
        }
        if form.kind.draft_sign_in().is_some()
            && form.original.is_none()
            && form.signed_in.is_none()
        {
            ui.label(crate::theme::text::muted("Sign in to list the models."));
        }
        ui.add_enabled_ui(!busy, |ui| form.draw_models(ui));
        if form.kind.has_excluded_models() {
            ui.add_space(SP_2);
            ui.label(section(format!(
                "EXCLUDED MODELS ({})",
                form.excluded.len()
            )));
            let choices = self.exclude_choices(show_fetch, can_fetch);
            if ui
                .add_enabled_ui(!busy, |ui| form.draw_excluded(ui, &choices))
                .inner
            {
                action = Some(ProviderAction::FetchModels);
            }
        }
        ui.add_space(SP_2);
        ui.label(section("REQUESTS"));
        // Only a save in progress is said; a form that cannot be edited because the settings
        // could not be read has no wait to name.
        let saving = self.running()
            || self.provider_saving.is_some()
            || matches!(state.form, FormState::Written);
        let limit_reason = saving.then_some("Saving…");
        ui.add_enabled_ui(!busy, |ui| form.draw_request_limit(ui, limit_reason));
        ui.add_enabled_ui(!busy, |ui| {
            form.draw_stop_rules(ui, &balance, usage_unavailable)
        });
        if let (Some(view), Some(list)) = (saved, state.list)
            && let Some(resident) = list
                .resident_sessions
                .as_ref()
                .filter(|resident| resident.profiles.contains(&view.name))
        {
            let form_edited = matches!(
                state.form,
                FormState::Saved {
                    draft: Some(Draft { edited: true, .. }),
                    ..
                }
            );
            let blocked = if saving {
                Some("Saving…")
            } else if form_edited {
                Some("Save or discard the provider changes first.")
            } else {
                None
            };
            match self.resident_limit_section(ui, resident, list, blocked) {
                Some(resident_limit::ResidentAction::Save) => self.save_resident_limit(ctx),
                Some(resident_limit::ResidentAction::Reopen) => self.resident_edit = None,
                None => {}
            }
        }
        if form.kind.quota_supported() {
            ui.add_space(SP_2);
            ui.label(section("USAGE DISPLAY"));
            ui.add_enabled_ui(!busy, |ui| form.draw_quota(ui, usage_unavailable));
        }
        if let Some(error) = form.error.as_ref().filter(|_| {
            !form.error_is_request_limit()
                && !form.error_is_stop_rule()
                && !form.error_is_exclude_pending()
                && !form.error_is_model_pending()
        }) {
            crate::theme::widgets::reason_label(ui, palette().ERROR_FG, error);
        }
        self.form = Some(form);
        action
    }

    /// A provider of a kind the form cannot write back: what it holds, read-only, with the way
    /// to the Config file; its Account card works as for any other.
    fn read_only_detail(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        state: &ProviderState<'_>,
        view: &ProviderView,
    ) -> Option<ProviderAction> {
        let mut action = None;
        let allow = |this: &Self, op| this.provider_decision(state, op, None).allowed();
        let deletable = allow(self, Operation::Delete);
        let duplicable = allow(self, Operation::Duplicate);
        self.detail_header(
            ui,
            &view.name,
            provider_kind_label(view.kind),
            Some(view),
            (deletable, duplicable),
            &mut action,
        );
        egui::Frame::new()
            .fill(palette().UNREAD_SURFACE)
            .corner_radius(egui::CornerRadius::same(R_MD))
            .inner_margin(egui::Margin::same(SP_2 as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(
                    egui::Label::new(
                        "This type is edited in the Config file; what is shown here is read-only.",
                    )
                    .wrap(),
                );
                let open = ui.add_enabled(
                    allow(self, Operation::OpenConfigFile),
                    egui::Button::new(icons::with_icon(icons::FILE_TEXT, "Open Config file")),
                );
                accessible(&open, "Open Config file");
                if open.clicked() {
                    action = Some(ProviderAction::OpenConfigFile);
                }
            });
        ui.add_space(SP_2);
        ui.label(section("ACCOUNT"));
        if allow(self, Operation::Account) {
            let account = Account {
                profile: Some(&view.name),
                login: None,
                savable: false,
                draft: None,
            };
            self.auth.account_card(ui, ctx, &account);
            if view.kind == workbench_protocol::namespaces::settings::ProviderKind::OpenaiCodex
                && let Some(list) = state.list
            {
                self.account_capabilities_card(ui, ctx, &list.revision, view);
            }
        }
        ui.add_space(SP_2);
        ui.label(section("CONNECTION"));
        ui.label(format!("Base URL: {}", view.base_url));
        match &view.credential {
            CredentialRef::Env { var } => {
                ui.label(format!("Credential: ${var}"));
            }
            CredentialRef::Keyring { service, account } => {
                ui.label("Credential: Stored")
                    .on_hover_text(format!("Keyring \"{service}\", account {account}"));
            }
        }
        if let Some(list) = state.list {
            match self.request_limit_section(ui, view, &list.revision) {
                Some(request_limit::LimitAction::Save) => self.save_request_limit(ctx, &view.name),
                Some(request_limit::LimitAction::Reopen) => self.limit_edit = None,
                None => {}
            }
        }
        ui.add_space(SP_2);
        let show_fetch = allow(self, Operation::FetchPanel);
        ui.horizontal(|ui| {
            ui.label(section(format!("MODELS ({})", view.models.len())));
            if let Some(fetch) = self.fetch_header(
                ui,
                allow(self, Operation::Fetch),
                show_fetch,
                provider_form::FETCH_UNAVAILABLE,
            ) {
                action = Some(fetch);
            }
        });
        if show_fetch {
            self.fetch_panel(
                ui,
                None,
                &|id| view.models.iter().any(|model| model.id == id),
                false,
            );
        }
        for model in &view.models {
            ui.horizontal(|ui| {
                let (icon, color) = if model.enabled {
                    (icons::CHECK_CIRCLE, palette().SUCCESS)
                } else {
                    (icons::CIRCLE, palette().TEXT_MUTED)
                };
                ui.label(egui::RichText::new(icon).color(color));
                ui.label(egui::RichText::new(&model.id).monospace());
                if model.id == view.default_model {
                    ui.label(crate::theme::text::muted("default"));
                }
            });
        }
        action
    }

    /// Save and Discard of the selected provider, drawn right to left in the footer. They stand for
    /// this provider only; nothing else of the modal is saved or dropped with them.
    pub(super) fn provider_buttons(&self, ui: &mut egui::Ui) -> Option<ProviderAction> {
        let form = self.form.as_ref()?;
        let state = self.provider_state(self.snapshot.as_ref());
        let save = self.provider_decision(&state, Operation::Save, Some(form));
        let discard = self.provider_decision(&state, Operation::Discard, Some(form));
        let mut action = None;
        ui.add_enabled_ui(!matches!(save, Decision::Deny), |ui| {
            let save = primary_button(ui, icons::with_icon(icons::FLOPPY_DISK, "Save"));
            accessible(&save, "Save");
            if self.auth.draft_state(form.serial) == auth_controller::DraftState::Signing {
                save.clone()
                    .on_disabled_hover_text("Wait for the sign-in to finish");
            }
            if save.clicked() {
                action = Some(ProviderAction::Form(FormAction::Save));
            }
        });
        ui.add_enabled_ui(discard.allowed(), |ui| {
            let discard = ui.button(icons::with_icon(icons::ARROW_COUNTER_CLOCKWISE, "Discard"));
            accessible(&discard, "Discard");
            if discard.clicked() {
                action = Some(ProviderAction::Form(FormAction::Cancel));
            }
        });
        action
    }

    pub(super) fn apply_provider_action(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        action: ProviderAction,
    ) {
        let op = match &action {
            ProviderAction::Select(name) => Operation::Select(name),
            ProviderAction::Delete(_) => Operation::Delete,
            ProviderAction::Add(_) => Operation::Add,
            ProviderAction::Duplicate => Operation::Duplicate,
            ProviderAction::Reread => Operation::Reopen,
            ProviderAction::KeepAsNew => Operation::KeepAsNew,
            ProviderAction::Form(FormAction::Cancel) => Operation::Discard,
            ProviderAction::Form(FormAction::Save) => Operation::Save,
            ProviderAction::SaveAndSignIn => Operation::SaveAndSignIn,
            ProviderAction::OpenConfigFile => Operation::OpenConfigFile,
            ProviderAction::RefreshCredentials => Operation::RefreshCredentials,
            ProviderAction::FetchModels => Operation::Fetch,
        };
        let snapshot = self.snapshot.clone();
        let state = self.provider_state(snapshot.as_ref());
        if let ProviderAction::Add(kind) = &action
            && !state.offers(*kind)
        {
            return;
        }
        let decision = self.provider_decision(&state, op, self.form.as_ref());
        match decision {
            Decision::Deny | Decision::DeferGone => return,
            Decision::Invalid(reason) => {
                if let Some(form) = &mut self.form {
                    form.error = Some(reason);
                }
                return;
            }
            Decision::Save(input) => {
                self.save_form(
                    ctx,
                    *input,
                    state.view(),
                    matches!(op, Operation::SaveAndSignIn),
                );
                return;
            }
            Decision::Allow => {}
        }
        if matches!(op, Operation::Discard) {
            let selected = self.selected.take();
            self.leave_provider();
            self.selected = selected;
            self.ensure_selection(snapshot.as_ref(), false);
            return;
        }
        let Some(list) = state.list else { return };
        match action {
            ProviderAction::Select(name) => {
                if let Some(view) = list.providers.iter().find(|p| p.name == name) {
                    self.leave_provider();
                    self.open_provider(view, &list.revision);
                }
            }
            ProviderAction::Delete(name) => {
                if !state.view().is_some_and(|view| view.name == name) {
                    return;
                }
                self.auth.forget(&name);
                self.leave_provider();
                self.send(
                    ctx,
                    SettingsCommand::DeleteProvider(DeleteProvider {
                        operation_id: new_operation(),
                        expected_revision: list.revision.clone(),
                        name,
                    }),
                );
            }
            ProviderAction::Add(kind) => {
                self.leave_provider();
                self.form_serial += 1;
                self.form = Some(ProviderForm {
                    based_on: Some(list.revision.clone()),
                    serial: self.form_serial,
                    ..provider_policy::new_form(list, kind)
                });
            }
            ProviderAction::Duplicate => {
                if let Some(view) = state.view()
                    && let Some(mut form) = ProviderForm::from_view(view)
                {
                    self.leave_provider();
                    self.form_serial += 1;
                    form.original = None;
                    form.name = unique_copy_name(list, &view.name);
                    form.drop_unjudged_stop_percent();
                    form.based_on = Some(list.revision.clone());
                    form.serial = self.form_serial;
                    self.form = Some(form);
                }
            }
            ProviderAction::Reread => {
                if let Some(view) = state.view() {
                    self.leave_provider();
                    self.open_provider(view, &list.revision);
                } else if let Some(form) = &mut self.form {
                    // Rebase a new draft without losing what was typed.
                    form.based_on = Some(list.revision.clone());
                }
            }
            ProviderAction::KeepAsNew => {
                if let Some(form) = &mut self.form {
                    form.original = None;
                    form.deleted = false;
                    form.drop_unjudged_stop_percent();
                    form.based_on = Some(list.revision.clone());
                    self.selected = None;
                    self.fetch = None;
                }
            }
            ProviderAction::OpenConfigFile => {
                if self.modal_dirty() {
                    self.request_close();
                } else {
                    self.close_modal();
                    ctx.settings(SettingsIntent::ConfigFile);
                }
            }
            ProviderAction::RefreshCredentials => self.auth.refresh(ctx),
            ProviderAction::FetchModels => {
                if let Some(view) = state.view() {
                    self.start_fetch(ctx, &list.revision, view);
                } else {
                    self.start_draft_fetch(ctx, &list.revision);
                }
            }
            ProviderAction::Form(_) | ProviderAction::SaveAndSignIn => {
                unreachable!("handled above")
            }
        }
    }

    /// Choosing another provider (or adding one) drops what was waiting on the one left.
    fn leave_provider(&mut self) {
        self.initial_routing = Default::default();
        self.selected = None;
        self.form = None;
        self.confirm_delete = None;
        self.login_after_save = None;
        self.fetch = None;
        self.auth.cancel_confirm();
        self.auth.clear_message();
    }

    fn save_form(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        provider: workbench_protocol::namespaces::settings::ProviderInput,
        saved: Option<&ProviderView>,
        then_sign_in: bool,
    ) {
        let Some(form) = &mut self.form else { return };
        let Some(expected_revision) = form.based_on.clone() else {
            return;
        };
        let api_key = form.key_to_save();
        let management_key = form.management_key_to_save();
        let sign_in = form.signed_in.clone().filter(|_| saved.is_none());
        form.error = None;
        self.initial_routing = Default::default();
        let operation_id = new_operation();
        self.provider_saving = Some(PendingProviderSave {
            id: operation_id.clone(),
            serial: form.serial,
            name: provider.name().to_owned(),
            observed_gone: false,
            initial_routing: !then_sign_in,
            with_key: api_key.is_some() || management_key.is_some(),
            with_sign_in: sign_in.is_some(),
        });
        self.login_after_save = then_sign_in.then(|| LoginAfterSave {
            operation: operation_id.clone(),
            name: provider.name().to_owned(),
            saved: false,
        });
        self.send(
            ctx,
            SettingsCommand::SaveProvider(Box::new(SaveProvider {
                sign_in,
                api_key,
                management_key,
                operation_id,
                expected_revision,
                original_name: saved.map(|view| view.name.clone()),
                provider,
            })),
        );
    }

    /// Settle a save and any disappearance seen while it was in progress. A successful
    /// rename explains the old name vanishing; otherwise keep that draft detached even if a
    /// provider with that name has since appeared again.
    pub(super) fn finish_provider_save(
        &mut self,
        id: &OperationId,
        worked: bool,
        revision: Option<SettingsRevision>,
    ) {
        let Some(save) = self.provider_saving.take_if(|save| &save.id == id) else {
            return;
        };
        let current = self
            .form
            .as_ref()
            .is_some_and(|form| form.serial == save.serial);
        if worked && save.with_key {
            self.auth.distrust();
        }
        if worked {
            if current
                && save.initial_routing
                && let Some(revision) = &revision
            {
                self.initial_offer(id.clone(), save.name.clone(), revision.clone());
            }
            // The policy hides results until a snapshot can verify the saved connection.
            let name = Some(save.name);
            if let Some(form) = self.form.as_mut().filter(|_| current) {
                form.saved = true;
                // The keys were stored with the provider: the form keeps nothing of them.
                form.api_key.clear();
                form.management_key.clear();
                form.deleted = false;
                form.original.clone_from(&name);
                form.based_on = revision;
                self.selected.clone_from(&name);
            }
            self.saved_write = Some(SavedWrite {
                name,
                form: current.then_some(save.serial),
            });
        } else if save.observed_gone && current {
            self.detach_provider();
        }
        if self
            .login_after_save
            .as_ref()
            .is_some_and(|l| &l.operation == id)
        {
            if worked {
                if let Some(login) = &mut self.login_after_save {
                    login.saved = true;
                }
            } else {
                self.login_after_save = None;
            }
        }
    }

    /// A reply or an operation of `id` was lost: a sign-in that waited for it does not start.
    pub(super) fn drop_login_after(&mut self, id: &OperationId) {
        if self
            .login_after_save
            .as_ref()
            .is_some_and(|l| &l.operation == id)
        {
            self.login_after_save = None;
        }
    }

    /// Starts the sign-in that waited for a save, once the save is known to have worked, the
    /// snapshot of it is in and the provider is still the one selected.
    pub(super) fn start_login_after_save(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some(login) = &self.login_after_save else {
            return;
        };
        if !login.saved {
            return;
        }
        if self.selected.as_deref() != Some(login.name.as_str()) {
            self.login_after_save = None;
            return;
        }
        let state = self.provider_state(self.snapshot.as_ref());
        let known = state.view().is_some_and(|view| view.name == login.name)
            && self
                .provider_decision(&state, Operation::Account, self.form.as_ref())
                .allowed();
        if !known || self.stale || self.snapshot_in_flight || !self.auth.can_start_login() {
            return;
        }
        if let Some(login) = self.login_after_save.take() {
            self.auth.start_login(ctx, &login.name);
        }
    }

    /// Keeps what the auth feature holds for an Add form that signs in before it is saved in step
    /// with the form: a sign-in whose form was closed or discarded is dropped (the core is told),
    /// the form learns which sign-in it holds, and the models that sign-in found are asked for
    /// the first time it is seen to have worked.
    pub(super) fn sync_draft_sign_in(&mut self, ctx: &mut FeatureContext<'_>) {
        let state = self.provider_state(self.snapshot.as_ref());
        if state.list.is_none()
            && self
                .form
                .as_ref()
                .is_some_and(|form| form.kind == FormKind::ClaudeSubscription)
        {
            return;
        }
        let open = self
            .form
            .as_ref()
            .filter(|form| form.kind.draft_sign_in().is_some() && state.offers(form.kind))
            .map(|form| (form.serial, form.original.is_none() && !form.saved));
        self.auth.reconcile_draft(ctx, open);
        let Some((serial, true)) = open else {
            return;
        };
        let signed = self.auth.draft_signed(serial);
        let Some(form) = self.form.as_mut() else {
            return;
        };
        form.signed_in = signed;
        let Some(revision) = form.based_on.clone().filter(|_| form.signed_in.is_some()) else {
            return;
        };
        if self.auth.take_new_sign_in(serial).is_some() {
            self.start_draft_fetch(ctx, &revision);
        }
    }
}
